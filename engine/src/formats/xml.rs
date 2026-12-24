//! A reader for the XML in office files. It ignores namespaces, which some programs spell out and others do not.

use crate::{
    marks::{first, marks, near},
    par,
    source::{Bytes, Text, block},
};
use std::borrow::Cow;

pub struct Xml<'a> {
    rest: &'a [u8],
}

pub enum Token<'a> {
    Open(Tag<'a>),
    Close(&'a [u8]),
    Text(Cow<'a, [u8]>),
}

pub struct Tag<'a> {
    pub name: &'a [u8],
    attributes: &'a [u8],
    /// Where the first quotes are in the attributes, always two for each. More than these are looked for.
    quotes: [u32; QUOTES],
    count: usize,
    /// `<a/>`, so no `Close` follows.
    pub empty: bool,
}

const QUOTES: usize = 16;

fn find(d: &[u8], what: &[u8]) -> Option<usize> {
    let first = *what.first()?;
    let mut from = 0;
    loop {
        from += d.get(from..)?.iter().position(|c| *c == first)?;
        if d[from..].starts_with(what) {
            return Some(from);
        }
        from += 1;
    }
}

/// Whether an element with this name ends right before `at`.
fn closes(d: &[u8], at: usize, name: &[u8]) -> bool {
    let Some(rest) = d[..at].strip_suffix(b">").and_then(|d| d.strip_suffix(name)) else { return false };
    let prefix = rest.iter().rev().take(20).position(|c| !c.is_ascii_alphanumeric() && *c != b':');
    prefix.is_some_and(|n| rest[..rest.len() - n].ends_with(b"</") && (n == 0 || rest.ends_with(b":")))
}

/// Cuts XML behind elements with a name, for each core or a little more.
pub fn split<'d>(d: &'d [u8], name: &[u8]) -> Vec<&'d [u8]> {
    let size = d.len().div_ceil((d.len() >> 20).clamp(1, par::free()));
    let (mut parts, mut from) = (Vec::new(), 0);
    while from < d.len() {
        let end = (from + size..=d.len()).find(|at| d[at - 1] == b'>' && closes(d, *at, name)).unwrap_or(d.len());
        parts.push(&d[from..end]);
        from = end;
    }
    parts
}

/// A long XML text in blocks, which end behind elements with a name.
pub struct Pieces<'a> {
    text: Text<'a>,
    name: &'static [u8],
    rest: Vec<u8>,
    ended: bool,
}

impl<'a> Pieces<'a> {
    pub fn new(bytes: &Bytes<'a>, name: &'static [u8]) -> Result<Self, String> {
        Ok(Self { text: Text::new(bytes)?, name, rest: Vec::new(), ended: false })
    }

    pub fn next(&mut self) -> Result<Option<Vec<u8>>, String> {
        let mut out = std::mem::take(&mut self.rest);
        while !self.ended {
            let from = out.len();
            let goal = from.max(1) + block();
            out.reserve_exact(goal - from);
            while out.len() < goal && !self.ended {
                self.ended = self.text.fill(&mut out, goal - from)? == 0;
            }
            // What was there before has no end.
            let mut ends = (from.max(1)..=out.len()).rev().filter(|at| out[at - 1] == b'>');
            if !self.ended
                && let Some(end) = ends.find(|at| closes(&out, *at, self.name))
            {
                self.rest = out.split_off(end);
                break;
            }
        }
        Ok((!out.is_empty()).then_some(out))
    }

    /// Whether the end is missing.
    pub fn is_cut_off(&self) -> bool {
        self.text.is_cut_off()
    }
}

/// The name without its namespace.
fn local(name: &[u8]) -> &[u8] {
    name.iter().position(|c| *c == b':').map_or(name, |i| &name[i + 1..])
}

impl<'a> Xml<'a> {
    pub fn new(data: &'a [u8]) -> Self {
        Self { rest: data }
    }

    /// What was not read yet.
    pub fn rest(&self) -> &'a [u8] {
        self.rest
    }

    /// Passes over some bytes that were read in another way.
    pub fn pass(&mut self, n: usize) {
        self.rest = &self.rest[n..];
    }

    /// Goes behind the end of the element that was just opened.
    pub fn close(&mut self) {
        let mut depth = 1;
        while depth > 0
            && let Some(t) = self.next()
        {
            match t {
                Token::Open(t) => depth += !t.empty as usize,
                Token::Close(_) => depth -= 1,
                Token::Text(_) => {}
            }
        }
    }

    /// The text up to the end of the element that was just opened, without that of elements in `skip`.
    pub fn text(&mut self, skip: &[&[u8]]) -> Vec<u8> {
        let (mut out, mut depth, mut skipped) = (Vec::new(), 1, None);
        for t in self.by_ref() {
            match t {
                Token::Open(t) if !t.empty => {
                    depth += 1;
                    if skipped.is_none() && skip.contains(&t.name) {
                        skipped = Some(depth);
                    }
                }
                Token::Open(_) => {}
                Token::Close(_) => {
                    if skipped == Some(depth) {
                        skipped = None;
                    }
                    depth -= 1;
                    if depth == 0 {
                        break;
                    }
                }
                Token::Text(t) if skipped.is_none() => out.extend_from_slice(&t),
                Token::Text(_) => {}
            }
        }
        out
    }
}

impl<'a> Iterator for Xml<'a> {
    type Item = Token<'a>;

    #[inline]
    fn next(&mut self) -> Option<Token<'a>> {
        loop {
            let d = self.rest;
            if d.first()? != &b'<' {
                let start = first(d, 0, |c| c == b'<' || c == b'&').unwrap_or(0);
                let end = d[start..].iter().position(|c| *c == b'<').map_or(d.len(), |n| start + n);
                self.rest = &d[end..];
                let text = &d[..end];
                return Some(Token::Text(if end == start { Cow::Borrowed(text) } else { unescape(text) }));
            }
            match d.get(1) {
                Some(b'!') => {
                    if let Some(data) = d.strip_prefix(b"<![CDATA[") {
                        let end = find(data, b"]]>")?;
                        self.rest = &data[end + 3..];
                        return Some(Token::Text(Cow::Borrowed(&data[..end])));
                    }
                    if d.starts_with(b"<!--") {
                        self.rest = &d[find(d, b"-->")? + 3..];
                        continue;
                    }
                }
                // It has no attributes.
                Some(b'/') => {
                    let end = first(d, 2, |c| c == b'>').or_else(|| d.iter().position(|c| *c == b'>'))?;
                    self.rest = &d[end + 1..];
                    return Some(Token::Close(local(d[2..end].trim_ascii_end())));
                }
                _ => {}
            }
            let (mut quotes, mut count) = ([0; QUOTES], 0);
            let end = tag_end(d, &mut quotes, &mut count)?;
            self.rest = &d[end + 1..];
            let tag = &d[1..end];
            if matches!(tag.first(), None | Some(b'?' | b'!')) {
                continue;
            }
            let empty = tag.ends_with(b"/");
            let tag = &tag[..tag.len() - empty as usize];
            // No name is longer than what comes before the first quote.
            let name = tag.iter().position(u8::is_ascii_whitespace).unwrap_or(tag.len());
            let from = name as u32 + 1;
            quotes.iter_mut().for_each(|q| *q = q.saturating_sub(from));
            return Some(Token::Open(Tag {
                name: local(&tag[..name]),
                attributes: &tag[name..],
                quotes,
                count,
                empty,
            }));
        }
    }
}

/// Where the tag at the start ends, and the quotes in it. A `>` between them does not end the tag.
#[inline(always)]
fn tag_end(d: &[u8], quotes: &mut [u32; QUOTES], count: &mut usize) -> Option<usize> {
    let (mut at, mut quote) = (0, 0);
    loop {
        let [ends, double, single] = marks(&near(d, at), *b">\"'");
        let mut left = ends | double | single;
        while left != 0 {
            // Between quotes, only the same one is of interest.
            let some = match quote {
                0 => left,
                b'"' => left & double,
                _ => left & single,
            };
            if some == 0 {
                break;
            }
            let place = some.trailing_zeros();
            left &= !1 << place;
            let i = at + place as usize;
            if quote == 0 && d[i] == b'>' {
                return Some(i);
            }
            quote = if quote == 0 { d[i] } else { 0 };
            if let Some(q) = quotes.get_mut(*count) {
                *q = i as u32;
            }
            *count += 1;
        }
        at += 64;
        if at >= d.len() {
            return None;
        }
    }
}

impl<'a> Tag<'a> {
    #[inline(always)]
    pub fn get(&self, name: &[u8]) -> Option<Cow<'a, [u8]>> {
        if self.count > QUOTES {
            return self.find(name);
        }
        let d = self.attributes;
        for q in self.quotes[..self.count & !1].as_chunks::<2>().0 {
            let [start, end] = q.map(|q| q as usize);
            // Almost no one writes blanks around the `=`.
            let Some(equals) = start.checked_sub(1).filter(|e| d.get(*e) == Some(&b'=')) else {
                return self.find(name);
            };
            let Some(from) = equals.checked_sub(name.len()) else { continue };
            if d[from..equals] == *name {
                if from == 0 || d[from - 1] == b':' || d[from - 1].is_ascii_whitespace() {
                    return Some(unescape(&d[start + 1..end]));
                }
            } else if d[equals - 1].is_ascii_whitespace() {
                return self.find(name);
            }
        }
        None
    }

    /// The same for unusual ones.
    fn find(&self, name: &[u8]) -> Option<Cow<'a, [u8]>> {
        let mut rest = self.attributes;
        loop {
            let equals = rest.iter().position(|c| *c == b'=')?;
            let key = local(rest[..equals].trim_ascii());
            let value = rest[equals + 1..].trim_ascii_start();
            let (quote, value) = value.split_first()?;
            let end = value.iter().position(|c| c == quote)?;
            if key == name {
                return Some(unescape(&value[..end]));
            }
            rest = &value[end + 1..];
        }
    }

    pub fn text(&self, name: &[u8]) -> Option<String> {
        self.get(name).map(|v| String::from_utf8_lossy(&v).into_owned())
    }

    #[inline(always)]
    pub fn number(&self, name: &[u8]) -> Option<usize> {
        whole(&self.get(name)?)
    }
}

/// A whole number, which may have blanks around it.
pub fn whole(text: &[u8]) -> Option<usize> {
    if let [first, rest @ ..] = text
        && rest.len() < 16
        && text.iter().all(u8::is_ascii_digit)
    {
        return Some(rest.iter().fold((first - b'0') as usize, |n, c| n * 10 + (c - b'0') as usize));
    }
    std::str::from_utf8(text).ok()?.trim().parse().ok()
}

#[inline(always)]
fn unescape(s: &[u8]) -> Cow<'_, [u8]> {
    if s.contains(&b'&') { resolve(s) } else { Cow::Borrowed(s) }
}

fn resolve(s: &[u8]) -> Cow<'_, [u8]> {
    if !s.contains(&b'&') {
        return Cow::Borrowed(s);
    }
    let (mut out, mut rest) = (Vec::with_capacity(s.len()), s);
    while let Some(i) = rest.iter().position(|c| *c == b'&') {
        out.extend_from_slice(&rest[..i]);
        rest = &rest[i..];
        let end = rest.iter().take(12).position(|c| *c == b';');
        let c = end.and_then(|e| match &rest[1..e] {
            b"amp" => Some('&'),
            b"lt" => Some('<'),
            b"gt" => Some('>'),
            b"quot" => Some('"'),
            b"apos" => Some('\''),
            code => {
                let code = std::str::from_utf8(code.strip_prefix(b"#")?).ok()?;
                let hex = code.strip_prefix(['x', 'X']);
                char::from_u32(hex.map_or_else(|| code.parse(), |h| u32::from_str_radix(h, 16)).ok()?)
            }
        });
        match (c, end) {
            (Some(c), Some(e)) => {
                out.extend_from_slice(c.encode_utf8(&mut [0; 4]).as_bytes());
                rest = &rest[e + 1..];
            }
            _ => {
                out.push(b'&');
                rest = &rest[1..];
            }
        }
    }
    out.extend_from_slice(rest);
    Cow::Owned(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokens() {
        let src = b"<?xml version='1.0'?><!-- <no> --><x:a n:k = 'a>b' j=\"&lt;&#x41;&#66;&no;\"><b/>1 &amp; 2<![CDATA[<3>]]></x:a >";
        let mut out = Vec::new();
        for t in Xml::new(src) {
            out.push(match t {
                Token::Open(t) => {
                    let of = |k: &[u8]| t.text(k).unwrap_or_default();
                    format!("{} {} {} {}", String::from_utf8_lossy(t.name), of(b"k"), of(b"j"), t.empty)
                }
                Token::Close(n) => format!("/{}", String::from_utf8_lossy(n)),
                Token::Text(t) => String::from_utf8_lossy(&t).into_owned(),
            });
        }
        assert_eq!(out, ["a a>b <AB&no; false", "b   true", "1 & 2", "<3>", "/a"]);
        let mut x = Xml::new(b"<is><t>a</t><rPh><t>no</t></rPh><r><t> b</t></r></is>c");
        x.next();
        assert_eq!(x.text(&[b"rPh"]), b"a b");
        for cut in 0..src.len() {
            Xml::new(&src[..cut]).count();
        }
    }

    #[test]
    fn long_texts_come_in_pieces() {
        let xml = "<a>1</a><n:a >2</n:a><ba>3</ba><n:a>4</n:a>5".repeat(3);
        let file = xml.as_bytes();
        for size in [1, 7, 30, 1000] {
            let pieces = crate::source::tests::with_blocks(size, || {
                let mut p = Pieces::new(&Bytes::new(&file), b"a").unwrap();
                std::iter::from_fn(|| p.next().unwrap()).collect::<Vec<_>>()
            });
            assert_eq!(pieces.concat(), xml.as_bytes());
            let good = |p: &Vec<u8>| p.ends_with(b"</a>") || p.ends_with(b"</n:a>");
            assert!(pieces[..pieces.len() - 1].iter().all(good), "{size}");
        }
    }
}
