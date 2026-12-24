//! CSV loading: sniff the format from samples, then parse all columns in parallel.

use crate::{
    numbers::{self, Numbers},
    par,
    source::{Bytes, CUT_OFF, Text, block},
    time::{self, Stamp},
};
use serde::{Deserialize, Serialize};
use std::{
    borrow::Cow,
    cell::Cell,
    collections::{BTreeMap, HashMap},
    hash::{BuildHasherDefault, Hasher},
    sync::{Arc, Mutex},
};

/// Text columns with more distinct values than this are not kept.
const MAX_LABELS: usize = 1 << 16;
const DELIMITERS: [u8; 5] = *b",;\t| ";
/// Up to here, f64 holds every whole number.
pub const EXACT: f64 = (1u64 << 53) as f64;

/// Format settings that replace the detected ones.
#[derive(Clone, Default, PartialEq, Debug, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Overrides {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub delimiter: Option<char>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub decimal: Option<char>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub header: Option<bool>,
    /// Column name (or pattern) → factor for its values.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub scale: BTreeMap<String, f64>,
    /// Every line is a row, even if a quote in it is not closed.
    #[serde(skip)]
    pub lines: bool,
}

impl Overrides {
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }

    /// What this one leaves out is taken from `base`.
    pub fn over(self, base: Self) -> Self {
        let mut scale = base.scale;
        scale.extend(self.scale);
        Self {
            delimiter: self.delimiter.or(base.delimiter),
            decimal: self.decimal.or(base.decimal),
            header: self.header.or(base.header),
            scale,
            lines: self.lines || base.lines,
        }
    }

    pub fn scale(&self, columns: &mut [Column]) {
        for c in columns {
            if let Some(factor) = self.factor(&c.name) {
                c.scale(factor);
            }
        }
    }

    /// The factor for a column. Its exact name wins over a pattern.
    fn factor(&self, column: &str) -> Option<f64> {
        let pattern = || self.scale.iter().find(|(p, _)| glob(p, column)).map(|(_, f)| f);
        self.scale.get(column).or_else(pattern).copied()
    }
}

/// How often a byte occurs. It looks at eight at once by itself, as the compiler does not do so for the release.
fn count(bytes: &[u8], byte: u8) -> usize {
    const LOW: u64 = u64::from_ne_bytes([0x7f; 8]);
    let (words, rest) = bytes.as_chunks::<8>();
    let found = |w: &[u8; 8]| {
        // The bytes in question become 0, and then the only ones that keep a top bit of 0.
        let x = u64::from_ne_bytes(*w) ^ u64::from_ne_bytes([byte; 8]);
        (((x & LOW) + LOW) | x | LOW).count_zeros() as usize
    };
    words.iter().map(found).sum::<usize>() + rest.iter().filter(|b| **b == byte).count()
}

/// Case-insensitive match where `*` stands for any text and `?` for one character.
pub fn glob(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.to_lowercase().chars().collect();
    let t: Vec<char> = text.to_lowercase().chars().collect();
    let (mut i, mut j, mut star) = (0, 0, None);
    while j < t.len() {
        if i < p.len() && p[i] == '*' {
            star = Some((i, j));
            i += 1;
        } else if i < p.len() && (p[i] == '?' || p[i] == t[j]) {
            (i, j) = (i + 1, j + 1);
        } else if let Some((si, sj)) = star {
            star = Some((si, sj + 1));
            (i, j) = (si + 1, sj + 1);
        } else {
            return false;
        }
    }
    p[i..].iter().all(|c| *c == '*')
}

/// Columns that `pattern` refers to: an exact name wins over reading it as a pattern.
pub fn find_columns(pattern: &str, columns: &[String]) -> Vec<usize> {
    if let Some(i) = columns.iter().position(|c| c == pattern) {
        return vec![i];
    }
    (0..columns.len()).filter(|i| glob(pattern, &columns[*i])).collect()
}

pub struct Format {
    pub delimiter: u8,
    pub decimal: u8,
    pub header: bool,
    pub encoding: &'static str,
    /// See `Overrides`.
    pub lines: bool,
}

#[derive(Clone)]
pub enum Data {
    Empty,
    /// Text with too many distinct values to plot.
    Prose,
    Number(Arc<Numbers>),
    /// Nanoseconds since the epoch (or midnight); `i64::MIN` where empty.
    Time {
        ns: Arc<Vec<i64>>,
        stamp: Stamp,
        offset: Option<i32>,
    },
    /// Indices into `labels`, NaN where empty.
    Text {
        codes: Arc<Numbers>,
        labels: Arc<Vec<String>>,
    },
}

#[derive(Clone)]
pub struct Column {
    pub name: String,
    pub unit: Option<String>,
    pub data: Data,
    /// Digits after the decimal separator, as written in the file.
    pub decimals: u8,
    /// Cells that were not empty but did not fit the column type.
    pub bad: usize,
    /// Written as `0x…`, so probably a register.
    pub hex: bool,
    /// Every bit of whole numbers beyond 2⁵³, which `data` rounds; 0 where empty.
    pub exact: Option<Arc<Vec<u64>>>,
}

impl Column {
    /// How many rows it has, unless none of them has a value.
    pub fn rows(&self) -> Option<usize> {
        match &self.data {
            Data::Number(v) | Data::Text { codes: v, .. } => Some(v.len()),
            Data::Time { ns, .. } => Some(ns.len()),
            Data::Empty | Data::Prose => None,
        }
    }

    fn scale(&mut self, factor: f64) {
        let Data::Number(values) = &mut self.data else { return };
        // Dividing by 10 is exact where multiplying by 0.1 is not.
        let inverse = (1.0 / factor).round();
        let exact = (1.0 / factor - inverse).abs() < 1e-9 * inverse.abs();
        *values = Arc::new(values.map(|v| if exact { v / inverse } else { v * factor }));
        self.decimals = (self.decimals as f64 - factor.abs().log10().floor()).clamp(0.0, 9.0) as u8;
        self.exact = None;
    }
}

pub struct Table {
    /// How the text is written; none for files that are not text.
    pub format: Option<Format>,
    /// What kind of file it is, unless it is plain text.
    pub source: &'static str,
    pub columns: Vec<Column>,
    pub rows: usize,
    /// What the user should know about the content.
    pub notes: Vec<String>,
}

impl Table {
    /// Whether there is something to plot, and not only notes.
    pub fn is_useful(&self) -> bool {
        let count = |f: fn(&Data) -> bool| self.columns.iter().filter(|c| f(&c.data)).count();
        let (numbers, times) = (count(|d| matches!(d, Data::Number(_))), count(|d| matches!(d, Data::Time { .. })));
        self.rows > 1 && (numbers > 0 || times > 0 && self.columns.len() > 1)
    }
}

// ---------------------------------------------------------------- fields

struct Reader<'a> {
    data: &'a [u8],
    pos: usize,
    delimiter: u8,
    /// Quoted text ends with its line.
    lines: bool,
}

#[inline(always)]
fn trim(mut b: &[u8]) -> &[u8] {
    while let [b' ' | b'\r' | b'\t', rest @ ..] = b {
        b = rest;
    }
    while let [rest @ .., b' ' | b'\r' | b'\t'] = b {
        b = rest;
    }
    b
}

impl<'a> Reader<'a> {
    /// The next field without quotes and blanks, and whether it ended its record.
    #[inline]
    fn field(&mut self) -> (&'a [u8], bool) {
        let (d, n) = (self.data, self.data.len());
        let mut i = self.pos;
        while i < n && d[i] == b' ' {
            i += 1;
        }
        let mut start = i;
        let mut quoted = None;
        if i < n
            && d[i] == b'"'
            && let Some(end) = self.closing_quote(i + 1)
        {
            start = i + 1;
            i = end;
            quoted = Some(&d[start..i]);
        }
        while i < n && d[i] != self.delimiter && d[i] != b'\n' {
            i += 1;
        }
        let field = quoted.unwrap_or_else(|| trim(&d[start..i]));
        if self.delimiter == b' ' {
            // Aligned columns: a run of blanks is one separator.
            while i < n && matches!(d[i], b' ' | b'\r') {
                i += 1;
            }
            let end = i >= n || d[i] == b'\n';
            self.pos = if end { i + 1 } else { i };
            return (field, end);
        }
        self.pos = i + 1;
        (field, i >= n || d[i] == b'\n')
    }

    /// Where the quoted text from `from` on ends. None if its quote is part of the text: one that is never closed
    /// would otherwise swallow the rows up to the next quote.
    fn closing_quote(&self, from: usize) -> Option<usize> {
        let d = self.data;
        let (mut i, mut lines) = (from, false);
        while *d.get(i)? != b'"' || d.get(i + 1) == Some(&b'"') {
            lines |= d[i] == b'\n';
            if lines && self.lines {
                return None;
            }
            i += if d[i] == b'"' { 2 } else { 1 };
        }
        let after = || d[i + 1..].iter().find(|c| **c == self.delimiter || !matches!(c, b' ' | b'\r' | b'\t'));
        (!lines || after().is_none_or(|c| *c == self.delimiter || *c == b'\n')).then_some(i)
    }

    /// Skips blank lines and `#` comments. False at the end of the data.
    #[inline]
    fn seek_record(&mut self) -> bool {
        let (d, n) = (self.data, self.data.len());
        while self.pos < n {
            match d[self.pos] {
                b'\n' => self.pos += 1,
                b'\r' if d.get(self.pos + 1).is_none_or(|c| *c == b'\n') => self.pos += 2,
                b'#' => self.pos = next_line(d, self.pos),
                _ => return true,
            }
        }
        false
    }

    fn record(&mut self, out: &mut Vec<&'a [u8]>) {
        out.clear();
        loop {
            let (f, end) = self.field();
            out.push(f);
            if end {
                return;
            }
        }
    }
}

fn next_line(d: &[u8], from: usize) -> usize {
    d[from.min(d.len())..].iter().position(|c| *c == b'\n').map_or(d.len(), |i| from + i + 1)
}

pub fn text(field: &[u8]) -> String {
    let s = match std::str::from_utf8(field) {
        Ok(s) => s.to_owned(),
        Err(_) => field.iter().map(|&b| latin1(b)).collect(),
    };
    if s.contains("\"\"") { s.replace("\"\"", "\"") } else { s }
}

/// Windows-1252 differs from Latin-1 only in 0x80..0xa0; keep its common symbols.
pub fn latin1(b: u8) -> char {
    match b {
        0x80 => '€',
        0x85 => '…',
        0x89 => '‰',
        0x91 | 0x92 => '\'',
        0x93 | 0x94 => '"',
        0x96 | 0x97 => '–',
        _ => b as char,
    }
}

pub fn is_null(f: &[u8]) -> bool {
    f.is_empty()
        || matches!(f.len(), 1..=5)
            && ["nan", "null", "n/a", "na", "none", "-", "--", "?", ":", "nil", "#n/a"]
                .iter()
                .any(|w| f.eq_ignore_ascii_case(w.as_bytes()))
}

// ---------------------------------------------------------------- numbers

const POW10: [f64; 23] = [
    1e0, 1e1, 1e2, 1e3, 1e4, 1e5, 1e6, 1e7, 1e8, 1e9, 1e10, 1e11, 1e12, 1e13, 1e14, 1e15, 1e16, 1e17, 1e18, 1e19, 1e20,
    1e21, 1e22,
];

/// Parses a number with separated thousands, such as `1.234,5`, `1,234.5` or `1'234.5`.
#[cold]
fn grouped(b: &[u8], decimal: u8) -> Option<f64> {
    let group = *b.iter().find(|c| matches!(c, b'.' | b',' | b'\''))?;
    let (whole, rest) = b.split_at(b.iter().position(|c| *c == decimal).unwrap_or(b.len()));
    let digits = whole.strip_prefix(b"-").or(whole.strip_prefix(b"+")).unwrap_or(whole);
    let mut parts = digits.split(|c| *c == group);
    let first = parts.next().filter(|p| matches!(p, [b'1'..=b'9', ..]) && p.len() <= 3)?;
    let threes = parts.all(|p| p.len() == 3 && p.iter().all(u8::is_ascii_digit));
    if group == decimal || !threes || !first.iter().all(u8::is_ascii_digit) {
        return None;
    }
    let plain: Vec<u8> = whole.iter().filter(|c| **c != group).chain(rest).copied().collect();
    number(&plain, decimal)
}

/// All 64 bits of a whole number, which may be negative or `0x…`.
fn whole(b: &[u8]) -> Option<u64> {
    let digits = b.strip_prefix(b"-").or(b.strip_prefix(b"+")).unwrap_or(b);
    let s = std::str::from_utf8(digits).ok()?;
    let v = match s.strip_prefix("0x").or(s.strip_prefix("0X")) {
        Some(hex) => u64::from_str_radix(hex, 16).ok()?,
        None => s.parse().ok()?,
    };
    Some(if b[0] == b'-' { v.wrapping_neg() } else { v })
}

/// Parses a decimal or `0x` number that fills the whole field.
#[inline]
pub fn number(b: &[u8], decimal: u8) -> Option<f64> {
    let (neg, start) = match b.first()? {
        b'-' => (true, 1),
        b'+' => (false, 1),
        _ => (false, 0),
    };
    let mut i = start;
    let (mut mantissa, mut digits, mut exp) = (0u64, 0usize, 0i32);
    while let Some(c) = b.get(i).filter(|c| c.is_ascii_digit()) {
        mantissa = mantissa.wrapping_mul(10).wrapping_add((c - b'0') as u64);
        digits += 1;
        i += 1;
    }
    if b.get(i) == Some(&decimal) {
        i += 1;
        while let Some(c) = b.get(i).filter(|c| c.is_ascii_digit()) {
            mantissa = mantissa.wrapping_mul(10).wrapping_add((c - b'0') as u64);
            digits += 1;
            exp -= 1;
            i += 1;
        }
    }
    if digits == 0 {
        return None;
    }
    if i < b.len() {
        match b[i] {
            b'e' | b'E' => {
                i += 1;
                let neg = b.get(i) == Some(&b'-');
                i += matches!(b.get(i), Some(b'-' | b'+')) as usize;
                let from = i;
                let mut e = 0i32;
                while let Some(c) = b.get(i).filter(|c| c.is_ascii_digit()) {
                    e = (e * 10 + (c - b'0') as i32).min(9999);
                    i += 1;
                }
                if i == from || i != b.len() {
                    return None;
                }
                exp += if neg { -e } else { e };
            }
            b'x' | b'X' if i == start + 1 && b[start] == b'0' => {
                let hex = std::str::from_utf8(&b[i + 1..]).ok()?;
                let v = u64::from_str_radix(hex, 16).ok()? as f64;
                return Some(if neg { -v } else { v });
            }
            _ => return grouped(b, decimal),
        }
    }
    // Exact when the mantissa and the power of ten are both exact doubles.
    if digits <= 19 && mantissa <= 1 << 53 && exp.abs() <= 22 {
        let m = mantissa as f64;
        let v = if exp < 0 { m / POW10[-exp as usize] } else { m * POW10[exp as usize] };
        return Some(if neg { -v } else { v });
    }
    let s = std::str::from_utf8(b).ok()?;
    if decimal == b'.' { s.parse().ok() } else { s.replace(decimal as char, ".").parse().ok() }
}

// ---------------------------------------------------------------- sniffing

#[derive(Clone, Copy, PartialEq, Debug)]
enum Kind {
    Number,
    Time(Stamp, Option<i32>),
    Text,
    Skip,
}

struct Layout {
    format: Format,
    names: Vec<String>,
    units: Vec<Option<String>>,
}

pub fn is_stamp(f: &[u8]) -> bool {
    f.first().is_some_and(u8::is_ascii_alphanumeric) && f.len() >= 4 && time::detect(&[f]).is_some()
}

pub fn is_typed(f: &[u8], decimal: u8) -> bool {
    number(f, decimal).is_some() || is_stamp(f)
}

struct Records<'a> {
    /// Byte offset and fields of each record.
    rows: Vec<(usize, Vec<&'a [u8]>)>,
    width: usize,
    score: f64,
}

/// The cells of a single line.
pub fn cells(line: &[u8], delimiter: u8) -> Vec<&[u8]> {
    let mut cells = Vec::new();
    if !line.is_empty() {
        Reader { data: line, pos: 0, delimiter, lines: true }.record(&mut cells);
    }
    cells
}

fn records(data: &[u8], delimiter: u8, lines: bool, limit: usize) -> Records<'_> {
    let mut r = Reader { data, pos: 0, delimiter, lines };
    let mut rows = Vec::new();
    // Keep `#` lines here: they may hold the header.
    while r.pos < data.len() && rows.len() < limit {
        if matches!(data[r.pos], b'\n' | b'\r') {
            r.pos += 1;
            continue;
        }
        let (at, mut f) = (r.pos, Vec::new());
        r.record(&mut f);
        rows.push((at, f));
    }
    let mut counts = HashMap::new();
    for (_, f) in &rows {
        *counts.entry(f.len()).or_insert(0usize) += 1;
    }
    let (width, hits) = counts.into_iter().max_by_key(|(w, n)| (*n, *w)).unwrap_or((1, 0));
    let decimal = if delimiter == b',' { b'.' } else { b',' };
    let (mut typed, mut cells) = (0, 0);
    for f in rows.iter().map(|(_, f)| f).filter(|f| f.len() == width).skip(1).take(50).flatten() {
        cells += !f.is_empty() as usize;
        typed += (!f.is_empty() && (is_typed(f, b'.') || is_typed(f, decimal))) as usize;
    }
    let score = if width < 2 || rows.is_empty() {
        0.0
    } else {
        let consistent = hits as f64 / rows.len() as f64;
        consistent * (0.3 + 0.7 * typed as f64 / (cells as f64).max(1.0)) - if delimiter == b' ' { 0.1 } else { 0.0 }
    };
    Records { rows, width, score }
}

/// `Name [unit]` or `Name (unit)` → name and unit.
fn split_unit(name: &str) -> (String, Option<String>) {
    let t = name.trim();
    for (open, close) in [('[', ']'), ('(', ')')] {
        if let Some(rest) = t.strip_suffix(close)
            && let Some(i) = rest.rfind(open)
        {
            let unit = rest[i + 1..].trim();
            let base = t[..i].trim_end_matches([' ', '_', '/']);
            // `Error[0]` is an index, not a unit.
            let is_index = unit.parse::<f64>().is_ok();
            if !base.is_empty() && !unit.is_empty() && !is_index && unit.chars().count() <= 12 {
                return (base.to_owned(), Some(unit.to_owned()));
            }
        }
    }
    (t.to_owned(), None)
}

/// The names of columns, each one different, and their units.
pub fn headings(raw: Vec<String>) -> (Vec<String>, Vec<Option<String>>) {
    further_headings(&[], raw)
}

/// The same for columns that come after others.
fn further_headings(before: &[String], raw: Vec<String>) -> (Vec<String>, Vec<Option<String>>) {
    let mut seen: HashMap<String, usize> = before.iter().map(|n| (n.clone(), 1)).collect();
    let one = |(c, raw): (usize, String)| {
        let c = before.len() + c;
        let (mut name, unit) = split_unit(&raw);
        if name.is_empty() {
            name = format!("Column {}", c + 1);
        }
        let mut n = seen.get(&name).copied().unwrap_or(0) + 1;
        let first = name.clone();
        while n > 1 && seen.contains_key(&name) {
            name = format!("{first} ({n})");
            n += 1;
        }
        // The next number is likely free.
        seen.insert(first, n.max(2) - 1);
        seen.entry(name.clone()).or_insert(1);
        (name, unit)
    };
    raw.into_iter().enumerate().map(one).unzip()
}

pub fn names_time(name: &str) -> bool {
    let name = name.to_lowercase();
    ["time", "date", "stamp", "zeit", "datum"].iter().any(|w| name.contains(w))
}

fn decimal_of<'a>(cells: impl Iterator<Item = &'a [u8]> + Clone) -> u8 {
    // Counts what is a number only with this separator, or more likely with it: 1.234 may have thousands.
    let count = |sep: u8, other: u8| {
        let fits = |f: &&[u8]| number(f, sep).is_some() && (f.contains(&sep) || number(f, other).is_none());
        cells.clone().filter(fits).count()
    };
    if count(b',', b'.') > count(b'.', b',') { b',' } else { b'.' }
}

/// What the filled cells of a column are, going by some of them.
fn kind_of<C: AsRef<[u8]>>(name: &str, cells: &[C], decimal: u8) -> Kind {
    let cells: Vec<&[u8]> = cells.iter().map(C::as_ref).collect();
    let cells = &cells[..];
    let numeric = cells.iter().filter(|c| number(c, decimal).is_some()).count();
    let packed = names_time(name) && !cells.is_empty() && cells.iter().all(|c| matches!(c.len(), 8 | 14));
    if numeric * 50 >= cells.len() * 49 && !packed {
        Kind::Number
    } else if let Some((stamp, offset)) = time::detect(cells) {
        Kind::Time(stamp, offset)
    } else if numeric == cells.len() {
        Kind::Number
    } else {
        Kind::Text
    }
}

fn decimals_of<C: AsRef<[u8]>>(cells: &[C], decimal: u8) -> u8 {
    let places = |c: &[u8]| c.iter().position(|b| *b == decimal).map_or(0, |i| c.len() - i - 1);
    cells.iter().map(|c| places(c.as_ref())).max().unwrap_or(0).min(9) as u8
}

fn is_hex<C: AsRef<[u8]>>(cells: &[C]) -> bool {
    cells.iter().any(|f| f.as_ref().starts_with(b"0x") || f.as_ref().starts_with(b"0X"))
}

/// Finds out how a text is written, and where its first row is.
fn sniff(data: &[u8], overrides: &Overrides, encoding: &'static str) -> Result<(usize, Layout), String> {
    let mut start = 0;
    let mut forced = overrides.delimiter.map(|c| c as u8);
    // Excel's explicit `sep=;` first line.
    if data.len() > 5 && data[..4].eq_ignore_ascii_case(b"sep=") {
        forced = forced.or(Some(data[4]));
        start = next_line(data, 0);
    }
    let mut head = &data[start..data.len().min(start + (1 << 18))];
    if start + head.len() < data.len()
        && let Some(end) = head.iter().rposition(|c| *c == b'\n')
    {
        head = &head[..=end];
    }
    let delimiter = forced.unwrap_or_else(|| {
        let scored = DELIMITERS.map(|d| (records(head, d, overrides.lines, 200).score, d));
        // The first candidate wins ties; a single column has no delimiter at all.
        scored.iter().rev().max_by(|a, b| a.0.total_cmp(&b.0)).filter(|s| s.0 > 0.2).map_or(b',', |s| s.1)
    });
    let Records { rows, width, .. } = records(head, delimiter, overrides.lines, 400);
    if rows.is_empty() {
        return Err("The file is empty.".into());
    }

    let decimal = overrides.decimal.map(|c| c as u8).unwrap_or_else(|| {
        if delimiter == b',' { b'.' } else { decimal_of(rows.iter().flat_map(|(_, f)| f).copied()) }
    });

    // The table starts at the first record of the usual width; lines above are a preamble.
    let mut first = rows.iter().position(|(_, f)| f.len() == width).unwrap_or(0);
    let typed_cells = |f: &[&[u8]]| f.iter().filter(|c| is_typed(c, decimal)).count();
    // A header may be one field shorter or longer than its rows (trailing delimiter).
    if first > 0 && typed_cells(&rows[first].1) > 0 {
        let above = &rows[first - 1].1;
        if above.len().abs_diff(width) == 1 && above.len() > 1 && typed_cells(above) == 0 {
            first -= 1;
        }
    }

    let body = &rows[(first + 1).min(rows.len())..];
    let below = |c: usize| {
        let cells = body.iter().skip(1).filter_map(move |(_, f)| f.get(c).copied()).filter(|f| !is_null(f));
        let (mut typed, mut all) = (0, 0);
        for cell in cells.take(20) {
            typed += is_typed(cell, decimal) as usize;
            all += 1;
        }
        all > 0 && typed * 2 > all
    };
    let typed_below: Vec<bool> = (0..width).map(below).collect();

    let head_row = &rows[first].1;
    let mut votes = 0i32;
    for (c, cell) in head_row.iter().enumerate() {
        // A device sends `nan` for a sensor that fails, even in the first line.
        let missing = cell.is_empty() || overrides.lines && is_null(cell);
        if typed_below.get(c) == Some(&true) && !missing {
            votes += if is_typed(cell, decimal) { -1 } else { 1 };
        }
    }
    let nameless = overrides.lines && head_row.iter().all(|c| is_null(c));
    let named = votes > 0 || (votes == 0 && typed_cells(head_row) == 0);
    let has_header = overrides.header.unwrap_or(named && !nameless);

    let mut names = vec![String::new(); width];
    let mut body_at = first;
    if has_header {
        for (c, name) in names.iter_mut().enumerate() {
            let raw = head_row.get(c).map(|f| text(f)).unwrap_or_default();
            *name = if c == 0 { raw.trim_start_matches(['#', '%', ' ']).to_owned() } else { raw };
        }
        body_at += 1;
    }
    let (names, mut units) = headings(names);
    if has_header {
        // A second header row with units: text where the rows below hold numbers.
        if let Some((_, u)) = rows.get(body_at) {
            let typed = (0..width).filter(|c| typed_below[*c]).count();
            let texty = (0..width)
                .filter(|c| typed_below[*c] && u.get(*c).is_some_and(|f| !is_null(f) && !is_typed(f, decimal)))
                .count();
            if typed > 0 && texty * 2 > typed {
                for (c, f) in u.iter().enumerate().take(width).filter(|(_, f)| !f.is_empty()) {
                    let s = text(f);
                    units[c] = Some(s.trim_matches(['[', ']', '(', ')', ' ']).to_owned());
                }
                body_at += 1;
            }
        }
    }
    let data_start = start + rows.get(body_at).map_or(head.len(), |r| r.0);
    let format = Format { delimiter, decimal, header: has_header, encoding, lines: overrides.lines };
    Ok((data_start.min(data.len()), Layout { format, names, units }))
}

/// Filled cells of each column from all over the file, so that late surprises are rare.
#[derive(Default)]
struct Samples(Vec<Vec<Vec<u8>>>);

impl Samples {
    /// Adds some from places that are evenly spread.
    fn take(&mut self, body: &[u8], format: &Format, windows: usize) {
        let mut fields = Vec::new();
        for w in 0..windows {
            let at = body.len() / windows * w;
            let at = if w == 0 { 0 } else { next_line(body, at) };
            let mut r = Reader { data: body, pos: at, delimiter: format.delimiter, lines: format.lines };
            for _ in 0..64 {
                if !r.seek_record() {
                    break;
                }
                r.record(&mut fields);
                for (cells, f) in self.0.iter_mut().zip(&fields) {
                    if !is_null(f) {
                        cells.push(f.to_vec());
                    }
                }
            }
            if body.len() < 1 << 16 && w == 0 && r.pos >= body.len() {
                break;
            }
        }
    }

    fn kind(&self, column: usize, l: &Layout) -> Kind {
        kind_of(&l.names[column], &self.0[column], l.format.decimal)
    }
}

// ---------------------------------------------------------------- parsing

#[derive(Default)]
struct Fx(u64);

impl Hasher for Fx {
    fn write(&mut self, bytes: &[u8]) {
        for c in bytes.chunks(8) {
            let mut w = [0; 8];
            w[..c.len()].copy_from_slice(c);
            self.0 = (self.0.rotate_left(5) ^ u64::from_le_bytes(w)).wrapping_mul(0x517c_c1b7_2722_0a95);
        }
    }

    fn finish(&self) -> u64 {
        self.0 ^ (self.0 >> 29)
    }
}

type Dictionary<'a> = HashMap<&'a [u8], u32, BuildHasherDefault<Fx>>;

enum Buffer<'a> {
    Skip,
    Number { v: Vec<f64>, decimal: u8, bad: usize },
    Time { v: Vec<i64>, stamp: Stamp, bad: usize },
    Text { v: Vec<u32>, words: Vec<&'a [u8]>, map: Dictionary<'a>, last: (&'a [u8], u32) },
}

const NO_TEXT: u32 = u32::MAX;

impl<'a> Buffer<'a> {
    fn new(kind: Kind, decimal: u8, rows: usize) -> Self {
        match kind {
            Kind::Skip => Self::Skip,
            Kind::Number => Self::Number { v: Vec::with_capacity(rows), decimal, bad: 0 },
            Kind::Time(stamp, _) => Self::Time { v: Vec::with_capacity(rows), stamp, bad: 0 },
            Kind::Text => Self::Text {
                v: Vec::with_capacity(rows),
                words: Vec::new(),
                map: Dictionary::default(),
                last: (b"", NO_TEXT),
            },
        }
    }

    #[inline]
    fn push(&mut self, f: &'a [u8]) {
        match self {
            Self::Skip => {}
            Self::Number { v, decimal, bad } => v.push(number(f, *decimal).unwrap_or_else(|| {
                *bad += !is_null(f) as usize;
                f64::NAN
            })),
            Self::Time { v, stamp, bad } => v.push(match time::parse(f, *stamp) {
                Some(p) => p.ns,
                None => {
                    *bad += !is_null(f) as usize;
                    i64::MIN
                }
            }),
            Self::Text { v, words, map, last } => {
                if f != last.0 {
                    let code = if f.is_empty() || words.len() > MAX_LABELS {
                        NO_TEXT
                    } else {
                        *map.entry(f).or_insert_with(|| {
                            words.push(f);
                            words.len() as u32 - 1
                        })
                    };
                    *last = (f, code);
                }
                v.push(last.1);
            }
        }
    }
}

fn parse_chunk<'a>(data: &'a [u8], format: &Format, kinds: &[Kind], rows: usize) -> Vec<Buffer<'a>> {
    let mut out: Vec<_> = kinds.iter().map(|k| Buffer::new(*k, format.decimal, rows)).collect();
    let mut r = Reader { data, pos: 0, delimiter: format.delimiter, lines: format.lines };
    while r.seek_record() {
        let mut ended = false;
        for b in &mut out {
            if ended {
                b.push(b"");
            } else {
                let (f, end) = r.field();
                b.push(f);
                ended = end;
            }
        }
        while !ended {
            ended = r.field().1;
        }
    }
    out
}

/// Cuts the data at record boundaries, taking quoted line breaks into account.
fn split(data: &[u8], lines: bool, parts: usize) -> Vec<&[u8]> {
    let size = data.len().div_ceil(parts.max(1)).max(1);
    let chunks: Vec<_> = data.chunks(size).collect();
    let quotes = par::map(chunks.len(), |k| count(chunks[k], b'"'));
    let balanced = !lines && quotes.iter().sum::<usize>() % 2 == 0;
    let (mut out, mut from, mut inside) = (Vec::new(), 0, false);
    for (k, n) in quotes.iter().enumerate() {
        inside ^= balanced && n % 2 == 1;
        let mut at = ((k + 1) * size).min(data.len());
        let mut quoted = inside;
        while at < data.len() && (quoted || data[at - 1] != b'\n') {
            quoted ^= balanced && data[at] == b'"';
            at += 1;
        }
        if at > from {
            out.push(&data[from..at]);
            from = at;
        }
    }
    out
}

/// One part of the data for each core.
fn shares(data: &[u8], lines: bool) -> Vec<&[u8]> {
    split(data, lines, (data.len() >> 19).clamp(1, par::cores()))
}

/// Reads a column of whole numbers again, without rounding. None if it holds other numbers, too.
fn parse_exact(data: &[u8], format: &Format, column: usize) -> Option<Vec<u64>> {
    let parts = shares(data, format.lines);
    let chunks = par::map(parts.len(), |k| {
        let mut r = Reader { data: parts[k], pos: 0, delimiter: format.delimiter, lines: format.lines };
        let (mut fields, mut out) = (Vec::new(), Vec::new());
        while r.seek_record() {
            r.record(&mut fields);
            let cell = fields.get(column).copied().unwrap_or_default();
            out.push(match whole(cell) {
                Some(v) => v,
                None if number(cell, format.decimal).is_some() => return None,
                None => 0,
            });
        }
        Some(out)
    });
    Some(chunks.into_iter().collect::<Option<Vec<_>>>()?.concat())
}

/// Reads some more rows of the columns.
fn parse_columns(data: &[u8], format: &Format, kinds: &[Kind], out: &mut [Building]) {
    let parts = shares(data, format.lines);
    let head = &data[..data.len().min(1 << 16)];
    let lines = head.iter().filter(|c| **c == b'\n').count().max(1);
    let line = head.len() as f64 / lines as f64;
    let chunks = par::map(parts.len(), |k| {
        let rows = (parts[k].len() as f64 / line * 1.05) as usize + 16;
        parse_chunk(parts[k], format, kinds, rows)
    });

    // Turn chunks × columns into columns × chunks and join the columns in parallel.
    let mut columns: Vec<Vec<Buffer>> = kinds.iter().map(|_| Vec::new()).collect();
    for chunk in chunks {
        for (c, b) in columns.iter_mut().zip(chunk) {
            c.push(b);
        }
    }
    let columns: Vec<_> = out.iter_mut().zip(columns).map(|c| Mutex::new(Some(c))).collect();
    par::map(columns.len(), |i| {
        if let Some((b, parts)) = columns[i].lock().unwrap().take() {
            parts.into_iter().for_each(|p| b.add(p));
        }
    });
}

enum Filling {
    Skip,
    Number(numbers::Builder),
    Time(Vec<i64>, Stamp, Option<i32>),
    Text(numbers::Builder, HashMap<Box<[u8]>, u32, BuildHasherDefault<Fx>>),
    /// Text with too many words.
    Prose,
}

/// A column that becomes longer with each part of the file.
struct Building {
    data: Filling,
    rows: usize,
    /// Cells that have a value, and those that do not fit.
    filled: usize,
    bad: usize,
    /// Whether some numbers are too large for f64 to hold every bit of them.
    large: bool,
}

impl Building {
    /// The first `rows` are empty.
    fn new(kind: Kind, rows: usize) -> Self {
        let empty = || {
            let mut b = numbers::Builder::default();
            (0..rows).for_each(|_| b.push(f64::NAN));
            b
        };
        let data = match kind {
            Kind::Skip => Filling::Skip,
            Kind::Number => Filling::Number(empty()),
            Kind::Time(stamp, offset) => Filling::Time(vec![i64::MIN; rows], stamp, offset),
            Kind::Text => Filling::Text(empty(), HashMap::default()),
        };
        Self { data, rows, filled: 0, bad: 0, large: false }
    }

    fn add(&mut self, part: Buffer) {
        match (&mut self.data, part) {
            (Filling::Number(out), Buffer::Number { v, bad, .. }) => {
                for part in v.chunks(numbers::CHUNK) {
                    self.filled += part.iter().filter(|v| !v.is_nan()).count();
                    self.large |= part.iter().any(|v| v.abs() > EXACT);
                    out.extend(part);
                }
                (self.rows, self.bad) = (self.rows + v.len(), self.bad + bad);
            }
            (Filling::Time(out, ..), Buffer::Time { v, bad, .. }) => {
                self.filled += v.iter().filter(|v| **v != i64::MIN).count();
                (self.rows, self.bad) = (self.rows + v.len(), self.bad + bad);
                append(out, &v);
            }
            (Filling::Text(out, map), Buffer::Text { v, words, .. }) => {
                let mut code = |w: &&[u8]| {
                    if let Some(code) = map.get(*w) {
                        return *code as f64;
                    }
                    let new = map.len() as u32;
                    map.insert((*w).into(), new);
                    new as f64
                };
                let codes: Vec<f64> = words.iter().map(&mut code).collect();
                v.iter().for_each(|c| out.push(codes.get(*c as usize).copied().unwrap_or(f64::NAN)));
                self.rows += v.len();
                if map.len() > MAX_LABELS {
                    self.data = Filling::Prose;
                }
            }
            (Filling::Prose, Buffer::Text { v, .. }) => self.rows += v.len(),
            _ => {}
        }
    }

    /// Whether too many cells do not fit the kind of the column.
    fn misread(&self) -> bool {
        matches!(self.data, Filling::Number(_) | Filling::Time(..)) && too_many(self.bad, self.filled)
    }

    fn finish(self) -> Data {
        match self.data {
            Filling::Skip => Data::Empty,
            Filling::Prose => Data::Prose,
            Filling::Number(_) if self.filled == 0 && self.bad == 0 => Data::Empty,
            Filling::Number(v) => Data::Number(Arc::new(v.finish())),
            Filling::Time(mut v, stamp, offset) => {
                if v.capacity() > v.len() / 8 * 9 {
                    v.shrink_to_fit();
                }
                Data::Time { ns: Arc::new(v), stamp, offset }
            }
            Filling::Text(_, map) if map.is_empty() => Data::Empty,
            Filling::Text(v, map) => {
                let mut words: Vec<_> = map.into_iter().collect();
                words.sort_unstable_by_key(|w| w.1);
                two_state(v.finish(), words.iter().map(|w| text(&w.0)).collect())
            }
        }
    }
}

/// Without room for twice as many, as there may be more than the memory has.
pub fn append<T: Copy>(all: &mut Vec<T>, more: &[T]) {
    if all.capacity() - all.len() < more.len() {
        all.reserve_exact(more.len().max(all.len() / 4));
    }
    all.extend_from_slice(more);
}

fn is_switch(on: &str, off: &str) -> bool {
    const OFF: [&str; 7] = ["false", "off", "no", "inactive", "closed", "low", "nein"];
    const ON: [&str; 7] = ["true", "on", "yes", "active", "open", "high", "ja"];
    let has = |set: &[&str], s: &str| set.iter().any(|w| s.eq_ignore_ascii_case(w));
    has(&ON, on) && has(&OFF, off)
}

/// Gives on/off style words the values 1 and 0, whichever came first in the file.
pub fn two_state(mut codes: Numbers, mut labels: Vec<String>) -> Data {
    if labels.len() == 2 && is_switch(&labels[0], &labels[1]) {
        labels.swap(0, 1);
        codes = codes.map(|c| 1.0 - c);
    }
    Data::Text { codes: Arc::new(codes), labels: Arc::new(labels) }
}

/// The text as UTF-8, or as a legacy encoding that has ASCII in common with it.
pub fn decode(bytes: &[u8]) -> (Cow<'_, [u8]>, &'static str) {
    let utf16 = |swap: bool| {
        let units = bytes[2..].as_chunks().0.iter();
        let units = units.map(|c| if swap { u16::from_be_bytes(*c) } else { u16::from_le_bytes(*c) });
        let s: String = char::decode_utf16(units).map(|c| c.unwrap_or('\u{fffd}')).collect();
        Cow::Owned(s.into_bytes())
    };
    match bytes {
        [0xef, 0xbb, 0xbf, rest @ ..] => (Cow::Borrowed(rest), "UTF-8"),
        [0xff, 0xfe, ..] => (utf16(false), "UTF-16"),
        [0xfe, 0xff, ..] => (utf16(true), "UTF-16"),
        _ => {
            let head = &bytes[..bytes.len().min(1 << 20)];
            let legacy = std::str::from_utf8(head).is_err_and(|e| e.error_len().is_some());
            (Cow::Borrowed(bytes), if legacy { "Latin-1" } else { "UTF-8" })
        }
    }
}

/// Whether lines end with a lone `\r`, as in “CSV (Macintosh)” from Excel. Quoted cells may have a few `\n` then.
fn has_cr_lines(data: &[u8]) -> bool {
    let head = &data[..data.len().min(1 << 16)];
    let lone = |(i, c): &(usize, &u8)| **c == b'\r' && data.get(i + 1) != Some(&b'\n');
    head.iter().enumerate().filter(lone).count() > head.iter().filter(|c| **c == b'\n').count()
}

fn too_many(bad: usize, filled: usize) -> bool {
    bad * 20 > filled
}

/// Whether too many cells do not fit the kind of their column.
fn misread(data: &Data, bad: usize) -> bool {
    let filled = match data {
        Data::Number(v) => v.iter().filter(|v| !v.is_nan()).count(),
        Data::Time { ns, .. } => ns.iter().filter(|v| **v != i64::MIN).count(),
        _ => return false,
    };
    too_many(bad, filled)
}

/// Passes all cells of a column to a function, some at a time.
pub type Cells<'c> = dyn Fn(&mut dyn FnMut(&[&[u8]])) -> Result<(), String> + 'c;

/// A column that its file has as text, which may still be numbers or times.
pub fn text_column(name: String, unit: Option<String>, pass: &Cells) -> Result<Column, String> {
    let mut samples: Vec<Vec<u8>> = Vec::new();
    let mut found: Option<(Kind, u8, Building)> = None;
    let look = |samples: &[Vec<u8>]| {
        let decimal = decimal_of(samples.iter().map(Vec::as_slice));
        (kind_of(&name, samples, decimal), decimal)
    };
    let add = |cells: &[&[u8]], (kind, decimal, out): &mut (Kind, u8, Building)| {
        let mut b = Buffer::new(*kind, *decimal, cells.len());
        cells.iter().for_each(|c| b.push(trim(c)));
        out.add(b);
    };
    let mut empty = 0;
    pass(&mut |cells| {
        let filled = cells.iter().map(|c| trim(c)).filter(|c| !is_null(c));
        let most = if found.is_none() { 1000 } else { 100 };
        samples.extend(filled.step_by((cells.len() / most).max(1)).map(<[u8]>::to_vec));
        if found.is_none() && samples.is_empty() {
            empty += cells.len();
            return;
        }
        let found = found.get_or_insert_with(|| {
            let (kind, decimal) = look(&samples);
            (kind, decimal, Building::new(kind, empty))
        });
        add(cells, found);
    })?;
    let (mut kind, mut decimal, mut b) = found.unwrap_or_else(|| (Kind::Number, b'.', Building::new(Kind::Number, 0)));
    let again = |kind, decimal| {
        let mut now = (kind, decimal, Building::new(kind, 0));
        pass(&mut |cells| add(cells, &mut now)).map(|()| now)
    };
    if (kind, decimal) != look(&samples) && !samples.is_empty() {
        (kind, decimal) = look(&samples);
        (_, _, b) = again(kind, decimal)?;
    }
    if b.misread() {
        (_, _, b) = again(Kind::Text, decimal)?;
    }
    let (hex, decimals, bad) = (is_hex(&samples), decimals_of(&samples, decimal), b.bad);
    let mut exact = None;
    if b.large && decimals == 0 && !names_time(&name) {
        let mut all = Some(Vec::with_capacity(b.rows));
        let bits = |c: &&[u8]| match whole(trim(c)) {
            None if number(trim(c), decimal).is_some() => None,
            v => Some(v.unwrap_or(0)),
        };
        pass(&mut |cells| {
            all = all.take().and_then(|mut all| {
                append(&mut all, &cells.iter().map(bits).collect::<Option<Vec<_>>>()?);
                Some(all)
            });
        })?;
        exact = all.map(Arc::new);
    }
    Ok(Column { name, unit, data: b.finish(), decimals, bad, hex, exact })
}

// ---------------------------------------------------------------- blocks

/// Some rows of a text, of which the last one is complete.
#[derive(Default)]
pub struct Block {
    pub text: Vec<u8>,
    /// The names of further columns that no block before this one had.
    pub added: Vec<String>,
    /// The decimal separator, if it is known.
    pub decimal: Option<u8>,
}

/// Gives a text block by block, so that it does not have to fit into the memory.
pub trait Blocks {
    fn next(&mut self) -> Result<Option<Block>, String>;
}

/// Starts from the beginning.
pub type Open<'o> = dyn Fn() -> Result<Box<dyn Blocks + 'o>, String> + 'o;

/// The blocks of a text file.
struct FileBlocks<'a> {
    text: Text<'a>,
    /// What was read of the next block.
    rest: Vec<u8>,
    lines: bool,
    /// Whether lines end with a lone `\r`.
    old: Option<bool>,
    encoding: &'a Cell<&'static str>,
    cut_off: &'a Cell<bool>,
}

/// Where the last record ends that is complete, taking quoted line breaks into account.
fn last_end(data: &[u8], lines: bool) -> Option<usize> {
    /// Cells are not longer than this. A quote without an end would keep everything after it back.
    const LONGEST: usize = 1 << 20;
    let end = data.iter().rposition(|c| *c == b'\n')? + 1;
    if lines || count(&data[..end], b'"').is_multiple_of(2) {
        return Some(end);
    }
    let mut inside = true;
    for i in (end.saturating_sub(LONGEST)..end).rev() {
        inside ^= data[i] == b'"';
        if !inside && i > 0 && data[i - 1] == b'\n' {
            return Some(i);
        }
    }
    Some(end)
}

impl Blocks for FileBlocks<'_> {
    fn next(&mut self) -> Result<Option<Block>, String> {
        let mut out = std::mem::take(&mut self.rest);
        loop {
            let from = out.len();
            let goal = from.max(1) + block();
            let mut ended = false;
            out.reserve_exact(goal - from);
            while out.len() < goal && !ended {
                ended = self.text.fill(&mut out, goal - from)? == 0;
            }
            if self.old.is_none() {
                self.old = Some(has_cr_lines(&out));
                let legacy =
                    std::str::from_utf8(&out[..out.len().min(1 << 20)]).is_err_and(|e| e.error_len().is_some());
                self.encoding.set(if self.text.is_wide() { "UTF-16" } else { ["UTF-8", "Latin-1"][legacy as usize] });
            }
            if self.old == Some(true) {
                out[from..].iter_mut().filter(|c| **c == b'\r').for_each(|c| *c = b'\n');
            }
            if ended {
                self.cut_off.set(self.text.is_cut_off());
                return Ok((!out.is_empty()).then(|| Block { text: out, ..Default::default() }));
            }
            if let Some(end) = last_end(&out, self.lines) {
                self.rest = out.split_off(end);
                return Ok(Some(Block { text: out, ..Default::default() }));
            }
        }
    }
}

/// The rows of a text, which can be read several times.
struct Rows<'r, 'o> {
    open: &'r Open<'o>,
    /// The first block and what follows, until they are read. A text with only one block stays in the memory.
    first: Option<Block>,
    rest: Option<Box<dyn Blocks + 'o>>,
    /// Where the rows start in the first block.
    start: usize,
}

impl Rows<'_, '_> {
    fn pass(&mut self, each: &mut dyn FnMut(&[u8], Vec<String>)) -> Result<(), String> {
        if self.rest.is_none() && self.first.is_none() {
            let mut rest = (self.open)()?;
            (self.first, self.rest) = (Some(rest.next()?.unwrap_or_default()), Some(rest));
        }
        let first = self.first.take().unwrap_or_default();
        each(&first.text[self.start.min(first.text.len())..], Vec::new());
        let Some(mut rest) = self.rest.take() else {
            self.first = Some(first);
            return Ok(());
        };
        let mut next = rest.next()?;
        if next.is_none() {
            self.first = Some(first);
            return Ok(());
        }
        drop(first);
        while let Some(b) = next {
            each(&b.text, b.added);
            next = rest.next()?;
        }
        Ok(())
    }
}

/// Loads a text that is in the memory.
pub fn load(text: &[u8], overrides: &Overrides) -> Result<Table, String> {
    load_file(&Bytes::new(&text), overrides)
}

pub fn load_file(bytes: &Bytes, overrides: &Overrides) -> Result<Table, String> {
    let (encoding, cut_off) = (Cell::new(""), Cell::new(false));
    let open = || {
        let (text, lines) = (Text::new(bytes)?, overrides.lines);
        let (encoding, cut_off) = (&encoding, &cut_off);
        Ok(Box::new(FileBlocks { text, rest: Vec::new(), lines, old: None, encoding, cut_off }) as Box<dyn Blocks>)
    };
    let mut table = load_blocks(&open, overrides)?;
    if let Some(f) = &mut table.format {
        f.encoding = encoding.get();
    }
    if cut_off.get() {
        table.notes.push(CUT_OFF.into());
    }
    Ok(table)
}

pub fn load_blocks(open: &Open, overrides: &Overrides) -> Result<Table, String> {
    let mut rest = open()?;
    let first = rest.next()?.unwrap_or_default();
    if first.text[..first.text.len().min(4096)].contains(&0) {
        return Err("This is not a text file.".into());
    }
    let how = Overrides { decimal: overrides.decimal.or(first.decimal.map(char::from)), ..overrides.clone() };
    let (start, layout) = sniff(&first.text, &how, "")?;
    read(Rows { open, first: Some(first), rest: Some(rest), start }, layout, overrides)
}

/// Reads lines with commas between their cells, without a header.
pub fn load_named(lines: &[u8], names: Vec<String>, overrides: &Overrides) -> Table {
    struct One(Option<Vec<u8>>);
    impl Blocks for One {
        fn next(&mut self) -> Result<Option<Block>, String> {
            Ok(self.0.take().map(|text| Block { text, ..Default::default() }))
        }
    }
    let format = Format { delimiter: b',', decimal: b'.', header: true, encoding: "UTF-8", lines: true };
    let (names, units) = headings(names);
    let open = || Ok(Box::new(One(Some(lines.to_vec()))) as Box<dyn Blocks>);
    read(Rows { open: &open, first: None, rest: None, start: 0 }, Layout { format, names, units }, overrides)
        .expect("text in the memory")
}

fn read(mut rows: Rows, mut l: Layout, overrides: &Overrides) -> Result<Table, String> {
    let mut samples = Samples(vec![Vec::new(); l.names.len()]);
    let (mut kinds, mut columns): (Vec<Kind>, Vec<Building>) = (Vec::new(), Vec::new());
    rows.pass(&mut |text, added| {
        if !added.is_empty() {
            let (names, units) = further_headings(&l.names, added);
            l.names.extend(names);
            l.units.extend(units);
            samples.0.resize(l.names.len(), Vec::new());
        }
        samples.take(text, &l.format, if columns.is_empty() { 16 } else { 2 });
        let before = columns.iter().map(|c| c.rows).max().unwrap_or(0);
        for c in columns.len()..l.names.len() {
            kinds.push(samples.kind(c, &l));
            columns.push(Building::new(kinds[c], before));
        }
        parse_columns(text, &l.format, &kinds, &mut columns);
    })?;

    // Columns that turned out to be something else get another pass. If the samples were misleading, it is text.
    let mut changed: Vec<Kind> = (0..columns.len())
        .map(|c| match samples.kind(c, &l) {
            kind if kind != kinds[c] => kind,
            _ if columns[c].misread() => Kind::Text,
            _ => Kind::Skip,
        })
        .collect();
    while changed.iter().any(|k| *k != Kind::Skip) {
        let mut again: Vec<_> = changed.iter().map(|k| Building::new(*k, 0)).collect();
        rows.pass(&mut |text, _| parse_columns(text, &l.format, &changed, &mut again))?;
        for ((c, new), k) in columns.iter_mut().zip(again).zip(&mut changed) {
            if *k != Kind::Skip {
                *k = if new.misread() { Kind::Text } else { Kind::Skip };
                *c = new;
            }
        }
    }
    let total = columns.iter().map(|c| c.rows).max().unwrap_or(0);
    if columns.iter().any(|c| c.rows != total) {
        return Err("The file has changed while it was read.".into());
    }

    let decimals: Vec<u8> = samples.0.iter().map(|c| decimals_of(c, l.format.decimal)).collect();
    // Times may be this large, too, but nobody looks at their bits.
    let large = |c: usize| columns[c].large && decimals[c] == 0 && !names_time(&l.names[c]);
    let large: Vec<usize> = (0..columns.len()).filter(|c| large(*c)).collect();
    let mut exact: Vec<Option<Arc<Vec<u64>>>> = vec![None; columns.len()];
    for c in large {
        let mut all = Some(Vec::with_capacity(total));
        rows.pass(&mut |text, _| {
            all = all.take().and_then(|mut all| {
                append(&mut all, &parse_exact(text, &l.format, c)?);
                Some(all)
            });
        })?;
        exact[c] = all.filter(|a| a.len() == total).map(Arc::new);
    }

    let mut out = Vec::new();
    for (i, (((c, name), unit), exact)) in columns.into_iter().zip(l.names).zip(l.units).zip(exact).enumerate() {
        let (bad, hex) = (c.bad, is_hex(&samples.0[i]));
        out.push(Column { name, unit, data: c.finish(), decimals: decimals[i], bad, hex, exact });
    }
    overrides.scale(&mut out);
    Ok(Table { format: Some(l.format), source: "", columns: out, rows: total, notes: Vec::new() })
}

// ---------------------------------------------------------------- further lines

impl Table {
    /// Reads lines that follow the text that this table is from, for its first `columns` columns. Of labels, the result
    /// has only the new ones. None if a column turns out to be something else, so that all has to be read again.
    pub fn more(&self, lines: &[u8], columns: usize, overrides: &Overrides) -> Option<Table> {
        let format = self.format.as_ref()?;
        // A cell with line breaks may have begun earlier or go on later.
        if !format.lines && count(lines, b'"') % 2 == 1 {
            return None;
        }
        let kind = |c: &Column| match c.data {
            Data::Number(_) => Kind::Number,
            Data::Time { stamp, offset, .. } => Kind::Time(stamp, offset),
            Data::Text { .. } | Data::Empty => Kind::Text,
            Data::Prose => Kind::Skip,
        };
        let kinds: Vec<Kind> = self.columns[..columns].iter().map(kind).collect();
        let (mut out, mut rows) = (Vec::new(), None);
        for (i, buffer) in parse_chunk(lines, format, &kinds, 16).into_iter().enumerate() {
            let c = &self.columns[i];
            let scaled = overrides.factor(&c.name).is_some();
            let (mut exact, mut decimals, mut wrong) = (None, c.decimals, 0);
            let data = match (&c.data, buffer) {
                (Data::Number(_), Buffer::Number { v, bad, .. }) => {
                    let large = || c.decimals == 0 && !names_time(&c.name) && v.iter().any(|v| v.abs() > EXACT);
                    if c.exact.is_some() {
                        exact = Some(Arc::new(parse_exact(lines, format, i)?));
                    } else if !scaled && large() && parse_exact(lines, format, i).is_some() {
                        return None;
                    }
                    if !scaled && decimals < 9 {
                        decimals = decimals.max(crate::formats::decimals(&v, false));
                    }
                    (rows, wrong) = (Some(v.len()), bad);
                    Data::Number(Arc::new(v.into()))
                }
                (Data::Time { stamp, offset, .. }, Buffer::Time { v, bad, .. }) => {
                    (rows, wrong) = (Some(v.len()), bad);
                    Data::Time { ns: Arc::new(v), stamp: *stamp, offset: *offset }
                }
                (Data::Text { labels, .. }, Buffer::Text { v, words, .. }) => {
                    let (codes, new) = codes(labels, &words);
                    // “on” and “off” have their own order, but only by themselves. With too many they are no labels.
                    let ordered = labels.len() < 2 || is_switch(&labels[1], &labels[0]);
                    if !new.is_empty() && (ordered || labels.len() + new.len() > MAX_LABELS) {
                        return None;
                    }
                    rows = Some(v.len());
                    let code = |c: &u32| codes.get(*c as usize).copied().unwrap_or(f64::NAN);
                    Data::Text { codes: Arc::new(v.iter().map(code).collect()), labels: Arc::new(new) }
                }
                (Data::Empty, Buffer::Text { v, words, .. }) => {
                    if !words.iter().all(|w| is_null(w)) {
                        return None;
                    }
                    rows = Some(v.len());
                    Data::Empty
                }
                _ => Data::Prose,
            };
            if wrong > 0 && misread(&c.data, c.bad + wrong) {
                return None;
            }
            out.push(Column { name: c.name.clone(), unit: None, data, decimals, bad: wrong, hex: false, exact });
        }
        overrides.scale(&mut out);
        // Those of scaled columns are known already, and must not be moved again.
        for (new, c) in out.iter_mut().zip(&self.columns).filter(|(_, c)| overrides.factor(&c.name).is_some()) {
            new.decimals = c.decimals;
        }
        Some(Table { format: None, source: "", columns: out, rows: rows?, notes: Vec::new() })
    }

    /// Adds the rows that `more` has read.
    pub fn extend(&mut self, more: Table) {
        for (c, new) in self.columns.iter_mut().zip(more.columns) {
            match (&mut c.data, new.data) {
                (Data::Number(v), Data::Number(new)) => Arc::make_mut(v).extend(new.iter()),
                (Data::Time { ns, .. }, Data::Time { ns: new, .. }) => Arc::make_mut(ns).extend_from_slice(&new),
                (Data::Text { codes, labels }, Data::Text { codes: new, labels: words }) => {
                    Arc::make_mut(codes).extend(new.iter());
                    if !words.is_empty() {
                        Arc::make_mut(labels).extend(words.iter().cloned());
                    }
                }
                _ => {}
            }
            if let (Some(all), Some(new)) = (&mut c.exact, new.exact) {
                Arc::make_mut(all).extend_from_slice(&new);
            }
            c.decimals = c.decimals.max(new.decimals);
            c.bad += new.bad;
        }
        self.rows += more.rows;
    }
}

/// The codes of `words`, and those that are not among the labels yet.
fn codes(labels: &[String], words: &[&[u8]]) -> (Vec<f64>, Vec<String>) {
    // Mostly there are a few words, for which it does not pay to index all labels.
    let index: HashMap<&str, usize> = if words.len() > 8 {
        labels.iter().enumerate().map(|(i, l)| (l.as_str(), i)).collect()
    } else {
        HashMap::new()
    };
    let mut new = Vec::new();
    let mut code = |word: &&[u8]| {
        let word = text(word);
        let known =
            if words.len() > 8 { index.get(word.as_str()).copied() } else { labels.iter().position(|l| *l == word) };
        known.unwrap_or_else(|| {
            new.push(word);
            labels.len() + new.len() - 1
        }) as f64
    };
    let codes = words.iter().map(&mut code).collect();
    (codes, new)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::time::Order;

    #[test]
    fn counts_every_byte() {
        // All pairs of neighbours, at every distance from the start of a word.
        let bytes: Vec<u8> = (0..=255u8).flat_map(|a| (0..=255u8).flat_map(move |b| [a, b])).collect();
        for from in 0..9 {
            for byte in [0, 1, b'"', b'#', 0x7f, 0x80, 0xa2, 0xff] {
                let part = &bytes[from..bytes.len() - from / 2];
                assert_eq!(count(part, byte), part.iter().filter(|b| **b == byte).count(), "{byte} from {from}");
            }
        }
    }

    #[test]
    fn names_are_different() {
        let names = |before: &[&str], raw: &[&str]| {
            let own = |n: &[&str]| n.iter().map(|n| n.to_string()).collect::<Vec<_>>();
            further_headings(&own(before), own(raw)).0
        };
        assert_eq!(names(&[], &["a", "a [V]", "", "a", "b"]), ["a", "a (2)", "Column 3", "a (3)", "b"]);
        assert_eq!(names(&["a", "a (2)"], &["a", "b", "a"]), ["a (3)", "b", "a (4)"]);
        assert_eq!(names(&[], &["a (2)", "a", "a"]), ["a (2)", "a", "a (3)"]);
    }

    #[test]
    fn globs() {
        assert!(glob("*.csv", "Log.CSV") && glob("a*b?d", "aXXbcd") && glob("*", ""));
        assert!(!glob("a*b", "abc") && !glob("", "x") && glob("temp*", "Temp °C"));
    }

    fn load_str(s: &str) -> Table {
        load(s.as_bytes(), &Overrides::default()).unwrap()
    }

    fn format(t: &Table) -> &Format {
        t.format.as_ref().unwrap()
    }

    fn numbers(t: &Table, c: usize) -> Vec<f64> {
        match &t.columns[c].data {
            Data::Number(v) => v.to_vec(),
            Data::Text { codes, .. } => codes.to_vec(),
            _ => panic!("column {c} is not numeric"),
        }
    }

    #[test]
    fn columns_are_scaled_by_their_names() {
        let scale = [("*_FP10", 0.1), ("b_FP10", 2.0), ("half", 0.5)].map(|(k, f)| (k.to_owned(), f)).into();
        let how = Overrides { scale, ..Default::default() };
        let t = load(b"a_FP10,b_FP10,half,c\n3,3,3,3\n235,-1,4,1.5\n", &how).unwrap();
        assert_eq!(numbers(&t, 0), [0.3, 23.5]);
        assert_eq!(numbers(&t, 1), [6.0, -2.0]);
        assert_eq!(numbers(&t, 2), [1.5, 2.0]);
        assert_eq!(numbers(&t, 3), [3.0, 1.5]);
        assert_eq!([0, 1, 2, 3].map(|c| t.columns[c].decimals), [1, 0, 1, 1]);
    }

    #[test]
    fn numbers_match_std() {
        for s in [
            "0",
            "-1.5",
            "+3",
            "1e3",
            "2.5E-4",
            "123456789012345678",
            "0.1",
            "9007199254740993",
            "1.7976931348623157e308",
            "14.038330",
            ".5",
            "5.",
            "1e-320",
            "0.30000000000000004",
        ] {
            assert_eq!(number(s.as_bytes(), b'.'), s.parse().ok(), "{s}");
        }
        assert_eq!(number(b"0x1F", b'.'), Some(31.0));
        assert_eq!(number(b"3,25", b','), Some(3.25));
        for s in ["", "-", "1a", "1.2.3", "e5", "1e", "0x", "--1", "."] {
            assert_eq!(number(s.as_bytes(), b'.'), None, "{s}");
        }
    }

    #[test]
    fn thousands() {
        for (s, want) in [("1,234", 1234.0), ("-12,345,678.25", -12_345_678.25), ("1'234.5e1", 12_345.0)] {
            assert_eq!(number(s.as_bytes(), b'.'), Some(want), "{s}");
        }
        assert_eq!(number(b"+1.234,5", b','), Some(1234.5));
        for s in ["1,23", "0,123", "1234,567", "1,234,56", "1,2345", ",123", "1,", "1,,234", "1,234'567", "1.234,567"] {
            assert_eq!(number(s.as_bytes(), b'.'), None, "{s}");
        }
        assert_eq!(number(b"01.02.2025", b','), None, "a date");

        let t = load_str("t;P;n\n0;1.234,5;1.000.000\n1;12.345,5;2.000.000\n2;999,5;3.000.000\n");
        assert_eq!((format(&t).decimal, t.columns[1].decimals, t.columns[2].decimals), (b',', 1, 0));
        assert_eq!(numbers(&t, 1), [1234.5, 12_345.5, 999.5]);
        assert_eq!(numbers(&t, 2), [1e6, 2e6, 3e6]);
        let t = load_str("t,P\n0,\"1,234.5\"\n1,\"2,345.5\"\n2,999.5\n");
        assert_eq!(numbers(&t, 1), [1234.5, 2345.5, 999.5]);
        // Three decimals are no thousands.
        let t = load_str("t;P\n0;1.234\n1;2.345\n2;3.456\n");
        assert_eq!(numbers(&t, 1), [1.234, 2.345, 3.456]);
    }

    #[test]
    fn unclosed_quotes_keep_the_rows() {
        let labels = |t: &Table| match &t.columns[2].data {
            Data::Text { labels, .. } => labels.to_vec(),
            _ => panic!("no text"),
        };
        // To the end of the file, or up to the next quote.
        for note in ["ok", "\"fine\"", "\"\"", "5\" pipe", "\"a \"\"b\"\"\""] {
            let row = |i: i32| format!("{i},{},{}\n", i * 2, if i == 100 { "\"oops" } else { note });
            let t = load_str(&("t,v,note\n".to_owned() + &(0..1000).map(row).collect::<String>()));
            assert_eq!(t.rows, 1000, "{note}");
            assert!(numbers(&t, 1).iter().enumerate().all(|(i, v)| *v == i as f64 * 2.0), "{note}");
            assert!(labels(&t).contains(&"\"oops".to_owned()), "{note}");
        }
        // Closed ones may go over several lines, with blanks behind them.
        let t = load_str("t,v,note\n0,1,\"a\nb\" \r\n1,2,\"c\n\"\"d\"\"\"\n2,3,\"e\nf\"");
        assert_eq!((t.rows, labels(&t)), (3, ["a\nb", "c\n\"d\"", "e\nf"].map(str::to_owned).to_vec()));
    }

    #[test]
    fn lines_may_end_with_cr() {
        let text = "t,v,note\n0,1.5,ok\n1,2.5,\"two\nlines\"\n2,3.5,ok\n";
        for (end, quoted) in [("\r", "\n"), ("\r", "\r"), ("\r\n", "\n"), ("\r\n", "\r"), ("\n", "\r")] {
            let s = text.replace("two\nlines", "two\0lines").replace('\n', end).replace('\0', quoted);
            let t = load_str(&s);
            assert_eq!((t.rows, t.columns.len(), numbers(&t, 1)), (3, 3, vec![1.5, 2.5, 3.5]), "{s:?}");
        }
    }

    #[test]
    fn large_whole_numbers_keep_their_bits() {
        let exact = |t: &Table| t.columns[1].exact.as_ref().map(|v| v.to_vec());
        let t = load_str("t,flags\n0,0x8000000000000001\n1,\n2,0xFFFFFFFFFFFFFFFF\n3,-1\n4,9007199254740993\n");
        assert_eq!(exact(&t), Some(vec![1 << 63 | 1, 0, u64::MAX, u64::MAX, (1 << 53) + 1]));
        // Not needed for small numbers and times, and not possible for others.
        for s in ["t,a\n0,0xFF\n1,2\n", "t,timestamp\n0,1750000000000000001\n", "t,a\n0,1e300\n1,2\n"] {
            assert_eq!(exact(&load_str(s)), None, "{s}");
        }
        let mut s = String::from("t,flags\n");
        (0..100_000u64).for_each(|i| s += &format!("{i},{}\n", u64::MAX - i));
        assert!(exact(&load_str(&s)).unwrap().iter().enumerate().all(|(i, v)| *v == u64::MAX - i as u64));
    }

    #[test]
    fn plain_csv() {
        let t = load_str("time,a,b [V]\n2025-01-01 00:00:00,1,1.5\n2025-01-01 00:00:01,,2.25\n");
        assert_eq!((format(&t).delimiter, format(&t).header, t.rows), (b',', true, 2));
        assert!(matches!(t.columns[0].data, Data::Time { stamp: Stamp::DateTime(_), .. }));
        assert!(numbers(&t, 1)[1].is_nan());
        assert_eq!(numbers(&t, 2), [1.5, 2.25]);
        assert_eq!((t.columns[2].name.as_str(), t.columns[2].unit.as_deref()), ("b", Some("V")));
        assert_eq!(t.columns[2].decimals, 2);
    }

    #[test]
    fn german_excel() {
        let t = load_str("Datum;Zeit;Druck (bar)\r\n01.02.2025;10:00:00;1,5\r\n01.02.2025;10:00:05;2,5\r\n");
        assert_eq!((format(&t).delimiter, format(&t).decimal), (b';', b','));
        assert!(matches!(t.columns[0].data, Data::Time { stamp: Stamp::Date(Order::Dmy), .. }));
        assert!(matches!(t.columns[1].data, Data::Time { stamp: Stamp::Clock, .. }));
        assert_eq!(numbers(&t, 2), [1.5, 2.5]);
    }

    #[test]
    fn preamble_units_row_and_comments() {
        let t = load_str("Logger X100\nSerial: 42\n\nTime\tU\tI\ns\tV\tA\n0.0\t1\t2\n# pause\n0.1\t3\t4\n0.2\t5\t6\n");
        assert_eq!((format(&t).delimiter, t.rows), (b'\t', 3));
        assert_eq!(t.columns[1].name, "U");
        assert_eq!(t.columns[2].unit.as_deref(), Some("A"));
        assert_eq!(numbers(&t, 2), [2.0, 4.0, 6.0]);
    }

    #[test]
    fn headerless_and_aligned() {
        let t = load_str("0 1.5  7\n1 2.5  8\n2 3.5  9\n");
        assert_eq!((format(&t).delimiter, format(&t).header, t.rows), (b' ', false, 3));
        assert_eq!(numbers(&t, 2), [7.0, 8.0, 9.0]);
        assert_eq!(t.columns[0].name, "Column 1");
        let t = load_str("# t, x\n0, 1\n1, 2\n2, 3\n");
        assert_eq!((t.columns[0].name.as_str(), t.rows), ("t", 3));
    }

    #[test]
    fn text_states_quotes_and_duplicates() {
        let t = load_str("a,a,\"say \"\"hi\"\", ok\"\n1,on,\"x\ny\"\n2,off,z\n3,on,\"x\ny\"\n");
        assert_eq!(t.rows, 3);
        assert_eq!(t.columns[1].name, "a (2)");
        assert_eq!(t.columns[2].name, "say \"hi\", ok");
        assert_eq!(numbers(&t, 1), [1.0, 0.0, 1.0]);
        let Data::Text { labels, .. } = &t.columns[2].data else { panic!() };
        assert_eq!(**labels, ["x\ny", "z"]);
    }

    #[test]
    fn legacy_encodings() {
        let t = load(b"t,T (\xb0C)\n0,1\n1,2\n", &Overrides::default()).unwrap();
        assert_eq!((t.columns[1].unit.as_deref(), format(&t).encoding), (Some("°C"), "Latin-1"));
        let wide: Vec<u8> =
            [0xfeffu16].into_iter().chain("t;ü\n0;1\n1;2\n".encode_utf16()).flat_map(u16::to_le_bytes).collect();
        let t = load(&wide, &Overrides::default()).unwrap();
        assert_eq!((t.columns[1].name.as_str(), t.rows), ("ü", 2));
    }

    #[test]
    fn chunks_agree_with_one_pass() {
        let mut s = String::from("t,v,note\n");
        for i in 0..200_000 {
            let note = if i % 1000 == 0 { "\"multi\nline, \"\"q\"\"\"" } else { "" };
            s += &format!("{i},{}.5,{note}\n", i * 3);
        }
        let t = load_str(&s);
        assert_eq!(t.rows, 200_000);
        assert!(numbers(&t, 1).iter().enumerate().all(|(i, v)| *v == i as f64 * 3.0 + 0.5));
        assert!(numbers(&t, 0).iter().enumerate().all(|(i, v)| *v == i as f64));
    }

    #[test]
    fn misleading_samples_fall_back_to_text() {
        let mut s = String::from("t,v\n");
        for i in 0..50_000 {
            // Text hides between the sampled windows.
            let texty = i % 3000 > 400 && i % 3000 < 2000;
            s += &if texty { format!("{i},word\n") } else { format!("{i},7\n") };
        }
        let t = load_str(&s);
        assert!(matches!(t.columns[1].data, Data::Text { .. }));
    }

    #[test]
    fn binary_input_is_an_error() {
        assert!(load(b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR", &Default::default()).is_err());
    }

    #[test]
    fn empty_input_is_an_error() {
        assert!(load(b"", &Overrides::default()).is_err());
        assert!(load(b"\n\n", &Overrides::default()).is_err());
        assert_eq!(load_str("a,b\n").rows, 0);
    }
}
