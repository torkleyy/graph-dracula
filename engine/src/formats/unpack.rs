//! Compressed data and ZIP archives.

use super::cut::Cut;
use std::io::Read;

/// More than a file can sensibly expand to, against sizes that are made up.
const MOST: usize = 1100;

/// Reads until the end, or up to where the data is damaged. That is an error only if nothing was read before.
fn all(mut from: impl Read, notes: &mut Vec<String>) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    match from.read_to_end(&mut out) {
        Err(_) if out.is_empty() => Err("The compressed data is damaged.".into()),
        Err(_) => {
            notes.push("The compressed file is damaged or incomplete, so the end is missing".into());
            Ok(out)
        }
        Ok(_) => Ok(out),
    }
}

pub fn gzip(data: &[u8], notes: &mut Vec<String>) -> Result<Vec<u8>, String> {
    all(flate2::bufread::MultiGzDecoder::new(data), notes)
}

/// The frames of a zstd file, one after the other.
struct Frames<'a> {
    rest: &'a [u8],
    frame: Option<Box<ruzstd::decoding::StreamingDecoder<&'a [u8], ruzstd::decoding::FrameDecoder>>>,
}

impl Read for Frames<'_> {
    fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
        loop {
            if let Some(f) = &mut self.frame {
                let n = f.read(out)?;
                if n > 0 || out.is_empty() {
                    return Ok(n);
                }
                self.rest = self.frame.take().map_or(self.rest, |f| f.into_inner());
            }
            let mut c = Cut(self.rest);
            match c.u32() {
                None => return Ok(0),
                // A frame with something else than data.
                Some(magic) if magic >> 4 == 0x0184_D2A5 => {
                    let skipped = c.size().and_then(|n| c.take(n));
                    self.rest = if skipped.is_some() { c.0 } else { &[] };
                }
                Some(_) => {
                    let new = ruzstd::decoding::StreamingDecoder::new(self.rest).map_err(std::io::Error::other)?;
                    self.frame = Some(Box::new(new));
                }
            }
        }
    }
}

pub fn zstd(data: &[u8], notes: &mut Vec<String>) -> Result<Vec<u8>, String> {
    all(Frames { rest: data, frame: None }, notes)
}

/// Zstd data that must be complete.
pub fn zstd_block(data: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    Frames { rest: data, frame: None }.read_to_end(&mut out).ok()?;
    Some(out)
}

pub fn gzip_block(data: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    flate2::bufread::MultiGzDecoder::new(data).read_to_end(&mut out).ok()?;
    Some(out)
}

fn inflate(data: &[u8], size: usize) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(size.min(data.len().saturating_mul(MOST)));
    flate2::bufread::DeflateDecoder::new(data).read_to_end(&mut out).ok()?;
    Some(out)
}

/// Appends `n` bytes from `back` bytes before the end, which may overlap with what is written.
fn repeat(out: &mut Vec<u8>, back: usize, n: usize) -> Option<()> {
    let from = out.len().checked_sub(back).filter(|_| back > 0)?;
    if back >= n {
        out.extend_from_within(from..from + n);
    } else {
        for i in from..from + n {
            out.push(out[i]);
        }
    }
    Some(())
}

pub fn snappy(data: &[u8]) -> Option<Vec<u8>> {
    let mut c = Cut(data);
    let size = c.varint()? as usize;
    let mut out = Vec::with_capacity(size.min(data.len().saturating_mul(MOST)));
    while let Some(tag) = c.u8() {
        let long = (tag >> 2) as usize;
        let (back, n) = match tag & 3 {
            0 => {
                let n =
                    if long < 60 { long } else { c.take(long - 59)?.iter().rev().fold(0, |n, b| n << 8 | *b as usize) };
                out.extend_from_slice(c.take(n + 1)?);
                continue;
            }
            1 => ((tag as usize >> 5) << 8 | c.u8()? as usize, (long & 7) + 4),
            2 => (c.u16()? as usize, long + 1),
            _ => (c.size()?, long + 1),
        };
        repeat(&mut out, back, n)?;
    }
    (out.len() == size).then_some(out)
}

/// Appends the content of an LZ4 block, which may refer to what is in `out` already.
fn lz4_into(data: &[u8], out: &mut Vec<u8>) -> Option<()> {
    let mut c = Cut(data);
    let long = |c: &mut Cut, short: u8| {
        let mut n = short as usize;
        if short == 15 {
            loop {
                let more = c.u8()?;
                n += more as usize;
                if more < 255 {
                    break;
                }
            }
        }
        Some(n)
    };
    while let Some(token) = c.u8() {
        let n = long(&mut c, token >> 4)?;
        out.extend_from_slice(c.take(n)?);
        if c.0.is_empty() {
            break;
        }
        let back = c.u16()? as usize;
        let n = long(&mut c, token & 15)? + 4;
        repeat(out, back, n)?;
    }
    Some(())
}

pub fn lz4_block(data: &[u8], size: usize) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(size.min(data.len().saturating_mul(MOST)));
    lz4_into(data, &mut out)?;
    (out.len() == size).then_some(out)
}

/// LZ4 blocks with their sizes, as Hadoop writes them.
pub fn lz4_hadoop(data: &[u8], size: usize) -> Option<Vec<u8>> {
    let (mut c, mut out) = (Cut(data), Vec::new());
    while !c.0.is_empty() {
        let whole = u32::from_be_bytes(c.array()?) as usize;
        let packed = u32::from_be_bytes(c.array()?) as usize;
        out.extend(lz4_block(c.take(packed)?, whole)?);
    }
    (out.len() == size).then_some(out)
}

pub fn lz4_frame(data: &[u8], size: usize) -> Option<Vec<u8>> {
    let mut c = Cut(data);
    if c.u32()? != 0x184D_2204 {
        return None;
    }
    let flags = c.u8()?;
    // The largest block, the size and dictionary if present, and a checksum of the header.
    c.take(1 + if flags & 8 > 0 { 8 } else { 0 } + if flags & 1 > 0 { 4 } else { 0 } + 1)?;
    let mut out = Vec::with_capacity(size.min(data.len().saturating_mul(MOST)));
    loop {
        let n = c.u32()?;
        if n == 0 {
            return (out.len() == size).then_some(out);
        }
        let block = c.take((n & 0x7fff_ffff) as usize)?;
        if n >> 31 == 1 {
            out.extend_from_slice(block);
        } else {
            lz4_into(block, &mut out)?;
        }
        if flags & 16 > 0 {
            c.take(4)?;
        }
    }
}

// ---------------------------------------------------------------- ZIP

struct Entry {
    name: String,
    method: u16,
    locked: bool,
    packed: usize,
    size: usize,
    /// Where its own header starts.
    at: usize,
}

pub struct Zip<'a> {
    data: &'a [u8],
    entries: Vec<Entry>,
}

impl<'a> Zip<'a> {
    pub fn open(data: &'a [u8]) -> Result<Self, String> {
        Self::list(data).map(|entries| Self { data, entries }).ok_or("The archive is damaged or incomplete.".into())
    }

    fn list(data: &[u8]) -> Option<Vec<Entry>> {
        // The directory is at the end, before a comment of up to 64 kB.
        let last = (data.len().saturating_sub(65_557)..=data.len().checked_sub(22)?).rev();
        let end = last.into_iter().find(|i| data[*i..].starts_with(b"PK\x05\x06"))?;
        let mut c = Cut::at(data, end + 10)?;
        let (mut count, _) = (c.u16()? as u64, c.u32()?);
        let mut start = c.u32()? as u64;
        // Large archives have another directory end with 64 bits before that.
        if let Some(mut c) = end.checked_sub(20).and_then(|i| Cut::at(data, i))
            && c.take(4)? == b"PK\x06\x07"
        {
            c.take(4)?;
            let mut c = Cut::at(data, c.u64()? as usize)?;
            if c.take(4)? == b"PK\x06\x06" {
                c.take(28)?;
                (count, _, start) = (c.u64()?, c.u64()?, c.u64()?);
            }
        }
        let mut c = Cut::at(data, start as usize)?;
        let mut out = Vec::new();
        for _ in 0..count {
            if c.take(4)? != b"PK\x01\x02" {
                return None;
            }
            c.take(4)?;
            let (flags, method) = (c.u16()?, c.u16()?);
            c.take(8)?;
            let (mut packed, mut size) = (c.u32()? as u64, c.u32()? as u64);
            let (name, extra, comment) = (c.u16()?, c.u16()?, c.u16()?);
            c.take(8)?;
            let mut at = c.u32()? as u64;
            let name = String::from_utf8_lossy(c.take(name as usize)?).replace('\\', "/");
            let mut extra = Cut(c.take(extra as usize)?);
            c.take(comment as usize)?;
            while let (Some(id), Some(n)) = (extra.u16(), extra.u16()) {
                let Some(field) = extra.take(n as usize) else { break };
                if id == 1 {
                    let mut f = Cut(field);
                    for v in [&mut size, &mut packed, &mut at] {
                        if *v == u32::MAX as u64 {
                            *v = f.u64()?;
                        }
                    }
                }
            }
            let (packed, size, at) = (packed as usize, size as usize, at as usize);
            out.push(Entry { name, method, locked: flags & 1 > 0, packed, size, at });
        }
        Some(out)
    }

    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.entries.iter().map(|e| e.name.as_str())
    }

    pub fn has(&self, name: &str) -> bool {
        self.names().any(|n| n.eq_ignore_ascii_case(name))
    }

    pub fn read(&self, name: &str) -> Result<Vec<u8>, String> {
        let e = self.entries.iter().find(|e| e.name.eq_ignore_ascii_case(name));
        let e = e.ok_or_else(|| format!("The file has no part “{name}”."))?;
        if e.locked {
            return Err("The file is protected with a password.".into());
        }
        let packed = || {
            let mut c = Cut::at(self.data, e.at)?;
            c.take(26)?;
            let skip = c.u16()? as usize + c.u16()? as usize;
            c.take(skip)?;
            c.take(e.packed)
        };
        let content = packed().and_then(|p| match e.method {
            0 => Some(p.to_vec()),
            8 => inflate(p, e.size),
            93 => zstd_block(p),
            _ => None,
        });
        content.ok_or_else(|| format!("“{name}” is damaged or packed in an unusual way."))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn copies_may_overlap() {
        let mut out = b"abc".to_vec();
        repeat(&mut out, 2, 5).unwrap();
        assert_eq!(out, b"abcbcbcb");
        assert!(repeat(&mut out, 9, 1).is_none() && repeat(&mut out, 0, 1).is_none());
    }

    #[test]
    fn small_blocks() {
        // Four literals, then a copy of eight from four back.
        assert_eq!(snappy(&[12, 3 << 2, b'a', b'b', b'c', b'd', 7 << 2 | 2, 4, 0]).unwrap(), b"abcdabcdabcd");
        assert_eq!(lz4_block(&[0x44, b'a', b'b', b'c', b'd', 4, 0, 0], 12).unwrap(), b"abcdabcdabcd");
        assert!(snappy(&[12, 3 << 2, b'a']).is_none() && lz4_block(&[0x44, b'a'], 12).is_none());
    }
}
