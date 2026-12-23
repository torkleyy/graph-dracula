//! OpenDocument spreadsheets, from LibreOffice and others.

use super::{
    grid::Grid,
    is_wanted,
    unpack::Zip,
    xml::{Tag, Token, Xml},
};

/// Sheets are not longer than this.
const ROWS: usize = 1 << 20;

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
fn text(x: &mut Xml) -> Vec<u8> {
    let mut out = Vec::new();
    let mut depth = 1;
    while let Some(token) = x.next() {
        match token {
            Token::Open(t) => {
                match t.name {
                    b"annotation" | b"shapes" | b"frame" if !t.empty => {
                        x.text(&[]);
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
    out
}

fn cell(grid: &mut Grid, column: usize, tag: &Tag, text: &[u8]) {
    let get = |name: &[u8]| tag.text(name);
    match tag.get(b"value-type").as_deref() {
        Some(b"float" | b"percentage" | b"currency") => match get(b"value") {
            Some(v) if v.len() <= 16 => grid.number(column, v.as_bytes()),
            Some(v) => {
                let v = v.parse().map_or(v, super::excel::digits);
                grid.number(column, v.as_bytes());
            }
            None => grid.cell(column, text),
        },
        Some(b"date") => grid.cell(column, get(b"date-value").unwrap_or_default().as_bytes()),
        Some(b"time") => {
            let time = get(b"time-value").and_then(|t| clock(&t));
            grid.cell(column, time.as_deref().map_or(text, str::as_bytes));
        }
        Some(b"boolean") => grid.cell(column, get(b"boolean-value").unwrap_or_default().as_bytes()),
        // An error such as #N/A is written as text or as a number.
        _ if text.starts_with(b"#") && tag.get(b"formula").is_some() => {}
        _ => grid.cell(column, get(b"string-value").as_deref().map_or(text, str::as_bytes)),
    }
}

fn sheet(x: &mut Xml) -> Grid {
    let mut grid = Grid::default();
    let (mut at, mut filled, mut times) = (0usize, false, 1);
    while let Some(token) = x.next() {
        match token {
            Token::Open(t) => match t.name {
                b"table-row" => (at, filled, times) = (0, false, t.number(b"number-rows-repeated").unwrap_or(1)),
                b"table-cell" | b"covered-table-cell" => {
                    let count = t.number(b"number-columns-repeated").unwrap_or(1);
                    let text = if t.empty { Vec::new() } else { text(x) };
                    if t.get(b"value-type").is_some() || !text.is_empty() {
                        filled = true;
                        (at..at.saturating_add(count).min(1 << 14)).for_each(|c| cell(&mut grid, c, &t, &text));
                    }
                    at = at.saturating_add(count);
                }
                b"shapes" | b"forms" if !t.empty => _ = x.text(&[]),
                _ => {}
            },
            Token::Close(b"table-row") if filled => {
                grid.end_row();
                grid.repeat_row(times.clamp(1, ROWS) - 1);
            }
            Token::Close(b"table-row") => grid.blank_row(),
            Token::Close(b"table") => break,
            _ => {}
        }
    }
    grid
}

pub fn sheets(zip: &Zip, wanted: &[String]) -> Result<Vec<(String, Grid)>, String> {
    if zip.read("META-INF/manifest.xml").is_ok_and(|m| m.windows(15).any(|w| w == b"encryption-data")) {
        return Err("The file is protected with a password.".into());
    }
    let xml = zip.read("content.xml")?;
    let (mut x, mut out) = (Xml::new(&xml), Vec::new());
    while let Some(t) = x.next() {
        if let Token::Open(t) = t
            && t.name == b"table"
            && !t.empty
        {
            let (name, grid) = (t.text(b"name").unwrap_or_default(), sheet(&mut x));
            if is_wanted(wanted, &name) {
                out.push((name, grid));
            }
        }
    }
    Ok(out)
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
