//! JSON: a list of records, one record per line, or lists of values by their names, also deep inside of a document.

use super::grid::{self, Grid, Sheet, Side};
use crate::{
    csv::{Overrides, Place, Table},
    live::Named,
    marks::{find, first, marks, odd},
    par,
    source::{Bytes, CUT_OFF, Text as Letters, block},
};
use std::{
    borrow::Cow,
    collections::HashMap,
    hash::{DefaultHasher, Hash, Hasher},
    sync::Mutex,
};

/// Longer lists inside of a record are no columns.
const LONGEST: usize = 16;
/// A file with more names than this uses them for something else.
const MOST_COLUMNS: usize = 4000;
/// A value with more bytes than this that has to be in the memory is damaged, such as a list without its end.
const MOST_BYTES: usize = 1 << 25;

type Text<'a> = Cow<'a, [u8]>;

enum Value<'a> {
    Null,
    Flag(bool),
    Number(&'a [u8]),
    Text(Text<'a>),
    List(Vec<Value<'a>>),
    Object(Vec<(Text<'a>, Value<'a>)>),
}

impl Value<'_> {
    fn is_plain(&self) -> bool {
        !matches!(self, Self::List(_) | Self::Object(_))
    }

    /// Its text in a cell.
    fn cell(&self) -> &[u8] {
        match self {
            Self::Number(v) => v,
            Self::Text(t) => t,
            Self::Flag(true) => b"true",
            Self::Flag(false) => b"false",
            _ => b"",
        }
    }
}

// ---------------------------------------------------------------- parsing

struct Parser<'a> {
    data: &'a [u8],
    at: usize,
}

impl<'a> Parser<'a> {
    fn peek(&mut self) -> Option<u8> {
        // Some programs start each record with a separator.
        while matches!(self.data.get(self.at), Some(b' ' | b'\n' | b'\r' | b'\t' | 0x1e)) {
            self.at += 1;
        }
        self.data.get(self.at).copied()
    }

    fn eat(&mut self, c: u8) -> bool {
        let found = self.peek() == Some(c);
        self.at += found as usize;
        found
    }

    fn string(&mut self) -> Option<Text<'a>> {
        if !self.eat(b'"') {
            return None;
        }
        let start = self.at;
        loop {
            match self.data.get(self.at)? {
                b'"' => {
                    self.at += 1;
                    return Some(Cow::Borrowed(&self.data[start..self.at - 1]));
                }
                b'\\' => break,
                _ => self.at += 1,
            }
        }
        let mut out = self.data[start..self.at].to_vec();
        loop {
            let c = *self.data.get(self.at)?;
            self.at += 1;
            match c {
                b'"' => return Some(Cow::Owned(out)),
                b'\\' => {
                    let c = *self.data.get(self.at)?;
                    self.at += 1;
                    match c {
                        b'n' => out.push(b'\n'),
                        b't' => out.push(b'\t'),
                        b'r' | b'b' | b'f' => {}
                        b'u' => {
                            let mut c = self.unit()?;
                            if (0xd800..0xdc00).contains(&c) && self.data[self.at..].starts_with(b"\\u") {
                                self.at += 2;
                                c = 0x10000 + ((c - 0xd800) << 10 | self.unit()?.wrapping_sub(0xdc00) & 0x3ff);
                            }
                            let c = char::from_u32(c).unwrap_or('\u{fffd}');
                            out.extend_from_slice(c.encode_utf8(&mut [0; 4]).as_bytes());
                        }
                        c => out.push(c),
                    }
                }
                c => out.push(c),
            }
        }
    }

    fn unit(&mut self) -> Option<u32> {
        let hex = std::str::from_utf8(self.data.get(self.at..self.at + 4)?).ok()?;
        self.at += 4;
        u32::from_str_radix(hex, 16).ok()
    }

    fn value(&mut self, depth: usize) -> Option<Value<'a>> {
        if depth > 100 {
            return None;
        }
        Some(match self.peek()? {
            b'"' => Value::Text(self.string()?),
            b'[' => {
                self.at += 1;
                let mut out = Vec::new();
                if !self.eat(b']') {
                    loop {
                        out.push(self.value(depth + 1)?);
                        if self.eat(b']') {
                            break;
                        } else if !self.eat(b',') {
                            return None;
                        }
                    }
                }
                Value::List(out)
            }
            b'{' => {
                self.at += 1;
                let mut out = Vec::new();
                if !self.eat(b'}') {
                    loop {
                        let name = self.string()?;
                        if !self.eat(b':') {
                            return None;
                        }
                        out.push((name, self.value(depth + 1)?));
                        if self.eat(b'}') {
                            break;
                        } else if !self.eat(b',') {
                            return None;
                        }
                    }
                }
                Value::Object(out)
            }
            _ => {
                let rest = &self.data[self.at..];
                let n = rest
                    .iter()
                    .position(|c| !matches!(c, b'0'..=b'9' | b'a'..=b'z' | b'A'..=b'Z' | b'+' | b'-' | b'.'));
                let word = &rest[..n.unwrap_or(rest.len())];
                self.at += word.len();
                match word {
                    b"true" => Value::Flag(true),
                    b"false" => Value::Flag(false),
                    // Python writes numbers that JSON does not have.
                    b"null" | b"NaN" | b"nan" | b"Infinity" | b"-Infinity" => Value::Null,
                    [b'-' | b'0'..=b'9', ..] => Value::Number(word),
                    _ => return None,
                }
            }
        })
    }
}

/// A plain value that is easy to read.
struct Simple {
    /// Where its text is, without quotes. Nothing has none.
    start: usize,
    end: usize,
    next: usize,
    is_number: bool,
}

/// None if a value needs a closer look.
#[inline(always)]
fn simple(d: &[u8], at: usize) -> Option<Simple> {
    simple_until::<false>(d, at)
}

/// `END` is for short texts, of which the last bytes matter, too.
#[inline(always)]
fn simple_until<const END: bool>(d: &[u8], at: usize) -> Option<Simple> {
    let word = |n: usize| Some(Simple { start: at, end: at + n, next: at + n, is_number: false });
    match d.get(at)? {
        b'"' => {
            let ends = |c| c == b'"' || c == b'\\' || c < b' ';
            let end = if END { find(d, at + 1, ends) } else { first(d, at + 1, ends) }?;
            (d[end] == b'"').then_some(Simple { start: at + 1, end, next: end + 1, is_number: false })
        }
        b'-' | b'0'..=b'9' => {
            let ends = |c| !is_digit(c);
            let end = if END { find(d, at + 1, ends) } else { first(d, at + 1, ends) }?;
            // Letters would go on with it.
            let good = !d[end].is_ascii_alphabetic();
            good.then_some(Simple { start: at, end, next: end, is_number: true })
        }
        b't' if d[at..].starts_with(b"true") => word(4),
        b'f' if d[at..].starts_with(b"false") => word(5),
        b'n' if d[at..].starts_with(b"null") => Some(Simple { start: at, end: at, next: at + 4, is_number: false }),
        _ => None,
    }
    .filter(|v| !d.get(v.next).is_some_and(|c| c.is_ascii_alphanumeric()))
}

/// Whether a number may have this byte.
#[inline(always)]
fn is_digit(c: u8) -> bool {
    c.wrapping_sub(b'0') < 10 || c == b'.' || c == b'-' || c == b'+' || c | 0x20 == b'e'
}

fn is_blank(c: u8) -> bool {
    matches!(c, b' ' | b'\n' | b'\r' | b'\t')
}

/// Where the next thing starts.
#[inline(always)]
fn after_blanks(d: &[u8], mut at: usize) -> usize {
    while d.get(at).is_some_and(|c| is_blank(*c)) {
        at += 1;
    }
    at
}

/// Goes through numbers from the start of one on, as long as each has a comma behind it. Returns how many there are, and
/// where the last comma ends. If `out` is there, it gets where they start and end, plus `shift`.
fn numbers(d: &[u8], from: usize, shift: u32, mut out: Option<&mut Vec<Place>>) -> (usize, usize) {
    let old = out.as_ref().map_or(0, |o| o.len());
    let (mut count, mut at, mut filled) = (0, from, 2 * old);
    // Whether the block before ends with a digit, and whether a number there has no comma yet.
    let (mut inside, mut waits) = (0, 0);
    for (i, bytes) in d[from..].as_chunks::<64>().0.iter().enumerate() {
        let start = from + i * 64;
        let [digits] = marks(&bytes.map(|c| is_digit(c) as u8), [1]);
        let [heads] = marks(&bytes.map(|c| (c.wrapping_sub(b'0') < 10 || c == b'-') as u8), [1]);
        let [commas, a, b, c, e] = marks(bytes, *b", \n\r\t");
        let before = digits << 1 | inside;
        let starts = digits & !before;
        // Numbers and commas take turns, and each number starts in the right way.
        let turns = odd(starts | commas) ^ waits;
        let wrong = !(digits | commas | a | b | c | e) | starts & !(heads & turns) | commas & turns;
        let good = if wrong == 0 { !0 } else { (1 << wrong.trailing_zeros()) - 1 };
        if let Some(out) = &mut out {
            if out.len() * 2 < filled + 64 {
                out.resize(out.len() * 2 + 64, [0; 2]);
            }
            let mut edges = (digits ^ before) & good;
            let n = edges.count_ones() as usize;
            for place in &mut out.as_flattened_mut()[filled..filled + n] {
                *place = (start as u32 + edges.trailing_zeros()).wrapping_add(shift);
                edges &= edges - 1;
            }
            filled += n;
        }
        let commas = commas & good;
        if commas != 0 {
            (count, at) = (count + commas.count_ones() as usize, start + 64 - commas.leading_zeros() as usize);
        }
        if wrong != 0 {
            break;
        }
        (inside, waits) = (digits >> 63, ((turns as i64) >> 63) as u64);
    }
    if let Some(out) = out {
        out.truncate(old + count);
    }
    (count, at)
}

/// Finds the values of an object and their names. False if the line is none.
pub fn fields(line: &[u8], out: &mut Named) -> bool {
    fn walk(path: &mut Vec<u8>, v: &Value, out: &mut Named) {
        let end = path.len();
        match v {
            Value::Object(fields) => {
                for (name, v) in fields {
                    if end > 0 {
                        path.push(b'.');
                    }
                    path.extend_from_slice(name);
                    walk(path, v, out);
                    path.truncate(end);
                }
            }
            Value::List(items) if items.len() > LONGEST => {}
            Value::List(items) => {
                for (i, v) in items.iter().enumerate() {
                    path.extend_from_slice(format!("[{i}]").as_bytes());
                    walk(path, v, out);
                    path.truncate(end);
                }
            }
            v => out.add(path, v.cell()),
        }
    }
    if simple_fields(line, out).is_some() {
        return true;
    }
    out.clear();
    let mut p = Parser { data: line, at: 0 };
    let Some(v @ Value::Object(_)) = p.value(0).filter(|_| p.peek().is_none()) else { return false };
    walk(&mut Vec::new(), &v, out);
    true
}

/// The same for an object that is easy to read, as nearly all are. None for all others.
fn simple_fields(d: &[u8], out: &mut Named) -> Option<()> {
    let mut at = after_blanks(d, 0);
    if d.get(at) != Some(&b'{') {
        return None;
    }
    loop {
        at = after_blanks(d, at + 1);
        let name = simple_until::<true>(d, at).filter(|_| d[at] == b'"')?;
        at = after_blanks(d, name.next);
        if d.get(at) != Some(&b':') {
            return None;
        }
        let v = simple_until::<true>(d, after_blanks(d, at + 1))?;
        out.add(&d[name.start..name.end], &d[v.start..v.end]);
        at = after_blanks(d, v.next);
        match d.get(at)? {
            b',' => {}
            b'}' => return (after_blanks(d, at + 1) == d.len()).then_some(()),
            _ => return None,
        }
    }
}

// ---------------------------------------------------------------- records

/// Collects records as the rows of a table.
#[derive(Default)]
struct Rows {
    grid: Grid,
    names: Vec<String>,
    columns: HashMap<Vec<u8>, usize>,
    /// The column of the last value. Most records have the same order.
    last: usize,
    /// The name of a value inside of others.
    path: Vec<u8>,
    count: usize,
    /// Whether the columns have names.
    named: bool,
    long: bool,
    wide: bool,
    /// The columns of the values in this row.
    used: Vec<u32>,
    models: Models,
}

/// What records look like, which is mostly the same as before.
#[derive(Default)]
struct Models {
    all: Vec<Model>,
    /// The last one that fits.
    last: usize,
    fits: usize,
    fails: usize,
}

struct Model {
    /// What is before each value, and after the last one.
    gaps: Vec<Gap>,
    /// Twice the column of each value.
    kinds: Vec<u32>,
}

struct Gap {
    text: Box<[u8]>,
    /// The same if it is short.
    near: u128,
    mask: u128,
}

impl Gap {
    fn new(text: &[u8]) -> Self {
        let (mut near, mut mask) = ([0; 16], [0; 16]);
        for (i, c) in text.iter().take(16).enumerate() {
            (near[i], mask[i]) = (*c, 0xff);
        }
        Self { text: text.into(), near: u128::from_le_bytes(near), mask: u128::from_le_bytes(mask) }
    }

    /// Where the text after it begins, if it is there.
    #[inline(always)]
    fn pass(&self, d: &[u8], at: usize) -> Option<usize> {
        let near = u128::from_le_bytes(*d.get(at..at + 16)?.first_chunk()?);
        let n = self.text.len();
        let good = near & self.mask == self.near && (n <= 16 || d[at + 16..].starts_with(&self.text[16..]));
        good.then_some(at + n)
    }
}

impl Model {
    /// From a record whose values are in these columns.
    fn new(d: &[u8], columns: &[u32]) -> Option<Self> {
        /// Finds the plain values.
        fn walk(p: &mut Parser, depth: usize, out: &mut Vec<(usize, usize)>) -> Option<()> {
            let c = p.peek()?;
            if !matches!(c, b'[' | b'{') {
                let start = p.at;
                p.value(depth)?;
                out.push((start, p.at));
                return Some(());
            }
            p.at += 1;
            while !p.eat(c + 2) {
                if c == b'{' {
                    p.string()?;
                    p.eat(b':');
                }
                walk(p, depth + 1, out)?;
                p.eat(b',');
            }
            Some(())
        }
        let mut found = Vec::new();
        walk(&mut Parser { data: d, at: 0 }, 0, &mut found)?;
        if found.is_empty() || found.len() != columns.len() {
            return None;
        }
        let starts = found.iter().map(|f| f.0).chain([d.len()]);
        let gaps = [0].into_iter().chain(found.iter().map(|f| f.1)).zip(starts).map(|(a, b)| Gap::new(&d[a..b]));
        Some(Self { gaps: gaps.collect(), kinds: columns.iter().map(|c| c * 2).collect() })
    }

    /// Adds the cells of a record that looks like this, and returns where it ends.
    fn read(&self, d: &[u8], mut at: usize, grid: &mut Grid) -> Option<usize> {
        let (last, gaps) = self.gaps.split_last()?;
        for (gap, kind) in gaps.iter().zip(&self.kinds) {
            let v = simple(d, gap.pass(d, at)?)?;
            if v.start < v.end {
                grid.piece(kind + v.is_number as u32, d, v.start, v.end);
            }
            at = v.next;
        }
        last.pass(d, at)
    }
}

impl Models {
    /// Remembers what a record looks like that none of them fits.
    fn learn(&mut self, d: &[u8], columns: &[u32]) {
        /// Some files have several kinds of records.
        const MOST: usize = 8;
        self.fails += 1;
        // It takes longer than to read the record, so it has to be worth it.
        if self.fails > 2 * MOST + self.fits / 4 {
            return;
        }
        if let Some(model) = Model::new(d, columns) {
            if self.all.len() == MOST {
                self.all.remove(0);
            }
            self.all.push(model);
            self.last = self.all.len() - 1;
        }
    }
}

fn too_wide() -> String {
    format!("Only the first {MOST_COLUMNS} names are shown")
}

impl Rows {
    /// Adds the cells of a record if it looks like one before, and returns where it ends.
    fn quick(&mut self, d: &[u8], at: usize) -> Option<usize> {
        let (models, mark) = (&mut self.models, self.grid.mark());
        for i in 0..models.all.len() {
            let i = (models.last + i) % models.all.len();
            if let Some(end) = models.all[i].read(d, at, &mut self.grid) {
                (models.last, models.fits) = (i, models.fits + 1);
                return Some(end);
            }
            self.grid.forget(mark);
        }
        None
    }

    fn column(&mut self) -> Option<usize> {
        let next = if self.last + 1 < self.names.len() { self.last + 1 } else { 0 };
        if self.names.get(next).is_some_and(|n| n.as_bytes() == self.path) {
            self.last = next;
            return Some(next);
        }
        let new = self.names.len();
        self.last = match self.columns.get(&self.path) {
            Some(i) => *i,
            None if new >= MOST_COLUMNS => {
                self.wide = true;
                return None;
            }
            None => {
                self.columns.insert(self.path.clone(), new);
                self.names.push(String::from_utf8_lossy(&self.path).into_owned());
                new
            }
        };
        Some(self.last)
    }

    fn value(&mut self, v: &Value) {
        let end = self.path.len();
        match v {
            Value::Object(fields) => {
                for (name, v) in fields {
                    if end > 0 {
                        self.path.push(b'.');
                    }
                    self.path.extend_from_slice(name);
                    self.value(v);
                    self.path.truncate(end);
                }
            }
            Value::List(items) if items.len() > LONGEST => self.long = true,
            Value::List(items) => {
                for (i, v) in items.iter().enumerate() {
                    self.path.extend_from_slice(format!("[{i}]").as_bytes());
                    self.value(v);
                    self.path.truncate(end);
                }
            }
            v => {
                if let Some(c) = self.column() {
                    self.put(c, v);
                }
            }
        }
    }

    fn put(&mut self, column: usize, v: &Value) {
        if v.is_plain() {
            self.used.push(column as u32);
        }
        match v {
            Value::Number(n) => self.grid.number(column, n),
            v => self.grid.cell(column, v.cell()),
        }
    }

    fn record(&mut self, v: &Value) {
        match v {
            Value::Object(_) => self.value(v),
            Value::List(items) => self.list(items, 0),
            v => self.put(0, v),
        }
        self.end();
    }

    /// The cells of a row from a column on.
    fn list(&mut self, items: &[Value], first: usize) {
        self.wide |= items.len() > MOST_COLUMNS;
        items.iter().take(MOST_COLUMNS).enumerate().for_each(|(i, v)| self.put(first + i, v));
    }

    fn end(&mut self) {
        self.grid.end_row();
        self.count += 1;
    }

    /// The rows up to here. More of them may follow.
    fn take(&mut self) -> Grid {
        let mut grid = std::mem::take(&mut self.grid);
        if self.named {
            grid.names = Some(self.names.clone());
        }
        grid
    }

    /// What to say about all rows.
    fn notes(&self) -> Vec<String> {
        let mut notes = Vec::new();
        if self.wide {
            notes.push(too_wide());
        }
        if self.long {
            notes.push(format!("Lists with more than {LONGEST} values inside of records are left out"));
        }
        notes
    }
}

// ---------------------------------------------------------------- text in pieces

/// A text of which only the part in use is in the memory.
struct Feed<'a> {
    text: Letters<'a>,
    data: Vec<u8>,
    at: usize,
    /// Where `data` starts in the text.
    base: u64,
    /// How much to read at once.
    step: usize,
    ended: bool,
    /// Where the last value was in the text.
    last: (u64, u64),
}

impl<'a> Feed<'a> {
    fn new(bytes: &Bytes<'a>, at: u64) -> Result<Self, String> {
        /// Not more than what fits into the fast memory of a processor.
        const STEP: usize = 1 << 18;
        let step = block().min(bytes.step()).min(STEP);
        Ok(Self { text: Letters::at(bytes, at)?, data: Vec::new(), at: 0, base: at, step, ended: false, last: (0, 0) })
    }

    /// Reads on. What was used before is gone then.
    fn more(&mut self) -> Result<(), String> {
        self.data.drain(..self.at);
        (self.base, self.at) = (self.base + self.at as u64, 0);
        // Of long records, twice as much each time.
        let n = self.data.len().max(self.step);
        self.ended |= self.text.fill(&mut self.data, n)? == 0;
        Ok(())
    }

    fn position(&self) -> u64 {
        self.base + self.at as u64
    }

    #[inline]
    fn peek(&mut self) -> Result<Option<u8>, String> {
        match self.data.get(self.at) {
            Some(c) if *c > b' ' => Ok(Some(*c)),
            _ => self.look(),
        }
    }

    fn look(&mut self) -> Result<Option<u8>, String> {
        loop {
            let mut p = Parser { data: &self.data, at: self.at };
            let found = p.peek();
            self.at = p.at;
            if found.is_some() || self.ended {
                return Ok(found);
            }
            self.more()?;
        }
    }

    fn eat(&mut self, c: u8) -> Result<bool, String> {
        let found = self.peek()? == Some(c);
        self.at += found as usize;
        Ok(found)
    }

    /// Passes the next value to `f`. None if it is damaged; its place stays the same then.
    fn value<R>(&mut self, depth: usize, f: impl FnOnce(&Value) -> R) -> Result<Option<R>, String> {
        self.value_before(depth, |_| true, f)
    }

    /// The same for a value after which only some bytes may come.
    fn value_before<R>(
        &mut self,
        depth: usize,
        good: impl Fn(u8) -> bool,
        f: impl FnOnce(&Value) -> R,
    ) -> Result<Option<R>, String> {
        loop {
            let mut p = Parser { data: &self.data[self.at..], at: 0 };
            let found = p.value(depth);
            let left = p.data.len() - p.at;
            match &found {
                // A number may go on.
                Some(_) if p.data.get(p.at).is_some_and(|c| !good(*c)) => return Ok(None),
                Some(v) if left > 0 || self.ended => {
                    let (out, used) = (f(v), p.at);
                    self.last = (self.position(), self.position() + used as u64);
                    self.at += used;
                    return Ok(Some(out));
                }
                // `\u1234` is the longest that counts as one.
                None if left > 6 || self.ended || p.data.len() > MOST_BYTES => return Ok(None),
                _ => {}
            }
            self.more()?;
        }
    }

    /// Passes over a value without a closer look. False if the text ends before.
    fn skip(&mut self) -> Result<bool, String> {
        if !matches!(self.peek()?, Some(b'[' | b'{')) {
            return Ok(self.value(0, |_| ())?.is_some());
        }
        let (mut depth, mut quoted) = (0i64, false);
        loop {
            // Many bytes at once, as long as nothing in them has a backslash and the value does not end there.
            while let Some(bytes) = self.data.get(self.at..self.at + 64).and_then(|b| b.first_chunk()) {
                let [quotes, backs] = marks(bytes, *b"\"\\");
                let [opens, closes] = marks(&bytes.map(|c| c | 0x20), *b"{}");
                if backs != 0 {
                    break;
                }
                let inside = odd(quotes) ^ if quoted { !0 } else { 0 };
                let (opens, mut closes) = (opens & !inside, closes & !inside);
                if depth <= closes.count_ones() as i64 {
                    // It may end after one of these.
                    let mut before = 0;
                    while closes != 0 {
                        let place = closes.trailing_zeros();
                        before += 1;
                        if depth + (opens & ((1 << place) - 1)).count_ones() as i64 == before {
                            self.at += place as usize + 1;
                            return Ok(true);
                        }
                        closes &= closes - 1;
                    }
                    depth += opens.count_ones() as i64 - before;
                } else {
                    depth += opens.count_ones() as i64 - closes.count_ones() as i64;
                }
                quoted = inside >> 63 == 1;
                self.at += 64;
            }
            let start = self.at;
            let end = self.data.len().min(start + 64);
            while let Some(c) = self.data[..end].get(self.at) {
                self.at += 1;
                match (quoted, c) {
                    (_, b'"') => quoted = !quoted,
                    (true, b'\\') if self.at < self.data.len() => self.at += 1,
                    (true, b'\\') => {
                        self.at -= 1;
                        break;
                    }
                    (false, b'[' | b'{') => depth += 1,
                    (false, b']' | b'}') => {
                        depth -= 1;
                        if depth == 0 {
                            return Ok(true);
                        }
                    }
                    _ => {}
                }
            }
            if self.data.len() - self.at >= 64 {
                continue;
            } else if self.ended && (self.at == start || self.at == self.data.len()) {
                return Ok(false);
            } else if !self.ended {
                self.more()?;
            }
        }
    }

    /// Goes through plain values with commas behind them, as far as that is easy, but not through more than `most`.
    /// Returns how many there were. `side` gets them.
    fn run(&mut self, most: usize, mut side: Option<&mut Side>) -> usize {
        let (d, from) = (&self.data, self.at);
        let (mut at, mut count) = (from, 0);
        let shift = side.as_ref().map_or(0, |s| (s.text.len() as u32).wrapping_sub(from as u32));
        while count < most {
            at = after_blanks(d, at);
            if matches!(d.get(at), Some(b'-' | b'0'..=b'9')) {
                let (mut n, mut end) = numbers(d, at, shift, side.as_mut().map(|s| &mut s.places));
                if let Some(side) = &mut side {
                    if n > most - count {
                        // The first one that is too much comes again.
                        let row = side.places.len() - n + most - count;
                        (n, end) = (most - count, side.places[row][0].wrapping_sub(shift) as usize);
                        side.places.truncate(row);
                    }
                    side.filled += n;
                }
                (at, count) = (end, count + n);
                if n > 0 {
                    continue;
                }
            }
            let Some(v) = simple(d, at) else { break };
            let next = after_blanks(d, v.next);
            if d.get(next) != Some(&b',') {
                break;
            }
            if let Some(side) = &mut side {
                side.put([v.start, v.end].map(|at| (at as u32).wrapping_add(shift)), v.is_number);
            }
            (at, count) = (next + 1, count + 1);
        }
        if count > 0 {
            if let Some(side) = side {
                side.text.extend_from_slice(&d[from..at]);
            }
            self.at = at;
        }
        count
    }

    /// The next name in an object and its value, if both are easy to read and a comma follows.
    fn field(&mut self) -> Option<(&[u8], &[u8], bool)> {
        let at = after_blanks(&self.data, self.at);
        let d = &self.data[..];
        let name = simple(d, at).filter(|_| d[at] == b'"')?;
        let at = after_blanks(d, name.next);
        let v = simple(d, after_blanks(d, at + 1)).filter(|_| d[at] == b':')?;
        let next = after_blanks(d, v.next);
        if d.get(next) != Some(&b',') {
            return None;
        }
        self.at = next + 1;
        Some((&d[name.start..name.end], &d[v.start..v.end], v.is_number))
    }

    /// Passes the next value on its own line to `f`. The inner result is none if it is damaged, and the outer one at the
    /// end.
    fn line<R>(&mut self, f: impl FnOnce(&Value) -> R) -> Result<Option<Option<R>>, String> {
        if self.peek()?.is_none() {
            return Ok(None);
        }
        // Whatever comes next has to be on its own line, unless a list ends here.
        let good = |c: u8| matches!(c, b'\n' | b'\r' | b' ' | b',' | b'{' | b']' | 0x1e);
        let start = self.position();
        let found = self.value_before(0, good, |v| (!v.is_plain()).then(|| f(v)))?.flatten();
        if let Some(out) = found {
            self.eat(b',')?;
            return Ok(Some(Some(out)));
        }
        // The rest of the line, from where the value began if that is still there.
        self.at = start.checked_sub(self.base).map_or(self.at, |at| at as usize);
        loop {
            if let Some(n) = self.data[self.at..].iter().position(|c| *c == b'\n') {
                self.at += n;
                break;
            }
            self.at = self.data.len();
            if self.ended {
                break;
            }
            self.more()?;
        }
        Ok(Some(None))
    }

    /// Goes to the next item after one, and tells whether there is one. None if the text is damaged.
    fn next_item(&mut self, end: u8) -> Result<Option<bool>, String> {
        Ok(if self.eat(end)? {
            Some(false)
        } else if self.eat(b',')? {
            Some(true)
        } else {
            None
        })
    }
}

// ---------------------------------------------------------------- documents

/// What labels are.
#[derive(Clone, Copy)]
struct Labels {
    /// They only count the rows.
    count: bool,
    /// All have 13 digits. Pandas writes times as milliseconds.
    millis: bool,
}

impl Labels {
    const NONE: Self = Self { count: true, millis: true };

    fn see(&mut self, i: usize, label: &[u8]) {
        let value =
            || label.iter().try_fold(0u64, |n, c| Some(n * 10 + c.checked_sub(b'0').filter(|c| *c < 10)? as u64));
        let is_plain = matches!(label, [b'0'] | [b'1'..=b'9', ..]) && label.len() < 19;
        self.count = self.count && is_plain && value() == Some(i as u64);
        self.millis = self.millis && label.len() == 13 && label.iter().all(u8::is_ascii_digit);
    }

    /// The name for their column, if they need one.
    fn name(self) -> Option<&'static str> {
        if self.count { None } else { Some(if self.millis { "time" } else { "index" }) }
    }
}

/// What two objects have in common if they are rows or columns of one table.
#[derive(Clone, Copy, PartialEq)]
struct Like {
    count: usize,
    names: u64,
    /// Nothing is inside of the values.
    plain: bool,
}

impl Like {
    fn of(v: &Value) -> Option<Self> {
        let Value::Object(fields) = v else { return None };
        let mut names = DefaultHasher::new();
        fields.iter().for_each(|(name, _)| (**name).hash(&mut names));
        Some(Self { count: fields.len(), names: names.finish(), plain: fields.iter().all(|f| f.1.is_plain()) })
    }
}

/// A table and its number of rows.
type Found = Option<(usize, Shape)>;

/// The larger one of two tables, where the second one has to be larger by a factor.
fn larger(a: Found, b: Found, factor: usize) -> Found {
    match (a, b) {
        (Some(a), Some(b)) => Some(if b.0 > a.0 * factor { b } else { a }),
        (a, b) => a.or(b),
    }
}

fn lossy(text: &[u8]) -> String {
    String::from_utf8_lossy(text).into_owned()
}

/// What a value is, and the largest table in it. The outer one is better than one inside of its records, unless that is
/// far longer.
struct Outline {
    what: What,
    table: Found,
}

enum What {
    Plain,
    List(Items),
    Object(Fields),
}

struct Items {
    count: usize,
    plain: bool,
    labels: Labels,
    /// Whether the first one is a list.
    of_lists: bool,
    /// The items as the names of columns, if all of them can be some.
    names: Option<Vec<String>>,
}

struct Fields {
    /// The first ones, and where their values are.
    names: Vec<(String, u64)>,
    like: Like,
    labels: Labels,
    /// What this is called, going by one of the fields.
    name: String,
}

/// Fields that tell what an object is called.
fn is_name(field: &[u8]) -> bool {
    matches!(field, b"name" | b"text" | b"id")
}

/// The name in the description of a column.
fn name_in(v: &Value) -> Option<String> {
    let Value::Object(fields) = v else { return None };
    Some(fields.iter().find(|f| is_name(&f.0)).map_or(String::new(), |f| lossy(f.1.cell())))
}

impl Outline {
    /// None if the text is damaged.
    fn read(f: &mut Feed, depth: usize) -> Result<Option<Self>, String> {
        let first = f.peek()?;
        let at = f.position();
        let found = match first {
            _ if depth > 100 => None,
            Some(b'[') => Self::list(f, depth, at)?.map(|(items, table)| (What::List(items), table)),
            Some(b'{') => Self::object(f, depth, at)?.map(|(fields, table)| (What::Object(fields), table)),
            _ => f.value(depth, |_| (What::Plain, None))?,
        };
        Ok(found.map(|(what, table)| Self { what, table }))
    }

    fn list(f: &mut Feed, depth: usize, at: u64) -> Result<Option<(Items, Found)>, String> {
        /// So many items are searched for tables.
        const SEARCHED: usize = 100;
        let mut all = Items { count: 0, plain: true, labels: Labels::NONE, of_lists: false, names: Some(Vec::new()) };
        let (mut is_named, mut inner) = (false, None);
        f.at += 1;
        let mut more = !f.eat(b']')?;
        while more {
            if all.names.is_none() || all.count >= MOST_COLUMNS {
                // Only their number is of interest, or whether they are labels.
                let count = if !all.labels.count && !all.labels.millis {
                    f.run(usize::MAX, None)
                } else {
                    let mut some = Side::default();
                    let count = f.run(1000, Some(&mut some));
                    for (i, [start, end]) in some.places.iter().enumerate() {
                        all.labels.see(all.count + i, &some.text[*start as usize..*end as usize]);
                    }
                    count
                };
                all.count += count;
                if count > 0 {
                    continue;
                }
            }
            let kind = f.peek()?;
            let may_name = all.count < MOST_COLUMNS && all.names.is_some();
            let mut name = None;
            let good = if !matches!(kind, Some(b'[' | b'{')) {
                let look = |v: &Value| {
                    all.labels.see(all.count, v.cell());
                    name = (may_name && matches!(v, Value::Text(_))).then(|| lossy(v.cell()));
                };
                f.value(depth + 1, look)?.is_some()
            } else {
                all.plain = false;
                all.of_lists |= all.count == 0 && kind == Some(b'[');
                is_named |= kind == Some(b'{');
                if all.count < SEARCHED {
                    let item = Self::read(f, depth + 1)?;
                    let good = item.is_some();
                    if let Some(v) = item {
                        inner = larger(inner, v.table, 1);
                        name = if let What::Object(o) = v.what { Some(o.name) } else { None };
                    }
                    good
                } else {
                    if may_name && kind == Some(b'{') {
                        name = f.value(depth + 1, name_in)?.flatten();
                    }
                    // Rows before one that is damaged are still useful.
                    name.is_some() || f.skip()?
                }
            };
            if !good {
                return Ok(None);
            }
            if may_name {
                match (&mut all.names, name) {
                    (Some(names), Some(name)) => names.push(name),
                    _ => all.names = None,
                }
            }
            all.count += 1;
            let Some(next) = f.next_item(b']')? else { return Ok(None) };
            more = next;
        }
        let own = (all.count > 1 && !all.plain).then(|| (all.count, Shape::list(at, is_named)));
        Ok(Some((all, larger(own, inner, 10))))
    }

    fn object(f: &mut Feed, depth: usize, at: u64) -> Result<Option<(Fields, Found)>, String> {
        /// More small objects than this are the rows of a table.
        const ROWS: usize = 100;
        let mut all = Fields {
            names: Vec::new(),
            like: Like { count: 0, names: 0, plain: true },
            labels: Labels::NONE,
            name: String::new(),
        };
        let (mut hash, mut key, mut named) = (DefaultHasher::new(), Vec::new(), false);
        // The first value if it is an object, and whether all others are like that.
        let (mut first, mut alike) = (None::<(u64, Fields)>, true);
        // Which fields are lists of plain values, and how long these are.
        let (mut lists, mut longest) = (Vec::<(usize, usize)>::new(), 0);
        // The names and labels for rows in another field.
        let (mut heads, mut index) = (None::<Option<Vec<String>>>, None::<Option<(u64, usize, Labels)>>);
        // The largest table in the fields, and whether it is one of them itself, with lists as its rows.
        let (mut inner, mut direct): (Found, bool) = (None, false);
        f.at += 1;
        let mut more = !f.eat(b'}')?;
        while more {
            let n = all.like.count;
            if n > 0
                && let place = f.position()
                && let Some((name, value, _)) = f.field()
            {
                if !named && is_name(name) {
                    (named, all.name) = (true, lossy(value));
                }
                all.labels.see(n, name);
                name.hash(&mut hash);
                if n < MOST_COLUMNS {
                    all.names.push((lossy(name), place));
                }
                all.like.count += 1;
                alike = false;
                continue;
            }
            let look = |v: &Value| {
                key.clear();
                key.extend_from_slice(v.cell());
                matches!(v, Value::Text(_))
            };
            if f.value(depth + 1, look)? != Some(true) || !f.eat(b':')? {
                return Ok(None);
            }
            all.labels.see(n, &key);
            key[..].hash(&mut hash);
            let kind = f.peek()?;
            let at = f.position();
            if n < MOST_COLUMNS {
                all.names.push((lossy(&key), at));
            }
            let gives_name = !named && is_name(&key);
            named |= gives_name;
            let mut like = None;
            if !matches!(kind, Some(b'[' | b'{')) {
                let text = |v: &Value| if gives_name { lossy(v.cell()) } else { String::new() };
                let Some(text) = f.value(depth + 1, text)? else { return Ok(None) };
                if gives_name {
                    all.name = text;
                }
            } else {
                all.like.plain = false;
                let model = first.as_ref().map(|f| f.1.like).filter(|l| l.plain);
                if n >= ROWS && alike && model.is_some_and(|m| m.count <= ROWS) {
                    // Nothing else needs to be known about a row.
                    like = f.value(depth + 1, Like::of)?.flatten().filter(|l| Some(*l) == model);
                    if like.is_none() {
                        f.at -= (f.position() - at) as usize;
                    }
                }
                if like.is_none() {
                    let Some(v) = Self::read(f, depth + 1)? else { return Ok(None) };
                    let mut of_lists = false;
                    if heads.is_none() && HEADS.contains(&&key[..]) {
                        heads = Some(if let What::List(l) = &v.what { l.names.clone() } else { None });
                    }
                    if index.is_none() && key == b"index" {
                        index = Some(match &v.what {
                            What::List(l) if l.plain => Some((at, l.count, l.labels)),
                            _ => None,
                        });
                    }
                    match v.what {
                        What::Plain => {}
                        What::List(l) => {
                            of_lists = l.of_lists;
                            if l.plain && l.count > 1 {
                                longest = longest.max(l.count);
                                lists.push((n, l.count));
                            }
                        }
                        What::Object(o) => {
                            like = Some(o.like);
                            if n == 0 {
                                first = Some((at, o));
                            }
                        }
                    }
                    if let Some(t) = v.table
                        && inner.as_ref().is_none_or(|i| t.0 > i.0)
                    {
                        direct = of_lists && matches!(&t.1, Shape::List(l) if l.at == at);
                        inner = Some(t);
                    }
                }
            }
            alike &= like.is_some_and(|l| l.plain) && like == first.as_ref().map(|f| f.1.like);
            all.like.count += 1;
            let Some(next) = f.next_item(b'}')? else { return Ok(None) };
            more = next;
        }
        all.like.names = hash.finish();

        let (count, end) = (all.like.count, f.position());
        let column =
            |i: usize| all.names.get(i).map(|(name, at)| Column { name: name.clone(), at: *at, is_label: false });
        let of_objects = first.filter(|(_, f)| alike && f.like.count > 0 && count + f.like.count > 3);
        let is_lists = of_objects.is_none() && longest > 1;
        let own = if let Some((first_at, first)) = of_objects {
            let shape = if count > first.like.count {
                let names = first.names.into_iter().map(|n| n.0).collect();
                Shape::Rows { at, names, labels: all.labels.name() }
            } else {
                let label = first.labels.name().map(|n| Column { name: n.to_owned(), at: first_at, is_label: true });
                let columns = label.into_iter().chain((0..count).map_while(column)).collect();
                Shape::Columns(Columns { columns, end, is_cut: count > MOST_COLUMNS })
            };
            Some((count.max(first.like.count), shape))
        } else if is_lists {
            let same = || lists.iter().filter(|l| l.1 == longest);
            let columns = same().map_while(|l| column(l.0)).collect();
            let is_cut = same().any(|l| l.0 >= MOST_COLUMNS);
            Some((longest, Shape::Columns(Columns { columns, end, is_cut })))
        } else {
            None
        };
        if let Some((n, Shape::List(list))) = &mut inner
            && direct
        {
            list.names = heads.flatten();
            list.is_named = list.names.is_some();
            let same = index.flatten().filter(|i| i.1 == *n);
            list.index = same.and_then(|(at, _, labels)| Some((at, labels.name()?)));
        }
        let table = match (&own, &inner) {
            // The list of the names is no table if there are rows, too.
            (Some((n, _)), Some((m, Shape::List(_)))) if is_lists && m * 10 >= *n => inner,
            _ => larger(own, inner, 1),
        };
        Ok(Some((all, table)))
    }
}

/// Fields that may have the names of the columns for the rows next to them.
const HEADS: [&[u8]; 6] = [b"columns", b"fields", b"header", b"headers", b"names", b"keys"];

/// Where the table is in a text, and how it is written.
pub enum Shape {
    /// One value after the other. The flag tells whether they are objects.
    Lines(bool),
    List(List),
    /// The rows are the values of an object, whose names may be another column.
    Rows {
        at: u64,
        names: Vec<String>,
        labels: Option<&'static str>,
    },
    Columns(Columns),
}

impl Shape {
    fn list(at: u64, is_named: bool) -> Self {
        Self::List(List { at, names: None, index: None, is_named })
    }
}

pub struct List {
    /// The start of the file if this is all that there is.
    at: u64,
    /// The names of the columns if the rows are lists.
    names: Option<Vec<String>>,
    /// Another list with the label of each row, and a name for these.
    index: Option<(u64, &'static str)>,
    is_named: bool,
}

/// The columns are lists or objects, and the first one may be the names inside of the objects.
pub struct Columns {
    columns: Vec<Column>,
    /// Where the object that they are in ends.
    end: u64,
    /// There are more of them.
    is_cut: bool,
}

struct Column {
    name: String,
    at: u64,
    is_label: bool,
}

/// How many values are looked at to tell whether a text is JSON.
const TRIED: usize = 1000;

/// Finds the table in a text. None if this is something else after all.
pub fn open(bytes: &Bytes) -> Result<Option<Shape>, String> {
    let mut f = Feed::new(bytes, 0)?;
    if f.peek()? == Some(b'{') {
        return match Outline::read(&mut f, 0)? {
            Some(v) if f.peek()?.is_none() => Ok(Some(v.table.map_or(Shape::Lines(true), |t| t.1))),
            _ => lines(bytes),
        };
    }
    if !f.eat(b'[')? {
        return Ok(None);
    }
    if f.eat(b']')? {
        return if f.peek()?.is_some() { lines(bytes) } else { Ok(Some(Shape::list(0, false))) };
    }
    let mut is_named = f.peek()? == Some(b'{');
    let Some(first) = Outline::read(&mut f, 1)? else { return Ok(None) };
    match f.next_item(b']')? {
        None => return Ok(None),
        Some(false) if f.peek()?.is_some() => return lines(bytes),
        Some(false) => return Ok(Some(first.table.map_or(Shape::list(0, is_named), |t| t.1))),
        Some(true) => {}
    }
    // Each line may be a list, which is not that long.
    let mut count = 1;
    while f.position() < block() as u64 {
        is_named |= f.peek()? == Some(b'{');
        let good = if count < TRIED { f.value(1, |_| ())?.is_some() } else { f.skip()? };
        count += good as usize;
        match if good { f.next_item(b']')? } else { None } {
            Some(true) => {}
            // Records go on after a list that ends too early.
            Some(false) if !is_named && f.peek()?.is_some() => return lines(bytes),
            Some(false) => break,
            // What was read of a long list is still useful.
            None => return Ok((count > 1 && is_named).then(|| Shape::list(0, true))),
        }
    }
    Ok(Some(Shape::list(0, is_named)))
}

fn lines(bytes: &Bytes) -> Result<Option<Shape>, String> {
    let mut feed = Feed::new(bytes, 0)?;
    let (mut count, mut bad, mut is_named) = (0, 0, false);
    while count + bad < TRIED
        && let Some(good) = feed.line(|v| matches!(v, Value::Object(_)))?
    {
        match good {
            Some(object) => (count, is_named) = (count + 1, is_named | object),
            None => bad += 1,
        }
    }
    Ok((bad <= count).then_some(Shape::Lines(is_named)))
}

// ---------------------------------------------------------------- tables

enum Way<'a> {
    Lines,
    List {
        /// The labels of the rows.
        index: Option<Feed<'a>>,
        has_names: bool,
        /// Nothing should come after it.
        is_all: bool,
    },
    /// The names may be labels.
    Rows {
        has_labels: bool,
    },
}

struct Records<'a> {
    feed: Feed<'a>,
    way: Way<'a>,
    rows: Rows,
    /// Damaged lines.
    bad: usize,
    /// How many rows there were at the end of a list, and whether it was damaged there. What comes then is read line by
    /// line.
    resumed: Option<(usize, bool)>,
    ended: bool,
}

impl<'a> Records<'a> {
    fn new(bytes: &Bytes<'a>, shape: &Shape) -> Result<Self, String> {
        let mut rows = Rows::default();
        let start = |at: u64| {
            let mut f = Feed::new(bytes, at)?;
            f.peek()?;
            f.at += 1;
            Ok::<_, String>(f)
        };
        let (feed, way) = match shape {
            Shape::Lines(is_named) => {
                rows.named = *is_named;
                (Feed::new(bytes, 0)?, Way::Lines)
            }
            Shape::List(l) => {
                rows.named = l.is_named;
                if let Some(names) = &l.names {
                    let first = l.index.map(|i| i.1.to_owned());
                    rows.names = first.into_iter().chain(names.iter().cloned()).collect();
                }
                let index = l.index.map(|i| start(i.0)).transpose()?;
                (start(l.at)?, Way::List { index, has_names: l.names.is_some(), is_all: l.at == 0 })
            }
            Shape::Rows { at, names, labels } => {
                rows.named = true;
                rows.names = labels.iter().map(|l| l.to_string()).chain(names.iter().cloned()).collect();
                (start(*at)?, Way::Rows { has_labels: labels.is_some() })
            }
            Shape::Columns(_) => return Err("Columns are no records.".into()),
        };
        Ok(Self { feed, way, rows, bad: 0, resumed: None, ended: false })
    }

    /// Reads a record that looks like one before, and is not the last one. False if there is none.
    fn quick(&mut self) -> bool {
        let (d, rows) = (&self.feed.data[..], &mut self.rows);
        let mark = rows.grid.mark();
        let mut read = || {
            let mut at = after_blanks(d, self.feed.at);
            if let Way::Rows { has_labels } = self.way {
                let label = simple(d, at).filter(|_| d[at] == b'"')?;
                if has_labels && label.start < label.end {
                    rows.grid.piece(0, d, label.start, label.end);
                }
                at = after_blanks(d, label.next);
                at = after_blanks(d, at + (d.get(at)? == &b':') as usize);
            }
            let end = rows.quick(d, at)?;
            let next = after_blanks(d, end);
            let comma = d.get(next)? == &b',';
            // Whatever comes next has to be on its own line.
            let good = comma || matches!((&self.way, d[end]), (Way::Lines, b'\n' | b'\r' | b' '));
            good.then_some(next + comma as usize)
        };
        match read() {
            Some(at) => {
                rows.end();
                self.feed.at = at;
                true
            }
            None => {
                rows.grid.forget(mark);
                false
            }
        }
    }

    /// Reads one record. False at the end.
    fn record(&mut self) -> Result<bool, String> {
        let may_learn = self.resumed.is_none() && !matches!(self.way, Way::List { index: Some(_), .. });
        if may_learn && self.quick() {
            return Ok(true);
        }
        self.rows.used.clear();
        let count = self.rows.count;
        let more = self.closer()?;
        let f = &self.feed;
        if may_learn
            && self.rows.count == count + 1
            && let Some(start) = f.last.0.checked_sub(f.base)
        {
            let start = after_blanks(&f.data, start as usize);
            self.rows.models.learn(&f.data[start..(f.last.1 - f.base) as usize], &self.rows.used);
        }
        Ok(more)
    }

    /// The same for any record.
    fn closer(&mut self) -> Result<bool, String> {
        let (f, rows) = (&mut self.feed, &mut self.rows);
        let next = match &mut self.way {
            Way::Lines => return self.line(),
            Way::List { index, has_names, is_all } => {
                let next = if rows.count == 0 && f.eat(b']')? {
                    Some(false)
                } else {
                    let shift = index.is_some() as usize;
                    if let Some(index) = index {
                        index.value(1, |v| rows.put(0, v))?;
                        index.next_item(b']')?;
                    }
                    let add = |v: &Value| match v {
                        Value::List(cells) if *has_names => {
                            rows.list(cells, shift);
                            rows.end();
                        }
                        v => rows.record(v),
                    };
                    if f.value(1, add)?.is_some() { f.next_item(b']')? } else { None }
                };
                let resume = if next.is_none() { index.is_none() } else { next == Some(false) && *is_all };
                if resume {
                    self.way = Way::Lines;
                    self.resumed = Some((rows.count, next.is_none()));
                    return Ok(true);
                }
                next
            }
            Way::Rows { has_labels } => {
                let shift = *has_labels as usize;
                let label = |v: &Value| {
                    if shift > 0 {
                        rows.grid.cell(0, v.cell())
                    }
                };
                if f.value(1, label)?.is_some() && f.eat(b':')? {
                    let add = |v: &Value| {
                        if let Value::Object(fields) = v {
                            fields.iter().enumerate().for_each(|(c, f)| rows.put(c + shift, &f.1));
                        }
                        rows.end();
                    };
                    if f.value(1, add)?.is_some() { f.next_item(b'}')? } else { None }
                } else {
                    None
                }
            }
        };
        if next.is_none() {
            rows.grid.notes.push(damaged_after(rows.count));
        }
        Ok(next == Some(true))
    }

    /// Reads one record that is on its own line.
    fn line(&mut self) -> Result<bool, String> {
        let (rows, resumed) = (&mut self.rows, self.resumed);
        if resumed.is_some() {
            // What was between the records of the list, or another list that follows.
            while matches!(self.feed.peek()?, Some(b',' | b']' | b'}')) || rows.named && self.feed.peek()? == Some(b'[')
            {
                self.feed.at += 1;
            }
        }
        let add = |v: &Value| {
            let good = resumed.is_none() || rows.named == matches!(v, Value::Object(_));
            if good {
                rows.record(v);
            }
            good
        };
        if let Some(good) = self.feed.line(add)? {
            self.bad += (good != Some(true)) as usize;
            return Ok(true);
        }
        if let Some((count, damaged)) = resumed
            && count == rows.count
        {
            if damaged || self.bad > 0 {
                rows.grid.notes.push(damaged_after(rows.count));
            }
        } else if self.bad > rows.count {
            return Err("The JSON in this file is damaged.".into());
        } else if self.bad > 0 {
            let what = if self.bad == 1 { "damaged line is" } else { "damaged lines are" };
            rows.grid.notes.push(format!("{} {what} left out", self.bad));
        }
        Ok(false)
    }
}

fn damaged_after(rows: usize) -> String {
    format!("The file is damaged or incomplete after row {rows}")
}

impl Sheet for Records<'_> {
    fn next(&mut self) -> Result<Option<Grid>, String> {
        if self.ended {
            return Ok(None);
        }
        while !self.ended && !self.rows.grid.is_full() {
            self.ended = !self.record()?;
        }
        if self.ended {
            let cut_off = self.feed.text.is_cut_off().then(|| CUT_OFF.to_owned());
            let notes = self.rows.notes().into_iter().chain(cut_off);
            self.rows.grid.notes.extend(notes);
        }
        Ok(Some(self.rows.take()))
    }
}

/// The values of a list or an object, or the names in the latter.
struct Values<'a> {
    feed: Feed<'a>,
    is_object: bool,
    is_label: bool,
    ended: bool,
}

impl<'a> Values<'a> {
    fn new(bytes: &Bytes<'a>, column: &Column) -> Result<Self, String> {
        let mut feed = Feed::new(bytes, column.at)?;
        let is_object = feed.peek()? == Some(b'{');
        feed.at += 1;
        Ok(Self { feed, is_object, is_label: column.is_label, ended: false })
    }

    /// The next ones, up to `n`.
    fn take(&mut self, n: usize) -> Result<Side, String> {
        let mut side = Side::default();
        while !self.ended && side.places.len() < n {
            if !self.is_object {
                if self.feed.run(n - side.places.len(), Some(&mut side)) > 0 {
                    continue;
                }
            } else if let Some((name, value, is_number)) = self.feed.field() {
                if self.is_label {
                    side.push(name, false)
                } else {
                    side.push(value, is_number)
                }
                continue;
            }
            let mut add = |v: &Value| side.push(v.cell(), matches!(v, Value::Number(_)));
            if self.is_object {
                self.feed.value(1, |v| {
                    if self.is_label {
                        add(v)
                    }
                })?;
                self.feed.eat(b':')?;
            }
            self.feed.value(1, |v| {
                if !self.is_label {
                    add(v)
                }
            })?;
            self.ended = self.feed.next_item(if self.is_object { b'}' } else { b']' })? != Some(true);
        }
        Ok(side)
    }
}

/// Puts the rows together from columns that are in different places of the file.
struct Sides<'a> {
    columns: Vec<Mutex<Values<'a>>>,
    names: Vec<String>,
    is_cut: bool,
}

impl<'a> Sides<'a> {
    fn new(bytes: &Bytes<'a>, c: &Columns) -> Result<Self, String> {
        // Each column has its own part of the file in the memory.
        let bytes = bytes.clone().in_steps(2 * block() / c.columns.len().max(1));
        let columns = par::map(c.columns.len(), |i| Values::new(&bytes, &c.columns[i]).map(Mutex::new));
        let names = c.columns.iter().map(|c| c.name.clone()).collect();
        Ok(Self { columns: columns.into_iter().collect::<Result<_, _>>()?, names, is_cut: c.is_cut })
    }
}

impl Sheet for Sides<'_> {
    fn next(&mut self) -> Result<Option<Grid>, String> {
        let n = (block() / 16 / self.columns.len().max(1)).clamp(1, 1 << 18);
        let found = par::map(self.columns.len(), |i| self.columns[i].lock().unwrap().take(n));
        let sides = found.into_iter().collect::<Result<Vec<_>, _>>()?;
        let rows = sides.first().map_or(0, |s| s.places.len());
        if sides.iter().any(|s| s.places.len() != rows) {
            return Err("The JSON in this file is damaged.".into());
        } else if rows == 0 {
            return Ok(None);
        }
        let notes = if self.is_cut { vec![too_wide()] } else { Vec::new() };
        Ok(Some(Grid::by_column(sides, self.names.clone(), notes)))
    }
}

pub fn table(bytes: &Bytes, shape: &Shape, overrides: &Overrides) -> Result<Table, String> {
    const SOURCE: &str = "JSON";
    /// To unpack so much once takes less time than to do it for each column.
    const UNPACKED: u64 = 1 << 30;
    let named = match shape {
        Shape::Lines(is_named) => *is_named,
        Shape::List(l) => l.is_named,
        Shape::Rows { .. } => true,
        Shape::Columns(c) => {
            let bytes = if c.end <= UNPACKED { bytes.clone().anywhere(&mut Vec::new())? } else { bytes.clone() };
            return grid::table(&|| Ok(Box::new(Sides::new(&bytes, c)?)), true, SOURCE, overrides);
        }
    };
    grid::table(&|| Ok(Box::new(Records::new(bytes, shape)?)), named, SOURCE, overrides)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::csv::{Data, Table};

    fn open(s: &str) -> Table {
        let read = || {
            let (bytes, how) = (s.as_bytes(), Default::default());
            let bytes = Bytes::new(&bytes);
            super::table(&bytes, &super::open(&bytes).unwrap().unwrap(), &how).unwrap()
        };
        let (all, parts) = (read(), crate::source::tests::with_blocks(40, read));
        assert_eq!(self::all(&all), self::all(&parts), "{s}");
        all
    }

    /// The names of the columns and their values.
    fn all(t: &Table) -> Vec<(String, Vec<f64>)> {
        let values = |d: &Data| match d {
            Data::Number(v) | Data::Text { codes: v, .. } => {
                v.iter().map(|v| if v.is_nan() { -1.0 } else { v }).collect()
            }
            Data::Time { ns, .. } => ns.iter().map(|v| (*v / crate::time::SEC) as f64).collect(),
            _ => vec![],
        };
        t.columns.iter().map(|c| (c.name.clone(), values(&c.data))).collect()
    }

    fn table(columns: &[(&str, &[f64])]) -> Vec<(String, Vec<f64>)> {
        columns.iter().map(|(n, v)| (n.to_string(), v.to_vec())).collect()
    }

    #[test]
    fn records() {
        let want = table(&[
            ("t", &[0.0, 1.0, 2.0]),
            ("a.b", &[5.0, -1.0, 7.5]),
            ("on", &[1.0, 0.0, 1.0]),
            ("p[0]", &[-1.0, 3.0, -1.0]),
        ]);
        let rows = [
            r#"{"t":0,"a":{"b":5},"on":true}"#,
            r#"{"t":1,"a":{"b":null},"on":false,"p":[3]}"#,
            r#"{ "on":true, "t":"2", "a":{"b":7.5} }"#,
        ];
        assert_eq!(all(&open(&format!("[{}]", rows.join(",\n")))), want);
        assert_eq!(all(&open(&rows.join("\n"))), want);
        assert_eq!(all(&open(&format!("{{\"n\":3,\"data\":[{}]}}", rows.join(",")))), want);
        // The last line is still being written, or the list was never closed.
        for cut in [rows.join("\n") + "\n{\"t\":3,\"a", format!("[{},{{\"t\":", rows.join(","))] {
            let t = open(&cut);
            assert_eq!((all(&t), t.notes.len()), (want.clone(), 1));
        }
    }

    #[test]
    fn labels_that_count() {
        let count = |i, label: &str| {
            let mut labels = Labels::NONE;
            labels.see(i, label.as_bytes());
            labels.count
        };
        assert!(count(0, "0") && count(12, "12"));
        // The second one does not fit in the 32 bits of the web version.
        assert!(!count(1, "01") && !count(0, "4294967296") && !count(0, "9999999999999999999"));
    }

    #[test]
    fn tables_by_column_and_by_row() {
        let want = table(&[("a", &[1.0, 2.0, 3.0]), ("b", &[4.0, 5.0, 6.5])]);
        for s in [
            r#"{"a":[1,2,3],"b":[4,5,6.5],"unit":["V"]}"#,
            r#"{"a":{"0":1,"1":2,"2":3},"b":{"0":4,"1":5,"2":6.5}}"#,
            r#"{"0":{"a":1,"b":4},"1":{"a":2,"b":5},"2":{"a":3,"b":6.5}}"#,
            r#"{"columns":["a","b"],"index":[0,1,2],"data":[[1,4],[2,5],[3,6.5]]}"#,
            r#"[["a","b"],[1,4],[2,5],[3,6.5]]"#,
            "[\"a\",\"b\"]\n[1,4]\n[2,5]\n[3,6.5]",
            r#"{"meta":{"x":[1,2]},"hourly":{"a":[1,2,3],"b":[4,5,6.5]}}"#,
            r#"[{"series":[{"columns":["a","b"],"values":[[1,4],[2,5],[3,6.5]]}]}]"#,
        ] {
            assert_eq!(all(&open(s)), want, "{s}");
        }
        let t = open(r#"{"v":{"1718353800000":1,"1718353801000":2},"w":{"1718353800000":3,"1718353801000":4}}"#);
        assert_eq!(t.columns[0].name, "time");
    }

    /// Texts for the numbers up to `n`, with commas in between.
    fn list(n: usize, one: impl Fn(usize) -> String) -> String {
        (0..n).map(one).collect::<Vec<_>>().join(",")
    }

    #[test]
    fn many_columns() {
        let lists = list(150, |c| format!("\"c{c}\":[{}]", list(40, |r| (r * c).to_string())));
        let objects = list(150, |c| format!("\"c{c}\":{{{}}}", list(200, |r| format!("\"{r}\":{}", r * c))));
        let names = list(150, |c| format!("{{\"name\":\"c{c}\",\"type\":[\"x\"]}}"));
        let rows = list(200, |r| format!("[{}]", list(150, |c| (r * c).to_string())));
        for (s, rows) in [
            (format!("{{{lists}}}"), 40),
            (format!("{{{objects}}}"), 200),
            (format!("{{\"columns\":[{names}],\"data\":[{rows}]}}"), 200),
        ] {
            let t = open(&s);
            assert_eq!((t.columns.len(), t.rows, &*t.columns[149].name), (150, rows, "c149"));
            assert_eq!(all(&t)[149].1[7], 7.0 * 149.0);
        }
        // Many fields before the table, and more rows than are looked at one by one.
        let fields = list(120, |i| format!("\"m{i}\":{i}"));
        let t = open(&format!("{{{fields},\"data\":[{}]}}", list(60, |r| format!("{{\"t\":{r}}}"))));
        assert_eq!((t.columns.len(), t.rows), (1, 60));
        let t = open(&format!("{{{}}}", list(300, |r| format!("\"x{r}\":{{\"a\":{r},\"b\":1}}"))));
        assert_eq!((t.columns.len(), t.rows, &*t.columns[1].name), (3, 300, "a"));
        // Not every value is a row then.
        let last = format!("\"last\":{{\"a\":[{}]}}", list(900, |r| r.to_string()));
        let t = open(&format!("{{{},{last}}}", list(300, |r| format!("\"x{r}\":{{\"a\":{r},\"b\":1}}"))));
        assert_eq!((t.columns.len(), t.rows), (1, 900));
    }

    #[test]
    fn columns_are_typed_like_those_of_records() {
        let some = |i: usize| if i % 10 == 3 { "\"err\"".into() } else { format!("{i}.5") };
        let s = format!(
            "{{\"t\":[{}],\"v\":[{}],\"w\":[{}]}}",
            list(200, |i| i.to_string()),
            list(200, some),
            list(200, |i| format!("\"1,{i:03}\"")),
        );
        let t = open(&s);
        let v = all(&t);
        assert_eq!((v[1].1[2], v[1].1[3], t.columns[1].bad), (2.5, -1.0, 20));
        assert_eq!((v[2].1[0], v[2].1[7]), (1000.0, 1007.0));
    }

    #[test]
    fn rows_after_damage() {
        let rows = |n: usize| (0..n).map(|i| format!("{{\"t\":{i},\"s\":\"a\"}}")).collect::<Vec<_>>();
        let read = |s: &str, size: usize| {
            let (s, how) = (s.as_bytes(), Default::default());
            let bytes = Bytes::new(&s);
            let read = || super::table(&bytes, &super::open(&bytes).unwrap().unwrap(), &how).unwrap();
            let t = crate::source::tests::with_blocks(size, read);
            (t.rows, t.columns[0].name.clone(), t.notes)
        };
        let left_out = |n: usize| {
            vec![if n == 1 {
                "1 damaged line is left out".to_owned()
            } else {
                format!("{n} damaged lines are left out")
            }]
        };
        for (before, after) in [("[", "]"), ("{\"n\":1,\"data\":[", "]}")] {
            for insert in ["x", "\\", "\"", "}"] {
                let mut all = rows(2000);
                all[1500].insert_str(4, insert);
                let (count, name, notes) = read(&format!("{before}\n{}\n{after}", all.join(",\n")), 700);
                assert_eq!((count, &*name), (1999, "t"), "{before} {insert}");
                assert_eq!(notes.len(), 1, "{before} {insert}");
            }
            let mut all = rows(2000);
            all[1500].insert(4, 'x');
            let (count, _, notes) = read(&format!("{before}{}{after}", all.join(",")), 700);
            assert_eq!((count, notes), (1500, vec![damaged_after(1500)]));
        }
        // A list that ends too early, and one after the other.
        for size in [700, 1 << 20] {
            let mut all = rows(2000);
            all[1500].push(']');
            let text = format!("[{}]", all.join(",\n"));
            assert_eq!(read(&text, size), (2000, "t".into(), vec![]), "{size}");
            let text = format!("[{}]\n", rows(500).join(",\n"));
            assert_eq!(read(&text.repeat(3), size), (1500, "t".into(), vec![]), "{size}");
            let text = format!("[{}]\nthe end", rows(500).join(","));
            assert_eq!(read(&text, size), (500, "t".into(), vec![damaged_after(500)]), "{size}");
        }
        let text = rows(100).join("\n") + "\n{\"t\n" + &rows(100).join("\n");
        assert_eq!(read(&text, 700), (200, "t".into(), left_out(1)));
    }

    #[test]
    fn names_may_begin_late() {
        for s in ["[null,{\"t\":1},{\"t\":2}]", "[[],{\"t\":1},{\"t\":2}]", "{\"data\":[null,{\"t\":1},{\"t\":2}]}"] {
            assert_eq!(open(s).columns[0].name, "t", "{s}");
        }
    }

    #[test]
    fn texts() {
        let t = open("[{\"s\":\"a\\n\\\"b\\\" \\u00b0\\ud83d\\ude00\",\"v\":NaN},{\"s\":\"\",\"v\":-1e3}]");
        let Data::Text { labels, .. } = &t.columns[0].data else { panic!() };
        assert_eq!(**labels, ["a\n\"b\" °😀"]);
        assert_eq!(all(&t)[1].1, [-1.0, -1000.0]);
    }

    #[test]
    fn other_text_is_no_json() {
        for s in ["[Header]\na,b\n1,2\n", "{x}\n1\n2\n", "[1", "{", "[", "[[[["] {
            assert!(super::open(&Bytes::new(&s.as_bytes())).unwrap().is_none(), "{s}");
        }
    }
}
