//! Excel workbooks (.xlsx, .xlsm), and what the older .xls has in common with them.

use super::{
    grid::{Grid, Sheet, Strings},
    is_wanted,
    unpack::{self, Zip},
    xml::{self, Pieces, Token, Xml},
};
use crate::{
    csv, par,
    source::{Bytes, CUT_OFF},
    time,
};
use std::collections::HashMap;

/// How a cell shows its number.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Look {
    Number,
    Date,
    DateTime,
    /// The time of day, or a duration.
    Clock,
}

impl Look {
    /// From the number of a format, and its code if the file has one.
    pub fn new(id: u32, code: Option<&str>) -> Self {
        match (id, code) {
            (_, Some(code)) => Self::parse(code),
            (14..=17 | 27..=31 | 36 | 50..=54 | 57 | 58, _) => Self::Date,
            (22 | 55 | 56, _) => Self::DateTime,
            (18..=21 | 32..=35 | 45..=47, _) => Self::Clock,
            _ => Self::Number,
        }
    }

    /// From a code such as `dd.mm.yyyy hh:mm` or `[Red]#,##0.00 "days"`.
    fn parse(code: &str) -> Self {
        let (mut date, mut clock, mut month) = (false, false, false);
        let mut chars = code.chars();
        while let Some(c) = chars.next() {
            match c.to_ascii_lowercase() {
                // Negative numbers and others come next.
                ';' => break,
                '"' => while chars.next().is_some_and(|c| c != '"') {},
                '\\' | '_' | '*' => _ = chars.next(),
                '[' => {
                    let inner: String = chars.by_ref().take_while(|c| *c != ']').collect();
                    // `[h]` counts all the hours. Other brackets have colours and languages.
                    clock |= !inner.is_empty() && inner.chars().all(|c| "hmsHMS".contains(c));
                }
                'g' if code.to_ascii_lowercase().contains("general") => return Self::Number,
                'y' | 'd' => date = true,
                'h' | 's' => clock = true,
                'm' => month = true,
                _ => {}
            }
        }
        match (date || month && !clock, clock) {
            (true, true) => Self::DateTime,
            (true, false) => Self::Date,
            (false, true) => Self::Clock,
            _ => Self::Number,
        }
    }
}

/// A number as Excel would show it, with up to 15 digits.
pub fn digits(v: f64) -> String {
    let s = v.to_string();
    if s.bytes().filter(u8::is_ascii_digit).count() <= 15 {
        return s;
    }
    format!("{v:.14e}").parse::<f64>().map_or(s, |v| v.to_string())
}

/// Adds a cell with a number that may be a date. `text` is how the file has it.
pub fn number(grid: &mut Grid, column: usize, v: f64, text: Option<&[u8]>, look: Look, from_1904: bool) {
    if let Some(moment) = Some(look).filter(|l| *l != Look::Number).and_then(|l| moment(v, l, from_1904)) {
        return grid.cell(column, moment.as_bytes());
    }
    match text.filter(|t| t.len() <= 16) {
        Some(t) => grid.number(column, t),
        None => grid.number(column, digits(v).as_bytes()),
    }
}

/// The date and time that a number of days stands for.
fn moment(v: f64, look: Look, from_1904: bool) -> Option<String> {
    // Finer steps would only show how the number was rounded.
    const SECOND: i64 = 100_000;
    const DAY: i64 = 86_400 * SECOND;
    if !(0.0..2_958_466.0).contains(&v) {
        return None;
    }
    let ticks = (v * DAY as f64).round() as i64;
    let (day, rest) = (ticks / DAY, ticks % DAY);
    let clock = |ticks: i64| {
        let (s, part) = (ticks / SECOND, ticks % SECOND);
        let text = format!("{:02}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60);
        if part == 0 { text } else { format!("{text}.{part:05}").trim_end_matches('0').to_owned() }
    };
    // A cell may show only the time of a full date.
    if day == 0 && (look != Look::Date || rest > 0) || look == Look::Clock && v < 10_000.0 {
        return Some(clock(ticks));
    }
    // Excel believes that there was a February 29 in 1900.
    let first = if from_1904 { -24_107 } else { -25_569 + (day < 60) as i64 };
    let (y, m, d) = time::civil_from_days(day + first);
    let date = format!("{y:04}-{m:02}-{d:02}");
    Some(if look == Look::Date && rest == 0 { date } else { format!("{date} {}", clock(rest)) })
}

/// The column of a cell such as `AB12`.
fn column(cell: &[u8]) -> Option<usize> {
    let letters = cell.iter().take_while(|c| c.is_ascii_alphabetic());
    let n = letters.take(4).fold(0, |n, c| n * 26 + (c.to_ascii_uppercase() - b'A') as usize + 1);
    n.checked_sub(1).filter(|n| *n < 1 << 14)
}

/// `_x000D_` stands for a character that XML cannot have.
fn plain(text: Vec<u8>) -> Vec<u8> {
    if !text.windows(2).any(|w| w == b"_x") {
        return text;
    }
    let (mut out, mut i) = (Vec::with_capacity(text.len()), 0);
    while i < text.len() {
        let code = text.get(i..i + 7).filter(|w| w.starts_with(b"_x") && w[6] == b'_');
        let code = code.and_then(|w| u32::from_str_radix(std::str::from_utf8(&w[2..6]).ok()?, 16).ok());
        if let Some(c) = code.and_then(char::from_u32) {
            out.extend_from_slice(c.encode_utf8(&mut [0; 4]).as_bytes());
            i += 7;
        } else {
            out.push(text[i]);
            i += 1;
        }
    }
    out
}

/// What all sheets of a workbook have in common.
#[derive(Default)]
pub struct Book {
    strings: Strings,
    looks: Vec<Look>,
    from_1904: bool,
}

fn looks(styles: &[u8]) -> Vec<Look> {
    let (mut codes, mut out) = (HashMap::new(), Vec::new());
    let mut inside: &[u8] = b"";
    for t in Xml::new(styles) {
        match t {
            Token::Open(t) => match t.name {
                b"numFmts" | b"cellXfs" if !t.empty => inside = t.name,
                b"numFmt" if inside == b"numFmts" => {
                    if let (Some(id), Some(code)) = (t.number(b"numFmtId"), t.text(b"formatCode")) {
                        codes.insert(id, code);
                    }
                }
                b"xf" if inside == b"cellXfs" => {
                    let id = t.number(b"numFmtId").unwrap_or(0);
                    out.push(Look::new(id as u32, codes.get(&id).map(String::as_str)));
                }
                _ => {}
            },
            Token::Close(b"numFmts" | b"cellXfs") => inside = b"",
            _ => {}
        }
    }
    out
}

fn strings(bytes: &Bytes, name: &str) -> Result<Strings, String> {
    let one = |xml: &[u8]| {
        let (mut x, mut out) = (Xml::new(xml), Strings::default());
        while let Some(t) = x.next() {
            if let Token::Open(t) = t
                && t.name == b"si"
            {
                out.push(&if t.empty { Vec::new() } else { plain(x.text(&[b"rPh"])) });
            }
        }
        out
    };
    let (mut all, mut pieces) = (Strings::default(), Pieces::new(bytes, b"si")?);
    while let Some(xml) = pieces.next()? {
        let parts = xml::split(&xml, b"si");
        par::map(parts.len(), |i| one(parts[i])).into_iter().for_each(|s| all.append(s));
    }
    // Cells would be empty that are not.
    if pieces.is_cut_off() { Err(unpack::unusual(name)) } else { Ok(all) }
}

/// The rows of a sheet, of which each core reads some.
pub struct Cells<'a> {
    xml: Pieces<'a>,
    book: &'a Book,
    ended: bool,
}

impl<'a> Cells<'a> {
    pub fn new(xml: &Bytes<'a>, book: &'a Book) -> Result<Self, String> {
        Ok(Self { xml: Pieces::new(xml, b"row")?, book, ended: false })
    }
}

impl Sheet for Cells<'_> {
    fn next(&mut self) -> Result<Option<Grid>, String> {
        if let Some(xml) = self.xml.next()? {
            let parts = xml::split(&xml, b"row");
            let mut grids = par::map(parts.len(), |i| rows(parts[i], self.book)).into_iter();
            let mut all = grids.next().unwrap_or_default();
            grids.for_each(|g| all.append(g));
            return Ok(Some(all));
        }
        let cut_off = self.xml.is_cut_off() && !std::mem::replace(&mut self.ended, true);
        Ok(cut_off.then(|| Grid::note(CUT_OFF)))
    }
}

fn rows(xml: &[u8], book: &Book) -> Grid {
    let mut grid = Grid::default();
    let mut x = Xml::new(xml);
    let (mut row, mut at) = (0, 0);
    while let Some(token) = x.next() {
        let t = match token {
            Token::Open(t) => t,
            Token::Close(b"row") => {
                grid.end_row();
                continue;
            }
            Token::Close(b"sheetData") => break,
            _ => continue,
        };
        if t.name == b"row" {
            let n = t.number(b"r").unwrap_or(row + 1);
            if n > row + 1 || t.empty {
                grid.blank_row();
            }
            (row, at) = (n, 0);
            continue;
        }
        if t.name != b"c" {
            continue;
        }
        at = t.get(b"r").and_then(|r| column(&r)).unwrap_or(at) + 1;
        if t.empty {
            continue;
        }
        let (kind, style) = (t.get(b"t"), t.number(b"s").unwrap_or(0));
        let mut value = Vec::new();
        while let Some(token) = x.next() {
            match token {
                Token::Open(t) if t.empty => {}
                Token::Open(t) if t.name == b"v" => value = x.text(&[]),
                Token::Open(t) if t.name == b"is" => value = x.text(&[b"rPh"]),
                Token::Open(_) => _ = x.text(&[]),
                Token::Close(_) => break,
                Token::Text(_) => {}
            }
        }
        let text = std::str::from_utf8(&value).unwrap_or_default().trim();
        match kind.as_deref().unwrap_or(b"n") {
            b"n" => match text.parse() {
                Ok(v) => {
                    let look = book.looks.get(style).copied().unwrap_or(Look::Number);
                    number(&mut grid, at - 1, v, Some(text.as_bytes()), look, book.from_1904);
                }
                Err(_) => grid.cell(at - 1, text.as_bytes()),
            },
            b"s" => {
                let string = text.parse().ok().and_then(|i: usize| book.strings.get(i));
                grid.cell(at - 1, string.unwrap_or_default());
            }
            b"b" => grid.cell(at - 1, if text == "1" { b"true" } else { b"false" }),
            // An error such as #N/A.
            b"e" => {}
            _ => grid.cell(at - 1, &plain(value)),
        }
    }
    grid
}

/// Another part that a part of the file refers to.
struct Link {
    id: String,
    kind: String,
    path: String,
}

/// The links of a part, or of the whole file if it has no name.
fn links(zip: &Zip, part: &str) -> Vec<Link> {
    let (folder, name) = part.rsplit_once('/').unwrap_or(("", part));
    let list = format!("{folder}/_rels/{name}.rels");
    let Ok(xml) = zip.read(list.trim_start_matches('/')) else { return Vec::new() };
    let mut out = Vec::new();
    for t in Xml::new(&xml) {
        if let Token::Open(t) = t
            && let (Some(id), Some(kind), Some(target)) = (t.text(b"Id"), t.text(b"Type"), t.text(b"Target"))
        {
            let target = target.replace('\\', "/");
            let full = if target.starts_with('/') { target } else { format!("{folder}/{target}") };
            let mut path = Vec::new();
            for step in full.split('/').filter(|s| !matches!(*s, "" | ".")) {
                if step == ".." { _ = path.pop() } else { path.push(step) }
            }
            out.push(Link { id, kind, path: path.join("/") });
        }
    }
    out
}

/// The main part of an office file.
pub fn main_part(zip: &Zip) -> Option<String> {
    links(zip, "").into_iter().find(|l| l.kind.ends_with("/officeDocument")).map(|l| l.path)
}

/// The workbook with the names of its visible sheets and where their cells are. `wanted` limits it to some of them.
pub fn sheets<'a>(zip: &Zip<'a>, main: &str, wanted: &[String]) -> Result<(Book, Vec<(String, Bytes<'a>)>), String> {
    let xml = |name: &str| zip.read(name).map(|b| csv::decode(&b).0.into_owned());
    let mut book = Book::default();
    let links = links(zip, main);
    let mut list = Vec::new();
    for t in Xml::new(&xml(main)?) {
        let Token::Open(t) = t else { continue };
        match t.name {
            // Extensions may have another element with this name.
            b"workbookPr" => book.from_1904 |= t.get(b"date1904").is_some_and(|v| matches!(&*v, b"1" | b"true")),
            b"sheet" if t.get(b"state").is_none_or(|s| *s == *b"visible") => {
                let name = t.text(b"name").unwrap_or_default();
                // Others are only a chart, and have no cells.
                let sheet = |l: &&Link| t.text(b"id").as_ref() == Some(&l.id) && l.kind.ends_with("/worksheet");
                if let Some(l) = links.iter().find(sheet).filter(|_| is_wanted(wanted, &name)) {
                    list.push((name, l.path.clone()));
                }
            }
            _ => {}
        }
    }
    let other = |kind: &str| links.iter().find(|l| l.kind.ends_with(kind)).filter(|l| zip.has(&l.path));
    if let Some(l) = other("/styles") {
        book.looks = looks(&xml(&l.path)?);
    }
    if let Some(l) = other("/sharedStrings") {
        book.strings = strings(&zip.bytes(&l.path)?, &l.path)?;
    }
    let list = list.into_iter().map(|(name, path)| Ok((name, zip.bytes(&path)?)));
    Ok((book, list.collect::<Result<_, String>>()?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn number_formats() {
        for (code, look) in [
            ("General", Look::Number),
            ("0.00E+00", Look::Number),
            ("[Red]#,##0.00 \"days\";-0", Look::Number),
            ("#,##0\\ \"€\"_-;d", Look::Number),
            ("dd.mm.yyyy", Look::Date),
            ("mmm", Look::Date),
            ("[$-F800]dddd, mmmm dd, yyyy", Look::Date),
            ("yyyy-mm-dd hh:mm:ss.000", Look::DateTime),
            ("d/m/yy h:mm AM/PM", Look::DateTime),
            ("[h]:mm:ss", Look::Clock),
            ("[$-409]h:mm\\ AM/PM;@", Look::Clock),
            ("mm:ss.0", Look::Clock),
        ] {
            assert_eq!(Look::parse(code), look, "{code}");
        }
    }

    #[test]
    fn days_to_dates() {
        let of = |v, look| moment(v, look, false).unwrap_or_default();
        assert_eq!(of(45_822.0, Look::Date), "2025-06-14");
        assert_eq!(of(45_822.0, Look::DateTime), "2025-06-14 00:00:00");
        assert_eq!(of(45_822.437_501_157_41, Look::DateTime), "2025-06-14 10:30:00.1");
        assert_eq!(of(45_822.5, Look::Clock), "2025-06-14 12:00:00");
        assert_eq!((of(0.5, Look::Clock), of(1.25, Look::Clock)), ("12:00:00".into(), "30:00:00".into()));
        assert_eq!(of(0.5, Look::Date), "12:00:00");
        assert_eq!((of(59.0, Look::Date), of(61.0, Look::Date)), ("1900-02-28".into(), "1900-03-01".into()));
        assert_eq!(moment(44_360.0, Look::Date, true).unwrap(), "2025-06-14");
        assert_eq!(moment(-1.0, Look::Date, false), None);
    }

    #[test]
    fn large_sheets_are_read_in_parts() {
        let row = |i: usize| {
            format!("<row r=\"{0}\"><c r=\"A{0}\"><v>{i}</v></c><c r=\"C{0}\"><v>{i}.5</v></c></row>", i + 1)
        };
        let xml = format!("<sheetData>{}</sheetData>", (0..60_000).map(row).collect::<String>());
        let (book, file) = (Book::default(), xml.as_bytes());
        for size in [1 << 25, 100_000] {
            let open = || Ok(Box::new(Cells::new(&Bytes::new(&file), &book)?) as Box<dyn Sheet>);
            let load = || super::super::grid::table(&open, false, "Test", &Default::default()).unwrap();
            let t = crate::source::tests::with_blocks(size, load);
            let csv::Data::Number(v) = &t.columns[1].data else { panic!() };
            assert_eq!((t.rows, t.columns.len()), (60_000, 2));
            assert!(v.iter().enumerate().all(|(i, v)| v == i as f64 + 0.5));
        }
    }

    #[test]
    fn small_things() {
        assert_eq!(
            (column(b"A1"), column(b"AB12"), column(b"XFD1"), column(b"12")),
            (Some(0), Some(27), Some(16_383), None)
        );
        assert_eq!(digits(0.1 + 0.2), "0.3");
        assert_eq!(digits(1.0 / 3.0), "0.333333333333333");
        assert_eq!(digits(12.5), "12.5");
        assert_eq!(plain(b"a_x000A_b_c_x0041_".to_vec()), b"a\nb_cA");
    }
}
