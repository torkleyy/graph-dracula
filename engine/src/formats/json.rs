//! JSON: a list of records, one record per line, or lists of values by their names, also deep inside of a document.

use super::grid::Grid;
use std::{borrow::Cow, collections::HashMap};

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
            Value::Object(_) => {
                self.named = true;
                self.value(v);
            }
            Value::List(items) => {
                items.iter().take(MOST_COLUMNS).enumerate().for_each(|(i, v)| self.put(i, v));
            }
            v => self.put(0, v),
        }
        self.grid.end_row();
        self.count += 1;
    }

    fn finish(mut self) -> Grid {
        if self.names.len() >= MOST_COLUMNS {
            self.grid.notes.push(format!("Only the first {MOST_COLUMNS} names are shown"));
        }
        if self.long {
            self.grid.notes.push(format!("Lists with more than {LONGEST} values inside of records are left out"));
        }
        if self.named {
            self.grid.names = Some(self.names);
        }
        self.grid
    }
}

// ---------------------------------------------------------------- documents

/// A table inside of a document.
enum Found<'v, 'a> {
    Records(&'v [Value<'a>], Option<Vec<String>>, Option<&'v [Value<'a>]>),
    /// Lists of values with their names.
    Lists(Vec<(&'v Text<'a>, &'v [Value<'a>])>),
    /// Objects with the same names in each one, which are the rows if the flag is set.
    Objects(&'v [(Text<'a>, Value<'a>)], bool),
}

/// The names in a list next to the rows.
fn names(v: &Value) -> Option<Vec<String>> {
    let Value::List(items) = v else { return None };
    let one = |v: &Value| match v {
        Value::Text(t) => Some(String::from_utf8_lossy(t).into_owned()),
        Value::Object(fields) => {
            let name = fields.iter().find(|(k, _)| matches!(&**k, b"name" | b"text" | b"id"))?;
            Some(String::from_utf8_lossy(name.1.cell()).into_owned())
        }
        _ => None,
    };
    items.iter().map(one).collect()
}

/// Finds the largest table in a document, and its number of rows. The outer one is better than one inside of its
/// records, unless that is far longer.
fn find<'v, 'a>(v: &'v Value<'a>) -> Option<(usize, Found<'v, 'a>)> {
    let better = |a: Option<(usize, Found<'v, 'a>)>, b: Option<(usize, Found<'v, 'a>)>, factor: usize| match (a, b) {
        (Some(a), Some(b)) => Some(if b.0 > a.0 * factor { b } else { a }),
        (a, b) => a.or(b),
    };
    match v {
        Value::List(items) => {
            let records = items.len() > 1 && !items.iter().all(Value::is_plain);
            let own = records.then_some((items.len(), Found::Records(items, None, None)));
            let inner = items.iter().take(100).map(find).fold(None, |a, b| better(a, b, 1));
            better(own, inner, 10)
        }
        Value::Object(fields) => {
            let lists: Vec<_> = fields
                .iter()
                .filter_map(|(k, v)| if let Value::List(items) = v { Some((k, &items[..])) } else { None })
                .filter(|(_, items)| items.len() > 1 && items.iter().all(Value::is_plain))
                .collect();
            let longest = lists.iter().map(|l| l.1.len()).max().unwrap_or(0);
            let same: Vec<_> = lists.into_iter().filter(|l| l.1.len() == longest).collect();

            let first = if let Some((_, Value::Object(f))) = fields.first() { &f[..] } else { &[] };
            let like_first = |(_, v): &(Text, Value)| match v {
                Value::Object(f) => {
                    f.len() == first.len() && f.iter().zip(first).all(|(a, b)| a.0 == b.0 && a.1.is_plain())
                }
                _ => false,
            };
            let own = if !first.is_empty() && fields.len() + first.len() > 3 && fields.iter().all(like_first) {
                let rows = fields.len() > first.len();
                Some((fields.len().max(first.len()), Found::Objects(fields, rows)))
            } else {
                (longest > 1).then_some((longest, Found::Lists(same)))
            };

            let near =
                |words: &[&str]| fields.iter().find(|(k, _)| words.iter().any(|w| w.as_bytes() == &**k)).map(|f| &f.1);
            let inner = fields.iter().map(|(_, v)| {
                let mut found = find(v);
                if let (Some((n, Found::Records(items, head @ None, index))), Value::List(own)) = (&mut found, v)
                    && std::ptr::eq(*items, &own[..])
                    && matches!(items.first(), Some(Value::List(_)))
                {
                    *head = near(&["columns", "fields", "header", "headers", "names", "keys"]).and_then(names);
                    *index = match near(&["index"]) {
                        Some(Value::List(i)) if i.len() == *n && i.iter().all(Value::is_plain) => Some(i),
                        _ => None,
                    };
                }
                found
            });
            // The list of the names is no table if there are rows, too.
            let inner = inner.fold(None, |a, b| better(a, b, 1));
            match (&own, &inner) {
                (Some((n, Found::Lists(_))), Some((m, Found::Records(..)))) if m * 10 >= *n => inner,
                _ => better(own, inner, 1),
            }
        }
        _ => None,
    }
}

/// The name for the labels of the rows. Pandas writes times as milliseconds.
fn index_name<'k>(mut keys: impl Iterator<Item = &'k [u8]>) -> &'static str {
    if keys.all(|k| k.len() == 13 && k.iter().all(u8::is_ascii_digit)) { "time" } else { "index" }
}

/// Whether the labels only count the rows.
fn counts<'k>(keys: impl Iterator<Item = &'k [u8]>) -> bool {
    keys.enumerate().all(|(i, k)| k == i.to_string().as_bytes())
}

fn table(found: Found) -> Grid {
    let mut rows = Rows::default();
    let text = |t: &[u8]| String::from_utf8_lossy(t).into_owned();
    match found {
        Found::Records(items, names, index) => {
            let index = index.filter(|i| !counts(i.iter().map(Value::cell)));
            let shift = index.is_some() as usize;
            for (i, v) in items.iter().enumerate() {
                match v {
                    Value::List(cells) if names.is_some() => {
                        index.iter().for_each(|index| rows.put(0, &index[i]));
                        cells.iter().enumerate().for_each(|(c, v)| rows.put(c + shift, v));
                        rows.grid.end_row();
                    }
                    v => rows.record(v),
                }
            }
            if let Some(names) = names {
                let first = index.map(|i| index_name(i.iter().map(Value::cell)).to_owned());
                (rows.named, rows.names) = (true, first.into_iter().chain(names).collect());
            }
        }
        Found::Lists(lists) => {
            for i in 0..lists.first().map_or(0, |l| l.1.len()) {
                lists.iter().enumerate().for_each(|(c, l)| rows.put(c, &l.1[i]));
                rows.grid.end_row();
            }
            (rows.named, rows.names) = (true, lists.iter().map(|l| text(l.0)).collect());
        }
        Found::Objects(fields, are_rows) => {
            let inner = |i: usize| if let Value::Object(f) = &fields[i].1 { &f[..] } else { &[] };
            let (outer_keys, inner_keys) = (|| fields.iter().map(|f| &*f.0), || inner(0).iter().map(|f| &*f.0));
            let (labels, names): (Vec<&[u8]>, Vec<&[u8]>) = if are_rows {
                (outer_keys().collect(), inner_keys().collect())
            } else {
                (inner_keys().collect(), outer_keys().collect())
            };
            let shift = !counts(labels.iter().copied()) as usize;
            for (r, label) in labels.iter().enumerate() {
                if shift > 0 {
                    rows.grid.cell(0, label);
                }
                for c in 0..names.len() {
                    rows.put(c + shift, if are_rows { &inner(r)[c].1 } else { &inner(c)[r].1 });
                }
                rows.grid.end_row();
            }
            let first = (shift > 0).then(|| index_name(labels.iter().copied()).to_owned());
            (rows.named, rows.names) = (true, first.into_iter().chain(names.iter().map(|n| text(n))).collect());
        }
    }
    rows.finish()
}

/// Reads one value after the other.
fn lines(data: &[u8]) -> Option<Grid> {
    let mut p = Parser { data, at: 0 };
    let (mut rows, mut bad) = (Rows::default(), 0);
    while p.peek().is_some() {
        let start = p.at;
        let value = p.value(0).filter(|v| !v.is_plain());
        // Whatever comes next has to be on its own line.
        let ended = matches!(p.data.get(p.at), None | Some(b'\n' | b'\r' | b' ' | b',' | b'{' | 0x1e));
        if let Some(v) = value.filter(|_| ended) {
            rows.record(&v);
            p.eat(b',');
        } else {
            bad += 1;
            p.at = start + data[start..].iter().position(|c| *c == b'\n').unwrap_or(data.len() - start);
        }
    }
    if bad > rows.count {
        return None;
    }
    let mut grid = rows.finish();
    if bad > 0 {
        grid.notes.push(format!("{bad} {} left out", if bad == 1 { "damaged line is" } else { "damaged lines are" }));
    }
    Some(grid)
}

/// None if this is something else after all.
pub fn load(data: &[u8]) -> Option<Grid> {
    let mut p = Parser { data, at: 0 };
    if p.peek()? == b'{' {
        let document = p.value(0);
        return match document {
            Some(v) if p.peek().is_none() => match find(&v) {
                Some((_, found)) => Some(table(found)),
                None => {
                    let mut rows = Rows::default();
                    rows.record(&v);
                    Some(rows.finish())
                }
            },
            _ => lines(data),
        };
    }
    if !p.eat(b'[') {
        return None;
    }
    let (mut rows, mut first) = (Rows::default(), None);
    let mut complete = p.eat(b']');
    while !complete {
        let Some(v) = p.value(1) else { break };
        rows.record(&v);
        first = if rows.count == 1 { Some(v) } else { None };
        complete = p.eat(b']');
        if !complete && !p.eat(b',') {
            break;
        }
    }
    if complete && p.peek().is_some() {
        return lines(data);
    }
    if let Some((_, found)) = first.as_ref().filter(|_| complete).and_then(find) {
        return Some(table(found));
    }
    if !complete {
        // What was read of a long list is still useful.
        if rows.count < 2 || !rows.named {
            return None;
        }
        rows.grid.notes.push(format!("The file is damaged or incomplete after row {}", rows.count));
    }
    Some(rows.finish())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::csv::{Data, Table};

    fn open(s: &str) -> Table {
        load(s.as_bytes()).unwrap().table("JSON", &Default::default()).unwrap()
    }

    /// The names of the columns and their values.
    fn all(t: &Table) -> Vec<(String, Vec<f64>)> {
        let values = |d: &Data| match d {
            Data::Number(v) | Data::Text { codes: v, .. } => {
                v.iter().map(|v| if v.is_nan() { -1.0 } else { *v }).collect()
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
            assert!(load(s.as_bytes()).is_none(), "{s}");
        }
    }
}
