//! JSON: a list of records, one record per line, or lists of values by their names, also deep inside of a document.

use super::grid::{self, Grid, Sheet};
use crate::{
    csv::{self, Overrides, Table},
    par,
    source::{Bytes, Text as Letters, block},
};
use std::{
    borrow::Cow,
    collections::HashMap,
    hash::{DefaultHasher, Hash, Hasher},
};

/// Longer lists inside of a record are no columns.
const LONGEST: usize = 16;
/// A file with more names than this uses them for something else.
const MOST_COLUMNS: usize = 4000;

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

/// Passes the values of an object and their names to `each`. False if the line is none.
pub fn fields(line: &[u8], each: &mut impl FnMut(&[u8], &[u8])) -> bool {
    fn walk(path: &mut Vec<u8>, v: &Value, each: &mut impl FnMut(&[u8], &[u8])) {
        let end = path.len();
        match v {
            Value::Object(fields) => {
                for (name, v) in fields {
                    if end > 0 {
                        path.push(b'.');
                    }
                    path.extend_from_slice(name);
                    walk(path, v, each);
                    path.truncate(end);
                }
            }
            Value::List(items) if items.len() > LONGEST => {}
            Value::List(items) => {
                for (i, v) in items.iter().enumerate() {
                    path.extend_from_slice(format!("[{i}]").as_bytes());
                    walk(path, v, each);
                    path.truncate(end);
                }
            }
            v => each(path, v.cell()),
        }
    }
    let mut p = Parser { data: line, at: 0 };
    let Some(v @ Value::Object(_)) = p.value(0).filter(|_| p.peek().is_none()) else { return false };
    walk(&mut Vec::new(), &v, each);
    true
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
}

impl Rows {
    fn column(&mut self) -> Option<usize> {
        let next = if self.last + 1 < self.names.len() { self.last + 1 } else { 0 };
        if self.names.get(next).is_some_and(|n| n.as_bytes() == self.path) {
            self.last = next;
            return Some(next);
        }
        let new = self.names.len();
        self.last = match self.columns.get(&self.path) {
            Some(i) => *i,
            None if new >= MOST_COLUMNS => return None,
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
        match v {
            Value::Number(n) => self.grid.number(column, n),
            v => self.grid.cell(column, v.cell()),
        }
    }

    fn record(&mut self, v: &Value) {
        match v {
            Value::Object(_) => self.value(v),
            Value::List(items) => {
                items.iter().take(MOST_COLUMNS).enumerate().for_each(|(i, v)| self.put(i, v));
            }
            v => self.put(0, v),
        }
        self.end();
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
        if self.names.len() >= MOST_COLUMNS {
            notes.push(format!("Only the first {MOST_COLUMNS} names are shown"));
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
    ended: bool,
}

impl<'a> Feed<'a> {
    fn new(bytes: &Bytes<'a>, at: u64) -> Result<Self, String> {
        Ok(Self { text: Letters::at(bytes, at)?, data: Vec::new(), at: 0, base: at, ended: false })
    }

    /// Reads on. What was used before is gone then.
    fn more(&mut self) -> Result<(), String> {
        self.data.drain(..self.at);
        (self.base, self.at) = (self.base + self.at as u64, 0);
        // Of long records, twice as much each time.
        let n = self.data.len().max(block().min(1 << 20));
        self.ended |= self.text.fill(&mut self.data, n)? == 0;
        Ok(())
    }

    fn position(&self) -> u64 {
        self.base + self.at as u64
    }

    fn peek(&mut self) -> Result<Option<u8>, String> {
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
        loop {
            let mut p = Parser { data: &self.data[self.at..], at: 0 };
            let found = p.value(depth);
            let left = p.data.len() - p.at;
            match &found {
                // A number may go on.
                Some(v) if left > 0 || self.ended => {
                    let (out, used) = (f(v), p.at);
                    self.at += used;
                    return Ok(Some(out));
                }
                // `\u1234` is the longest that counts as one.
                None if left > 6 || self.ended => return Ok(None),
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
        let (mut depth, mut quoted) = (0, false);
        loop {
            while let Some(c) = self.data.get(self.at) {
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
            if self.ended {
                return Ok(false);
            }
            self.more()?;
        }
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
        self.count &= label == i.to_string().as_bytes();
        self.millis &= label.len() == 13 && label.iter().all(u8::is_ascii_digit);
    }

    /// The name for their column, if they need one.
    fn name(self) -> Option<&'static str> {
        if self.count { None } else { Some(if self.millis { "time" } else { "index" }) }
    }
}

/// What a value is, with only the first ones of what is inside of it, and where it starts.
struct Outline {
    at: u64,
    what: What,
}

enum What {
    Plain { text: Vec<u8>, is_text: bool },
    List { items: Vec<Outline>, count: usize, plain: bool, labels: Labels },
    Object { fields: Vec<(Vec<u8>, Outline)>, like: Like, labels: Labels, alike: bool },
}

/// What two objects have in common if they are rows or columns of one table.
#[derive(Clone, Copy, PartialEq)]
struct Like {
    count: usize,
    names: u64,
    /// Nothing is inside of the values.
    plain: bool,
}

impl Outline {
    fn read(f: &mut Feed, depth: usize) -> Result<Option<Self>, String> {
        /// Of values with others inside, and of plain ones, which may be the names of columns.
        const KEPT: [usize; 2] = [100, MOST_COLUMNS];
        let first = f.peek()?;
        let at = f.position();
        if depth > 100 {
            return Ok(None);
        }
        let mut labels = Labels::NONE;
        match first {
            Some(b'[') => {
                f.at += 1;
                let (mut items, mut count, mut plain) = (Vec::new(), 0, true);
                let mut more = !f.eat(b']')?;
                while more {
                    let is_plain = !matches!(f.peek()?, Some(b'[' | b'{'));
                    let kept = items.len() < KEPT[is_plain as usize];
                    plain &= is_plain;
                    if is_plain {
                        let at = f.position();
                        let look = |v: &Value| {
                            labels.see(count, v.cell());
                            kept.then(|| Self::plain(at, v))
                        };
                        let Some(item) = f.value(depth + 1, look)? else { return Ok(None) };
                        items.extend(item);
                    } else if kept {
                        let Some(item) = Self::read(f, depth + 1)? else { return Ok(None) };
                        items.push(item);
                    } else if !f.skip()? {
                        return Ok(None);
                    }
                    count += 1;
                    let Some(next) = f.next_item(b']')? else { return Ok(None) };
                    more = next;
                }
                Ok(Some(Self { at, what: What::List { items, count, plain, labels } }))
            }
            Some(b'{') => {
                f.at += 1;
                let (mut fields, mut names) = (Vec::new(), DefaultHasher::new());
                let (mut like, mut alike, mut model) = (Like { count: 0, names: 0, plain: true }, true, None);
                let mut more = !f.eat(b'}')?;
                while more {
                    let kept = fields.len() < MOST_COLUMNS;
                    let see = |v: &Value| {
                        labels.see(like.count, v.cell());
                        v.cell().hash(&mut names);
                        matches!(v, Value::Text(_)).then(|| if kept { v.cell().to_vec() } else { Vec::new() })
                    };
                    let Some(Some(name)) = f.value(depth + 1, see)? else { return Ok(None) };
                    if !f.eat(b':')? {
                        return Ok(None);
                    }
                    let is_plain = !matches!(f.peek()?, Some(b'[' | b'{'));
                    like.plain &= is_plain;
                    let inner = if fields.len() < KEPT[is_plain as usize] {
                        let Some(v) = Self::read(f, depth + 1)? else { return Ok(None) };
                        let inner = if let What::Object { like, .. } = v.what { Some(like) } else { None };
                        fields.push((name, v));
                        inner
                    } else {
                        let Some(inner) = f.value(depth + 1, Like::of)? else { return Ok(None) };
                        inner
                    };
                    alike &= inner.is_some_and(|l| l.plain && l == *model.get_or_insert(l));
                    like.count += 1;
                    let Some(next) = f.next_item(b'}')? else { return Ok(None) };
                    more = next;
                }
                like.names = names.finish();
                Ok(Some(Self { at, what: What::Object { fields, like, labels, alike } }))
            }
            _ => f.value(depth, |v| Self::plain(at, v)),
        }
    }

    fn plain(at: u64, v: &Value) -> Self {
        let text = v.cell();
        let text = text[..text.len().min(1000)].to_vec();
        Self { at, what: What::Plain { text, is_text: matches!(v, Value::Text(_)) } }
    }
}

impl Like {
    fn of(v: &Value) -> Option<Self> {
        let Value::Object(fields) = v else { return None };
        let mut names = DefaultHasher::new();
        fields.iter().for_each(|(name, _)| (&**name).hash(&mut names));
        Some(Self { count: fields.len(), names: names.finish(), plain: fields.iter().all(|f| f.1.is_plain()) })
    }
}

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
    /// The columns are lists or objects, and the first one may be the names inside of the objects.
    Columns(Vec<Column>),
}

pub struct List {
    at: u64,
    /// The names of the columns if the rows are lists.
    names: Option<Vec<String>>,
    /// Another list with the label of each row, and a name for these.
    index: Option<(u64, &'static str)>,
    is_named: bool,
}

pub struct Column {
    name: String,
    at: u64,
    is_label: bool,
}

/// The names in a list next to the rows.
fn names(v: &Outline) -> Option<Vec<String>> {
    let What::List { items, .. } = &v.what else { return None };
    let text = |t: &[u8]| String::from_utf8_lossy(t).into_owned();
    let one = |v: &Outline| match &v.what {
        What::Plain { text: t, is_text: true } => Some(text(t)),
        What::Object { fields, .. } => {
            let name = fields.iter().find(|(k, _)| matches!(&**k, b"name" | b"text" | b"id"))?;
            if let What::Plain { text: t, .. } = &name.1.what { Some(text(t)) } else { Some(String::new()) }
        }
        _ => None,
    };
    items.iter().map(one).collect()
}

/// Finds the largest table in a document, and its number of rows. The outer one is better than one inside of its
/// records, unless that is far longer.
fn find(v: &Outline) -> Option<(usize, Shape)> {
    let better = |a: Option<(usize, Shape)>, b: Option<(usize, Shape)>, factor: usize| match (a, b) {
        (Some(a), Some(b)) => Some(if b.0 > a.0 * factor { b } else { a }),
        (a, b) => a.or(b),
    };
    let text = |t: &[u8]| String::from_utf8_lossy(t).into_owned();
    match &v.what {
        What::Plain { .. } => None,
        What::List { items, count, plain, .. } => {
            let is_named = matches!(items.first(), Some(Outline { what: What::Object { .. }, .. }));
            let list = || List { at: v.at, names: None, index: None, is_named };
            let own = (*count > 1 && !plain).then(|| (*count, Shape::List(list())));
            let inner = items.iter().take(100).map(find).fold(None, |a, b| better(a, b, 1));
            better(own, inner, 10)
        }
        What::Object { fields, like, labels, alike } => {
            let lists = || {
                fields.iter().filter_map(|(k, v)| match v.what {
                    What::List { count, plain: true, .. } if count > 1 => Some((k, v.at, count)),
                    _ => None,
                })
            };
            let longest = lists().map(|l| l.2).max().unwrap_or(0);
            let first = match fields.first() {
                Some((_, Outline { at, what: What::Object { fields, like, labels, .. } })) => {
                    Some((*at, fields, like.count, labels))
                }
                _ => None,
            };
            let own = match first {
                Some((first_at, inside, size, inner)) if *alike && size > 0 && like.count + size > 3 => {
                    let shape = if like.count > size {
                        let names = inside.iter().map(|f| text(&f.0)).collect();
                        Shape::Rows { at: v.at, names, labels: labels.name() }
                    } else {
                        let label = inner.name().map(|n| Column { name: n.to_owned(), at: first_at, is_label: true });
                        let one = |(k, v): &(Vec<u8>, Outline)| Column { name: text(k), at: v.at, is_label: false };
                        Shape::Columns(label.into_iter().chain(fields.iter().map(one)).collect())
                    };
                    Some((like.count.max(size), shape))
                }
                _ => (longest > 1).then(|| {
                    let same = lists().filter(|l| l.2 == longest);
                    let one = |(k, at, _): (&Vec<u8>, u64, _)| Column { name: text(k), at, is_label: false };
                    (longest, Shape::Columns(same.map(one).collect()))
                }),
            };
            let is_lists = own.is_some() && !(*alike && first.is_some());

            let near =
                |words: &[&str]| fields.iter().find(|(k, _)| words.iter().any(|w| w.as_bytes() == &**k)).map(|f| &f.1);
            let inner = fields.iter().map(|(_, v)| {
                let mut found = find(v);
                if let (Some((n, Shape::List(list))), What::List { items, .. }) = (&mut found, &v.what)
                    && list.at == v.at
                    && matches!(items.first(), Some(Outline { what: What::List { .. }, .. }))
                {
                    list.names = near(&["columns", "fields", "header", "headers", "names", "keys"]).and_then(names);
                    list.is_named = list.names.is_some();
                    list.index = near(&["index"]).and_then(|i| match i.what {
                        What::List { count, plain: true, labels, .. } if count == *n => Some((i.at, labels.name()?)),
                        _ => None,
                    });
                }
                found
            });
            // The list of the names is no table if there are rows, too.
            let inner = inner.fold(None, |a, b| better(a, b, 1));
            match (&own, &inner) {
                (Some((n, _)), Some((m, Shape::List(_)))) if is_lists && m * 10 >= *n => inner,
                _ => better(own, inner, 1),
            }
        }
    }
}

/// How many values are looked at to tell whether a text is JSON.
const TRIED: usize = 1000;

/// Finds the table in a text. None if this is something else after all.
pub fn open(bytes: &Bytes) -> Result<Option<Shape>, String> {
    let mut f = Feed::new(bytes, 0)?;
    if f.peek()? == Some(b'{') {
        let document = Outline::read(&mut f, 0)?.filter(|_| matches!(f.peek(), Ok(None)));
        return match document {
            Some(v) => Ok(Some(find(&v).map_or(Shape::Lines(true), |f| f.1))),
            None => lines(bytes),
        };
    }
    if !f.eat(b'[')? {
        return Ok(None);
    }
    let list = |is_named| Shape::List(List { at: 0, names: None, index: None, is_named });
    if f.eat(b']')? {
        return if f.peek()?.is_some() { lines(bytes) } else { Ok(Some(list(false))) };
    }
    let Some(first) = Outline::read(&mut f, 1)? else { return Ok(None) };
    let is_named = matches!(first.what, What::Object { .. });
    match f.next_item(b']')? {
        None => return Ok(None),
        Some(false) if f.peek()?.is_some() => return lines(bytes),
        Some(false) => return Ok(Some(find(&first).map_or(list(is_named), |f| f.1))),
        Some(true) => {}
    }
    // Each line may be a list, which is not that long.
    let mut count = 1;
    while f.position() < block() as u64 {
        let good = if count < TRIED { f.value(1, |_| ())?.is_some() } else { f.skip()? };
        count += good as usize;
        match if good { f.next_item(b']')? } else { None } {
            Some(true) => {}
            Some(false) if f.peek()?.is_some() => return lines(bytes),
            Some(false) => break,
            // What was read of a long list is still useful.
            None => return Ok((count > 1 && is_named).then(|| list(true))),
        }
    }
    Ok(Some(list(is_named)))
}

fn lines(bytes: &Bytes) -> Result<Option<Shape>, String> {
    let mut l = Lines { feed: Feed::new(bytes, 0)?, bad: 0 };
    let (mut count, mut is_named) = (0, false);
    while count + l.bad < TRIED
        && let Some(good) = l.next(|v| matches!(v, Value::Object(_)))?
    {
        if let Some(object) = good {
            is_named |= object;
            count += 1;
        }
    }
    Ok((l.bad <= count).then_some(Shape::Lines(is_named)))
}

// ---------------------------------------------------------------- tables

/// Reads one value after the other.
struct Lines<'a> {
    feed: Feed<'a>,
    bad: usize,
}

impl Lines<'_> {
    /// Passes the next value to `f`. The inner result is none if it is damaged, and the outer one at the end.
    fn next<R>(&mut self, f: impl FnOnce(&Value) -> R) -> Result<Option<Option<R>>, String> {
        let feed = &mut self.feed;
        if feed.peek()?.is_none() {
            return Ok(None);
        }
        // Whatever comes next has to be on its own line.
        let after = |p: &Feed| matches!(p.data.get(p.at), None | Some(b'\n' | b'\r' | b' ' | b',' | b'{' | 0x1e));
        let start = feed.position();
        let found = feed.value(0, |v| (!v.is_plain()).then(|| f(v)))?.flatten();
        if let Some(out) = found.filter(|_| after(feed)) {
            feed.eat(b',')?;
            return Ok(Some(Some(out)));
        }
        self.bad += 1;
        // The rest of the line, from where the value began if that is still there.
        feed.at = start.checked_sub(feed.base).map_or(feed.at, |at| at as usize);
        loop {
            if let Some(n) = feed.data[feed.at..].iter().position(|c| *c == b'\n') {
                feed.at += n;
                break;
            }
            feed.at = feed.data.len();
            if feed.ended {
                break;
            }
            feed.more()?;
        }
        Ok(Some(None))
    }
}

enum Way<'a> {
    Lines(Lines<'a>),
    /// With the labels of the rows, and whether there are names for the columns.
    List(Feed<'a>, Option<Feed<'a>>, bool),
    /// And whether the names are labels.
    Rows(Feed<'a>, bool),
}

struct Records<'a> {
    way: Way<'a>,
    rows: Rows,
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
        let way = match shape {
            Shape::Lines(is_named) => {
                rows.named = *is_named;
                Way::Lines(Lines { feed: Feed::new(bytes, 0)?, bad: 0 })
            }
            Shape::List(l) => {
                rows.named = l.is_named;
                if let Some(names) = &l.names {
                    let first = l.index.map(|i| i.1.to_owned());
                    rows.names = first.into_iter().chain(names.iter().cloned()).collect();
                }
                Way::List(start(l.at)?, l.index.map(|i| start(i.0)).transpose()?, l.names.is_some())
            }
            Shape::Rows { at, names, labels } => {
                rows.named = true;
                rows.names = labels.iter().map(|l| l.to_string()).chain(names.iter().cloned()).collect();
                Way::Rows(start(*at)?, labels.is_some())
            }
            Shape::Columns(_) => return Err("Columns are no records.".into()),
        };
        Ok(Self { way, rows, ended: false })
    }

    /// Reads one record. False at the end.
    fn record(&mut self) -> Result<bool, String> {
        let rows = &mut self.rows;
        let damaged = |rows: &mut Rows| {
            rows.grid.notes.push(format!("The file is damaged or incomplete after row {}", rows.count));
            Ok(false)
        };
        match &mut self.way {
            Way::Lines(l) => {
                if l.next(|v| rows.record(v))?.is_some() {
                    return Ok(true);
                }
                if l.bad > rows.count {
                    return Err("The JSON in this file is damaged.".into());
                } else if l.bad > 0 {
                    let what = if l.bad == 1 { "damaged line is" } else { "damaged lines are" };
                    rows.grid.notes.push(format!("{} {what} left out", l.bad));
                }
                Ok(false)
            }
            Way::List(f, index, has_names) => {
                if rows.count == 0 && f.eat(b']')? {
                    return Ok(false);
                }
                let shift = index.is_some() as usize;
                if let Some(index) = index {
                    index.value(1, |v| rows.put(0, v))?;
                    index.next_item(b']')?;
                }
                let add = |v: &Value| match v {
                    Value::List(cells) if *has_names => {
                        cells.iter().take(MOST_COLUMNS).enumerate().for_each(|(c, v)| rows.put(c + shift, v));
                        rows.end();
                    }
                    v => rows.record(v),
                };
                if f.value(1, add)?.is_none() {
                    return damaged(rows);
                }
                f.next_item(b']')?.map_or_else(|| damaged(rows), Ok)
            }
            Way::Rows(f, has_labels) => {
                let shift = *has_labels as usize;
                if f.value(1, |v| {
                    if shift > 0 {
                        rows.grid.cell(0, v.cell())
                    }
                })?
                .is_none()
                    || !f.eat(b':')?
                {
                    return damaged(rows);
                }
                let add = |v: &Value| {
                    if let Value::Object(fields) = v {
                        fields.iter().enumerate().for_each(|(c, f)| rows.put(c + shift, &f.1));
                    }
                    rows.end();
                };
                if f.value(1, add)?.is_none() {
                    return damaged(rows);
                }
                f.next_item(b'}')?.map_or_else(|| damaged(rows), Ok)
            }
        }
    }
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
            let notes = self.rows.notes();
            self.rows.grid.notes.extend(notes);
        }
        Ok(Some(self.rows.take()))
    }
}

/// Passes the values of a list or an object on, or the names in the latter.
fn cells(bytes: &Bytes, column: &Column, each: &mut dyn FnMut(&[&[u8]])) -> Result<(), String> {
    const AT_ONCE: usize = 1 << 16;
    let mut f = Feed::new(bytes, column.at)?;
    let is_object = f.peek()? == Some(b'{');
    f.at += 1;
    let (mut text, mut ends, mut more) = (Vec::new(), Vec::new(), true);
    while more {
        let mut add = |v: &Value| {
            text.extend_from_slice(v.cell());
            ends.push(text.len());
        };
        if is_object {
            f.value(1, |v| {
                if column.is_label {
                    add(v)
                }
            })?;
            f.eat(b':')?;
        }
        f.value(1, |v| {
            if !column.is_label {
                add(v)
            }
        })?;
        more = f.next_item(if is_object { b'}' } else { b']' })? == Some(true);
        if !more || ends.len() == AT_ONCE {
            let starts = std::iter::once(0).chain(ends.iter().copied());
            each(&starts.zip(&ends).map(|(from, to)| &text[from..*to]).collect::<Vec<_>>());
            text.clear();
            ends.clear();
        }
    }
    Ok(())
}

pub fn table(bytes: &Bytes, shape: &Shape, overrides: &Overrides) -> Result<Table, String> {
    const SOURCE: &str = "JSON";
    let Shape::Columns(columns) = shape else {
        let named = match shape {
            Shape::Lines(is_named) => *is_named,
            Shape::List(l) => l.is_named,
            _ => true,
        };
        return grid::table(&|| Ok(Box::new(Records::new(bytes, shape)?)), named, SOURCE, overrides);
    };
    let (names, units) = csv::headings(columns.iter().map(|c| c.name.clone()).collect());
    let found = par::map(columns.len(), |i| {
        csv::text_column(names[i].clone(), units[i].clone(), &|each| cells(bytes, &columns[i], each))
    });
    let mut found = found.into_iter().collect::<Result<Vec<_>, _>>()?;
    let rows = found.iter().filter_map(csv::Column::rows).max().unwrap_or(0);
    if found.iter().filter_map(csv::Column::rows).any(|n| n != rows) {
        return Err("The JSON in this file is damaged.".into());
    }
    found.retain(|c| !matches!(c.data, csv::Data::Empty));
    overrides.scale(&mut found);
    Ok(Table { format: None, source: SOURCE, columns: found, rows, notes: Vec::new() })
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
