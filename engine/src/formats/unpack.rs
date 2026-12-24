//! Compressed data and ZIP archives.

use crate::cut::Cut;
use crate::source::{Bytes, Packing};
use std::io::{Chain, Cursor, Read};

/// More than a file can sensibly expand to, against sizes that are made up.
const MOST: usize = 1100;

/// The frames of a zstd file, one after the other.
pub struct Frames<R: Read> {
    rest: Option<R>,
    frame: Option<Box<Frame<R>>>,
}

type Frame<R> = ruzstd::decoding::StreamingDecoder<Chain<Cursor<[u8; 4]>, R>, ruzstd::decoding::FrameDecoder>;

impl<R: Read> Frames<R> {
    pub fn new(from: R) -> Self {
        Self { rest: Some(from), frame: None }
    }

    /// Passes over frames with something else than data. The rest is gone at the end.
    fn open(&mut self) -> std::io::Result<()> {
        while let Some(mut from) = self.rest.take() {
            let (mut magic, mut n) = ([0; 4], 0);
            while n < 4 {
                match from.read(&mut magic[n..])? {
                    0 => return Ok(()),
                    more => n += more,
                }
            }
            if u32::from_le_bytes(magic) >> 4 == 0x0184_D2A5 {
                let mut size = [0; 4];
                from.read_exact(&mut size)?;
                std::io::copy(&mut from.by_ref().take(u32::from_le_bytes(size) as u64), &mut std::io::sink())?;
                self.rest = Some(from);
                continue;
            }
            let new = ruzstd::decoding::StreamingDecoder::new(Cursor::new(magic).chain(from));
            self.frame = Some(Box::new(new.map_err(std::io::Error::other)?));
            break;
        }
        Ok(())
    }
}

impl<R: Read> Read for Frames<R> {
    fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
        loop {
            if let Some(f) = &mut self.frame {
                let n = f.read(out)?;
                if n > 0 || out.is_empty() {
                    return Ok(n);
                }
                self.rest = self.frame.take().map(|f| f.into_inner().into_inner().1);
            }
            self.open()?;
            if self.frame.is_none() {
                return Ok(0);
            }
        }
    }
}

/// Zstd data that must be complete.
pub fn zstd_block(data: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    Frames::new(data).read_to_end(&mut out).ok()?;
    Some(out)
}

pub fn gzip_block(data: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    flate2::bufread::MultiGzDecoder::new(data).read_to_end(&mut out).ok()?;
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
    packed: u64,
    size: u64,
    /// Where its own header starts.
    at: u64,
}

pub struct Zip<'a> {
    bytes: Bytes<'a>,
    entries: Vec<Entry>,
}

/// What to say about a file in an archive that cannot be unpacked.
pub fn unusual(name: &str) -> String {
    format!("“{name}” is damaged or packed in an unusual way.")
}

impl<'a> Zip<'a> {
    /// `bytes` must not be packed again.
    pub fn open(bytes: Bytes<'a>) -> Result<Self, String> {
        let entries = Self::list(&bytes)?.ok_or("The archive is damaged or incomplete.")?;
        Ok(Self { bytes, entries })
    }

    fn list(bytes: &Bytes) -> Result<Option<Vec<Entry>>, String> {
        // The directory is at the end, before a comment of up to 64 kB.
        const TAIL: u64 = 65_557 + 20;
        let from = bytes.size().saturating_sub(TAIL);
        let tail = bytes.read(from, TAIL as usize)?;
        let Some((start, large, mut count)) = Self::end(&tail, from + tail.len() as u64) else { return Ok(None) };
        let mut start = start;
        if let Some(at) = large {
            let Some(b) = bytes.exact(at, 56)? else { return Ok(None) };
            let mut c = Cut(&b);
            if c.take(4) == Some(b"PK\x06\x06") {
                c.take(28);
                (count, _, start) = (c.u64().unwrap_or(0), c.u64(), c.u64().unwrap_or(0));
            }
        }
        let size = (bytes.size().saturating_sub(start)).min(1 << 30) as usize;
        Ok(Self::entries(&bytes.read(start, size)?, count))
    }

    /// Where the directory starts, where another one with 64 bits is, and the number of entries. `size` is the one of
    /// the whole file.
    fn end(tail: &[u8], size: u64) -> Option<(u64, Option<u64>, u64)> {
        let last = (0..=tail.len().checked_sub(22)?).rev();
        let end = last.into_iter().find(|i| tail[*i..].starts_with(b"PK\x05\x06"))?;
        let mut c = Cut::at(tail, end + 10)?;
        let (count, _) = (c.u16()? as u64, c.u32()?);
        let start = c.u32()? as u64;
        let mut large = None;
        if let Some(mut c) = end.checked_sub(20).and_then(|i| Cut::at(tail, i))
            && c.take(4)? == b"PK\x06\x07"
        {
            c.take(4)?;
            large = Some(c.u64()?).filter(|at| *at < size);
        }
        Some((start, large, count))
    }

    fn entries(directory: &[u8], count: u64) -> Option<Vec<Entry>> {
        let mut c = Cut(directory);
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

    fn entry(&self, name: &str) -> Result<&Entry, String> {
        let e = self.entries.iter().find(|e| e.name.eq_ignore_ascii_case(name));
        e.ok_or_else(|| format!("The file has no part “{name}”."))
    }

    /// A file in the archive.
    pub fn bytes(&self, name: &str) -> Result<Bytes<'a>, String> {
        let e = self.entry(name)?;
        if e.locked {
            return Err("The file is protected with a password.".into());
        }
        let head = self.bytes.exact(e.at, 30)?;
        let skip = head.and_then(|h| {
            let mut c = Cut::at(&h, 26)?;
            Some(c.u16()? as u64 + c.u16()? as u64)
        });
        let start = skip.map(|n| e.at + 30 + n).filter(|at| at.saturating_add(e.packed) <= self.bytes.size());
        let packing = match e.method {
            0 => Some(None),
            8 => Some(Some(Packing::Deflate)),
            93 => Some(Some(Packing::Zstd)),
            _ => None,
        };
        let (Some(start), Some(packing)) = (start, packing) else {
            return Err(unusual(name));
        };
        let bytes = self.bytes.part(start, e.packed);
        Ok(match packing {
            Some(p) => bytes.unpacked(p),
            None => bytes,
        })
    }

    /// The whole content of a file in the archive.
    pub fn read(&self, name: &str) -> Result<Vec<u8>, String> {
        let (bytes, mut notes) = (self.bytes(name)?, Vec::new());
        let content = bytes.whole(Some(self.entry(name)?.size), &mut notes);
        content.ok().filter(|_| notes.is_empty()).ok_or_else(|| unusual(name))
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
