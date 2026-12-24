//! Compressed data and ZIP archives.

use super::inflate::Inflated;
use crate::cut::Cut;
use crate::source::{Bytes, Packing};
use crate::spare;

/// More than a file can sensibly expand to, against sizes that are made up.
pub const MOST: usize = 1100;

pub fn gzip_block(data: &[u8]) -> Option<Vec<u8>> {
    // The last four bytes tell the size, unless there are several parts.
    let size = data.last_chunk().map_or(0, |b| u32::from_le_bytes(*b) as usize);
    Inflated::gzip(data).all(size.min(data.len().saturating_mul(MOST))).ok()
}

/// Copies are made 16 bytes at a time, so they may go so far beyond the end of what they are for.
pub const PAD: usize = 32;

/// Copies `n` bytes, always 16 at a time.
///
/// # Safety
/// `PAD` bytes more than `n` can be read and written, and `to` is not less than 16 bytes behind `from`.
#[inline(always)]
pub unsafe fn copy(from: *const u8, to: *mut u8, n: usize) {
    unsafe {
        let mut i = 0;
        loop {
            let some = from.add(i).cast::<[u8; 16]>().read();
            to.add(i).cast::<[u8; 16]>().write(some);
            i += 16;
            if i >= n {
                return;
            }
        }
    }
}

/// Copies `n` bytes that may be followed by the first ones of their copy.
///
/// # Safety
/// `PAD` bytes more than `n` can be written, and there are `back` bytes before `to`, but at least one.
#[inline(always)]
pub unsafe fn repeat(to: *mut u8, back: usize, n: usize) {
    unsafe {
        let from = to.sub(back);
        if back >= 16 {
            copy(from, to, n);
            return;
        }
        // Eight at a time, from a distance that is a multiple of the real one.
        let (mut i, mut far) = (0, back);
        if back < 8 {
            while i < 8 {
                *to.add(i) = *from.add(i);
                i += 1;
            }
            far = back * [0, 8, 4, 3, 2, 2, 2, 2][back];
        }
        while i < n {
            let eight = to.add(i).sub(far).cast::<u64>().read_unaligned();
            to.add(i).cast::<u64>().write_unaligned(eight);
            i += 8;
        }
    }
}

/// What is being unpacked, which has a size that is known.
struct Out {
    /// With `PAD` bytes more.
    data: Vec<u8>,
    n: usize,
    most: usize,
}

impl Out {
    fn new(size: usize, packed: usize) -> Self {
        let most = size.min(packed.saturating_mul(MOST));
        Self { data: spare::take(most + PAD), n: 0, most }
    }

    fn room(&self) -> usize {
        self.most - self.n
    }

    /// Moves the next bytes here.
    #[inline(always)]
    fn text(&mut self, from: &mut Cut, n: usize) -> Option<()> {
        if n > self.room() {
            return None;
        }
        match from.0.first_chunk::<16>() {
            // Most are short.
            Some(some) if n <= 16 => self.data.get_mut(self.n..)?.first_chunk_mut::<16>()?.copy_from_slice(some),
            _ => self.data[self.n..self.n + n].copy_from_slice(from.0.get(..n)?),
        }
        from.take(n)?;
        self.n += n;
        Some(())
    }

    /// Appends `n` bytes from `back` bytes before the end, which may overlap with what is written.
    #[inline(always)]
    fn repeat(&mut self, back: usize, n: usize) -> Option<()> {
        if back == 0 || back > self.n || n > self.room() {
            return None;
        }
        // Both ends were just compared.
        unsafe { repeat(self.data.as_mut_ptr().add(self.n), back, n) };
        self.n += n;
        Some(())
    }

    fn finish(mut self, size: usize) -> Option<Vec<u8>> {
        self.data.truncate(self.n);
        (self.n == size).then_some(self.data)
    }
}

pub fn snappy(data: &[u8]) -> Option<Vec<u8>> {
    let mut c = Cut(data);
    let size = c.varint()? as usize;
    let mut out = Out::new(size, data.len());
    while let Some(tag) = c.u8() {
        let long = (tag >> 2) as usize;
        let (back, n) = match tag & 3 {
            0 => {
                let n =
                    if long < 60 { long } else { c.take(long - 59)?.iter().rev().fold(0, |n, b| n << 8 | *b as usize) };
                out.text(&mut c, n + 1)?;
                continue;
            }
            1 => ((tag as usize >> 5) << 8 | c.u8()? as usize, (long & 7) + 4),
            2 => (c.u16()? as usize, long + 1),
            _ => (c.size()?, long + 1),
        };
        out.repeat(back, n)?;
    }
    out.finish(size)
}

/// Appends the content of an LZ4 block, which may refer to what is in `out` already.
fn lz4_into(data: &[u8], out: &mut Out) -> Option<()> {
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
        out.text(&mut c, n)?;
        if c.0.is_empty() {
            break;
        }
        let back = c.u16()? as usize;
        let n = long(&mut c, token & 15)? + 4;
        out.repeat(back, n)?;
    }
    Some(())
}

pub fn lz4_block(data: &[u8], size: usize) -> Option<Vec<u8>> {
    let mut out = Out::new(size, data.len());
    lz4_into(data, &mut out)?;
    out.finish(size)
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
    let mut out = Out::new(size, data.len());
    loop {
        let n = c.u32()?;
        if n == 0 {
            return out.finish(size);
        }
        let block = c.take((n & 0x7fff_ffff) as usize)?;
        if n >> 31 == 1 {
            out.text(&mut Cut(block), block.len())?;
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
        for start in 1..40 {
            for back in 1..=start {
                for n in 0..70 {
                    let mut want: Vec<u8> = (0..start as u8).collect();
                    (0..n).for_each(|_| want.push(want[want.len() - back]));
                    let mut out = Out::new(start + n, 100);
                    out.text(&mut Cut(&want[..start]), start).unwrap();
                    out.repeat(back, n).unwrap();
                    assert!(out.repeat(1, 1).is_none() && out.text(&mut Cut(b"a"), 1).is_none());
                    assert_eq!(out.finish(start + n).unwrap(), want, "{n} from {back} of {start}");
                }
            }
        }
        let mut out = Out::new(9, 9);
        out.text(&mut Cut(b"abc"), 3).unwrap();
        assert!(out.repeat(4, 1).is_none() && out.repeat(0, 1).is_none() && out.text(&mut Cut(b"abc"), 4).is_none());
    }

    #[test]
    fn small_blocks() {
        // Four literals, then a copy of eight from four back.
        assert_eq!(snappy(&[12, 3 << 2, b'a', b'b', b'c', b'd', 7 << 2 | 2, 4, 0]).unwrap(), b"abcdabcdabcd");
        assert_eq!(lz4_block(&[0x44, b'a', b'b', b'c', b'd', 4, 0, 0], 12).unwrap(), b"abcdabcdabcd");
        assert!(snappy(&[12, 3 << 2, b'a']).is_none() && lz4_block(&[0x44, b'a'], 12).is_none());
    }
}
