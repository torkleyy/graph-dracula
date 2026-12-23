//! A reader for the XML in office files. It ignores namespaces, which some programs spell out and others do not.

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
    /// `<a/>`, so no `Close` follows.
    pub empty: bool,
}

pub fn find(d: &[u8], what: &[u8]) -> Option<usize> {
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

/// The name without its namespace.
fn local(name: &[u8]) -> &[u8] {
    name.iter().position(|c| *c == b':').map_or(name, |i| &name[i + 1..])
}

impl<'a> Xml<'a> {
    pub fn new(data: &'a [u8]) -> Self {
        Self { rest: data }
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
                let end = d.iter().position(|c| *c == b'<').unwrap_or(d.len());
                self.rest = &d[end..];
                return Some(Token::Text(unescape(&d[..end])));
            }
            if let Some(data) = d.strip_prefix(b"<![CDATA[") {
                let end = find(data, b"]]>")?;
                self.rest = &data[end + 3..];
                return Some(Token::Text(Cow::Borrowed(&data[..end])));
            }
            if d.starts_with(b"<!--") {
                self.rest = &d[find(d, b"-->")? + 3..];
                continue;
            }
            // A `>` in quotes does not end the tag.
            let (mut end, mut quote) = (1, 0);
            loop {
                match *d.get(end)? {
                    b'>' if quote == 0 => break,
                    c @ (b'"' | b'\'') if quote == 0 => quote = c,
                    c if c == quote => quote = 0,
                    _ => {}
                }
                end += 1;
            }
            self.rest = &d[end + 1..];
            let tag = &d[1..end];
            match tag.first() {
                None | Some(b'?' | b'!') => continue,
                Some(b'/') => return Some(Token::Close(local(tag[1..].trim_ascii_end()))),
                _ => {}
            }
            let empty = tag.ends_with(b"/");
            let tag = &tag[..tag.len() - empty as usize];
            let name = tag.iter().position(u8::is_ascii_whitespace).unwrap_or(tag.len());
            return Some(Token::Open(Tag { name: local(&tag[..name]), attributes: &tag[name..], empty }));
        }
    }
}

impl<'a> Tag<'a> {
    #[inline]
    pub fn get(&self, name: &[u8]) -> Option<Cow<'a, [u8]>> {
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

    pub fn number(&self, name: &[u8]) -> Option<usize> {
        std::str::from_utf8(&self.get(name)?).ok()?.trim().parse().ok()
    }
}

fn unescape(s: &[u8]) -> Cow<'_, [u8]> {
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
}
