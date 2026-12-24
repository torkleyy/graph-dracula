//! Files that are read piece by piece, as one may be larger than the memory, and what is packed inside of them.

use crate::formats::{inflate::Inflated, zstd::Frames};
#[cfg(not(target_arch = "wasm32"))]
use crate::spare;
#[cfg(not(target_arch = "wasm32"))]
use std::sync::Mutex;
use std::{
    borrow::Cow,
    io::{self, BufRead, BufReader, Read},
    sync::{Arc, OnceLock},
};

/// The bytes that are read from a file at once.
const STEP: usize = 1 << 20;
const TOO_LARGE: &str = "The content of this file is too large for the memory.";
pub const CUT_OFF: &str = "The compressed file is damaged or incomplete, so the end is missing";

pub trait Source: Sync {
    fn size(&self) -> u64;
    /// The `n` bytes from `at` on, or fewer if the file ends before.
    fn read(&self, at: u64, n: usize) -> io::Result<Cow<'_, [u8]>>;
    /// The same, to where they belong. Returns how many there are.
    fn read_to(&self, at: u64, out: &mut [u8]) -> io::Result<usize> {
        let read = self.read(at, out.len())?;
        out[..read.len()].copy_from_slice(&read);
        Ok(read.len())
    }
    /// Closes the file until it is read again, as only some hundred can be open at once.
    fn rest(&self) {}
}

fn slice(data: &[u8], at: u64, n: usize) -> &[u8] {
    let from = at.min(data.len() as u64) as usize;
    &data[from..from.saturating_add(n).min(data.len())]
}

impl Source for Vec<u8> {
    fn size(&self) -> u64 {
        self.len() as u64
    }

    fn read(&self, at: u64, n: usize) -> io::Result<Cow<'_, [u8]>> {
        Ok(Cow::Borrowed(slice(self, at, n)))
    }
}

impl Source for &[u8] {
    fn size(&self) -> u64 {
        self.len() as u64
    }

    fn read(&self, at: u64, n: usize) -> io::Result<Cow<'_, [u8]>> {
        Ok(Cow::Borrowed(slice(self, at, n)))
    }
}

impl<S: Source + Send> Source for Arc<S> {
    fn size(&self) -> u64 {
        (**self).size()
    }

    fn read(&self, at: u64, n: usize) -> io::Result<Cow<'_, [u8]>> {
        (**self).read(at, n)
    }

    fn read_to(&self, at: u64, out: &mut [u8]) -> io::Result<usize> {
        (**self).read_to(at, out)
    }
}

/// A file as long as it was when it was opened.
#[cfg(not(target_arch = "wasm32"))]
struct Disk {
    path: std::path::PathBuf,
    file: Mutex<Option<Arc<std::fs::File>>>,
    about: std::fs::Metadata,
}

/// Stays the same when a file is written to, but not when another one takes its place. Windows may give both the same
/// time, though.
#[cfg(not(target_arch = "wasm32"))]
fn identity(about: &std::fs::Metadata) -> (u64, u64) {
    #[cfg(unix)]
    return (std::os::unix::fs::MetadataExt::dev(about), std::os::unix::fs::MetadataExt::ino(about));
    #[cfg(windows)]
    return (std::os::windows::fs::MetadataExt::creation_time(about), 0);
}

#[cfg(not(target_arch = "wasm32"))]
impl Disk {
    fn file(&self) -> io::Result<Arc<std::fs::File>> {
        let mut file = self.file.lock().unwrap();
        if let Some(f) = &*file {
            return Ok(f.clone());
        }
        let new = Arc::new(std::fs::File::open(&self.path)?);
        let (old, now) = (&self.about, new.metadata()?);
        // It may only have become longer.
        let same = now.len() > old.len() || now.len() == old.len() && now.modified().ok() == old.modified().ok();
        if !same || identity(&now) != identity(old) {
            return Err(io::Error::other("it was replaced in the meantime."));
        }
        *file = Some(new.clone());
        Ok(new)
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl Source for Disk {
    fn size(&self) -> u64 {
        self.about.len()
    }

    fn read(&self, at: u64, n: usize) -> io::Result<Cow<'_, [u8]>> {
        let mut out = spare::take(self.about.len().saturating_sub(at).min(n as u64) as usize);
        let n = self.read_to(at, &mut out)?;
        out.truncate(n);
        Ok(Cow::Owned(out))
    }

    fn read_to(&self, at: u64, out: &mut [u8]) -> io::Result<usize> {
        #[cfg(unix)]
        use std::os::unix::fs::FileExt;
        #[cfg(windows)]
        use std::os::windows::fs::FileExt;
        let file = self.file()?;
        let n = self.about.len().saturating_sub(at).min(out.len() as u64) as usize;
        let mut filled = 0;
        while filled < n {
            #[cfg(unix)]
            let more = file.read_at(&mut out[filled..n], at + filled as u64);
            #[cfg(windows)]
            let more = file.seek_read(&mut out[filled..n], at + filled as u64);
            match more {
                // It is shorter now.
                Ok(0) => break,
                Ok(n) => filled += n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
        Ok(filled)
    }

    fn rest(&self) {
        *self.file.lock().unwrap() = None;
    }
}

/// Opens a file, of which only the parts in use are in the memory.
#[cfg(not(target_arch = "wasm32"))]
pub fn open(path: &std::path::Path) -> io::Result<Box<dyn Source + Send>> {
    let mut file = std::fs::File::open(path)?;
    let about = file.metadata()?;
    if about.is_file() {
        let (path, file) = (path.to_owned(), Mutex::new(Some(Arc::new(file))));
        return Ok(Box::new(Disk { path, file, about }));
    }
    // Of a pipe, nothing can be read twice.
    let mut all = Vec::new();
    file.read_to_end(&mut all)?;
    Ok(Box::new(all))
}

// ---------------------------------------------------------------- parts of files

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Packing {
    Gzip,
    Deflate,
    Zstd,
}

#[derive(Clone)]
enum Root<'a> {
    File(&'a dyn Source),
    Own(Arc<dyn Source + Send + 'a>),
}

/// The bytes of a file, or of something in it that may be packed several times. They can be read as often as needed.
#[derive(Clone)]
pub struct Bytes<'a> {
    root: Root<'a>,
    from: u64,
    size: u64,
    /// The outermost one comes first.
    packed: Vec<Packing>,
    /// How many bytes are read at once.
    step: usize,
}

impl<'a> Bytes<'a> {
    pub fn new(file: &'a dyn Source) -> Self {
        Self { from: 0, size: file.size(), root: Root::File(file), packed: Vec::new(), step: STEP }
    }

    pub fn own(content: impl Source + Send + 'a) -> Self {
        Self { from: 0, size: content.size(), root: Root::Own(Arc::new(content)), packed: Vec::new(), step: STEP }
    }

    /// The same bytes, but fewer of them at once, for many streams at the same time.
    pub fn in_steps(mut self, step: usize) -> Self {
        self.step = step.clamp(1 << 12, STEP);
        self
    }

    pub fn step(&self) -> usize {
        self.step
    }

    /// Whether this is the file itself.
    pub fn is_file(&self) -> bool {
        matches!(self.root, Root::File(f) if self.packed.is_empty() && self.size == f.size())
    }

    pub fn is_packed(&self) -> bool {
        !self.packed.is_empty()
    }

    /// How many bytes there are, which may be packed.
    pub fn size(&self) -> u64 {
        self.size
    }

    /// What these bytes are packed with.
    pub fn unpacked(mut self, packing: Packing) -> Self {
        self.packed.push(packing);
        self
    }

    /// A part of bytes that are not packed.
    pub fn part(&self, at: u64, size: u64) -> Self {
        let at = at.min(self.size);
        Self { from: self.from + at, size: size.min(self.size - at), ..self.clone() }
    }

    /// Bytes that are not packed, or fewer than `n` at the end.
    pub fn read(&self, at: u64, n: usize) -> Result<Cow<'_, [u8]>, String> {
        let n = self.size.saturating_sub(at).min(n as u64) as usize;
        let read = match &self.root {
            Root::File(f) => f.read(self.from + at, n),
            Root::Own(o) => o.read(self.from + at, n),
        };
        read.map_err(unreadable)
    }

    /// The same, to where they belong. Returns how many there are.
    pub fn read_to(&self, at: u64, out: &mut [u8]) -> Result<usize, String> {
        let n = self.size.saturating_sub(at).min(out.len() as u64) as usize;
        let read = match &self.root {
            Root::File(f) => f.read_to(self.from + at, &mut out[..n]),
            Root::Own(o) => o.read_to(self.from + at, &mut out[..n]),
        };
        read.map_err(unreadable)
    }

    /// Exactly `n` bytes; none if the file ends before.
    pub fn exact(&self, at: u64, n: usize) -> Result<Option<Cow<'_, [u8]>>, String> {
        self.read(at, n).map(|b| (b.len() == n).then_some(b))
    }

    /// Everything from the start to the end.
    pub fn stream(&self) -> Stream<'a> {
        self.stream_from(0)
    }

    /// The same from a place on, which is one before unpacking.
    fn stream_from(&self, at: u64) -> Stream<'a> {
        let trouble = Arc::new(OnceLock::new());
        let plain = Plain { bytes: self.clone(), at, now: Cow::Borrowed(&[]), used: 0, trouble: trouble.clone() };
        let from = self.packed.iter().fold(Box::new(plain) as Box<dyn BufRead + Send + 'a>, |from, p| match p {
            Packing::Gzip => Box::new(Inflated::gzip(from)),
            Packing::Deflate => Box::new(Inflated::deflate(from)),
            Packing::Zstd => Box::new(BufReader::with_capacity(1 << 16, Frames::new(from))),
        });
        Stream { from, trouble, any: false, ended: false, cut_off: false }
    }

    /// The same without the first bytes.
    pub fn stream_at(&self, at: u64) -> Result<Stream<'a>, String> {
        if !self.is_packed() {
            return Ok(self.stream_from(at));
        }
        let mut stream = self.stream();
        stream.skip(at)?;
        Ok(stream)
    }

    /// The first bytes after unpacking.
    pub fn head(&self, n: usize) -> Result<Vec<u8>, String> {
        let mut out = Vec::new();
        self.stream().fill(&mut out, n)?;
        Ok(out)
    }

    /// All bytes after unpacking. `size` is how many are expected, if the file says so.
    pub fn whole(&self, size: Option<u64>, notes: &mut Vec<String>) -> Result<Vec<u8>, String> {
        let (mut out, mut stream) = (Vec::new(), self.stream());
        // A damaged file may expect anything.
        let likely = size.filter(|_| self.is_packed()).unwrap_or(self.size).min(self.size.saturating_mul(1100));
        out.try_reserve_exact(usize::try_from(likely).map_err(|_| TOO_LARGE)?).map_err(|_| TOO_LARGE)?;
        loop {
            if out.capacity() - out.len() < STEP {
                // Less than twice as much, for which there may still be enough room.
                out.try_reserve_exact(STEP.max(out.len() / 2)).map_err(|_| TOO_LARGE)?;
            }
            if stream.fill(&mut out, STEP)? == 0 {
                break;
            }
        }
        if stream.cut_off {
            notes.push(CUT_OFF.into());
        }
        Ok(out)
    }

    /// The same bytes, but so that every part of them can be read.
    pub fn anywhere(self, notes: &mut Vec<String>) -> Result<Self, String> {
        if self.is_packed() { self.whole(None, notes).map(Self::own) } else { Ok(self) }
    }
}

fn unreadable(e: io::Error) -> String {
    match e.kind() {
        io::ErrorKind::IsADirectory => "This is a folder.".into(),
        _ => format!("The file could not be read: {e}"),
    }
}

/// Reads what is not packed.
struct Plain<'a> {
    bytes: Bytes<'a>,
    at: u64,
    now: Cow<'a, [u8]>,
    used: usize,
    /// Why the file could not be read. What unpacks it would only tell that something went wrong.
    trouble: Arc<OnceLock<String>>,
}

impl Plain<'_> {
    /// How many bytes may still come, at most `n`.
    fn left(&self, n: usize) -> usize {
        self.bytes.size.saturating_sub(self.at).min(n as u64) as usize
    }

    fn fail(&self, e: io::Error) -> io::Error {
        let text = unreadable(e);
        let _ = self.trouble.set(text.clone());
        io::Error::other(text)
    }
}

impl BufRead for Plain<'_> {
    fn fill_buf(&mut self) -> io::Result<&[u8]> {
        if self.used == self.now.len() {
            let n = self.left(self.bytes.step);
            let from = self.bytes.from + self.at;
            let read = match &self.bytes.root {
                Root::File(f) => f.read(from, n),
                Root::Own(o) => o.read(from, n).map(|b| Cow::Owned(b.into_owned())),
            };
            self.now = read.map_err(|e| self.fail(e))?;
            (self.at, self.used) = (self.at + self.now.len() as u64, 0);
        }
        Ok(&self.now[self.used..])
    }

    fn consume(&mut self, n: usize) {
        self.used += n;
    }
}

impl Read for Plain<'_> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if self.used == self.now.len() && out.len() >= self.bytes.step {
            // Without a stop in between.
            let (n, from) = (self.left(self.bytes.step), self.bytes.from + self.at);
            let read = match &self.bytes.root {
                Root::File(f) => f.read_to(from, &mut out[..n]),
                Root::Own(o) => o.read_to(from, &mut out[..n]),
            };
            let n = read.map_err(|e| self.fail(e))?;
            self.at += n as u64;
            return Ok(n);
        }
        let now = self.fill_buf()?;
        let n = now.len().min(out.len());
        out[..n].copy_from_slice(&now[..n]);
        self.consume(n);
        Ok(n)
    }
}

/// Bytes one after the other, up to the end or to where they are damaged.
pub struct Stream<'a> {
    from: Box<dyn BufRead + Send + 'a>,
    trouble: Arc<OnceLock<String>>,
    any: bool,
    ended: bool,
    /// What was packed is damaged or incomplete.
    pub cut_off: bool,
}

impl Stream<'_> {
    /// Calls `next` for up to `n` bytes until there are none, and returns how many there were: fewer only at the end.
    fn pass(
        &mut self,
        n: u64,
        mut next: impl FnMut(&mut dyn BufRead, usize) -> io::Result<usize>,
    ) -> Result<u64, String> {
        let mut left = n;
        while left > 0 && !self.ended {
            match next(&mut *self.from, left.min(STEP as u64) as usize) {
                Ok(0) => self.ended = true,
                Ok(n) => (left, self.any) = (left - n as u64, true),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(_) => {
                    if let Some(text) = self.trouble.get() {
                        return Err(text.clone());
                    } else if !self.any {
                        return Err("The compressed data is damaged.".into());
                    }
                    (self.ended, self.cut_off) = (true, true);
                }
            }
        }
        Ok(n - left)
    }

    /// Appends up to `n` bytes, and returns how many there were: fewer only at the end.
    pub fn fill(&mut self, out: &mut Vec<u8>, n: usize) -> Result<usize, String> {
        let start = out.len();
        out.reserve(n.min(STEP));
        self.pass(n as u64, |from, n| {
            let before = out.len();
            out.resize(before + n, 0);
            let read = from.read(&mut out[before..]);
            out.truncate(before + *read.as_ref().unwrap_or(&0));
            read
        })?;
        Ok(out.len() - start)
    }

    pub fn skip(&mut self, n: u64) -> Result<(), String> {
        let next = |from: &mut dyn BufRead, n: usize| {
            let n = from.fill_buf()?.len().min(n);
            from.consume(n);
            Ok(n)
        };
        self.pass(n, next).map(|_| ())
    }
}

// ---------------------------------------------------------------- text

/// Text as UTF-8, or as a legacy encoding that has ASCII in common with it.
pub struct Text<'a> {
    stream: Stream<'a>,
    /// The first bytes, which told the encoding.
    first: Vec<u8>,
    /// With two bytes for each character: whether the high one comes first.
    wide: Option<bool>,
}

impl<'a> Text<'a> {
    pub fn new(bytes: &Bytes<'a>) -> Result<Self, String> {
        Self::at(bytes, 0)
    }

    /// The text from a byte on, as it is after decoding.
    pub fn at(bytes: &Bytes<'a>, at: u64) -> Result<Self, String> {
        let head = bytes.head(3)?;
        let (skip, wide) = match head[..] {
            [0xef, 0xbb, 0xbf] => (3, None),
            [0xff, 0xfe, ..] => (2, Some(false)),
            [0xfe, 0xff, ..] => (2, Some(true)),
            _ => (0, None),
        };
        let from = if wide.is_some() { 0 } else { at };
        let mut text = Self { stream: bytes.stream_at(skip + from)?, first: Vec::new(), wide };
        if wide.is_some() {
            let (mut left, mut passed) = (at, Vec::new());
            while left > 0 && text.fill(&mut passed, STEP)? > 0 {
                let n = left.min(passed.len() as u64);
                left -= n;
                if left == 0 {
                    text.first = passed.split_off(n as usize);
                }
                passed.clear();
            }
        }
        Ok(text)
    }

    pub fn is_wide(&self) -> bool {
        self.wide.is_some()
    }

    pub fn is_cut_off(&self) -> bool {
        self.stream.cut_off
    }

    /// Appends about `n` bytes, and returns how many: none only at the end.
    pub fn fill(&mut self, out: &mut Vec<u8>, n: usize) -> Result<usize, String> {
        if !self.first.is_empty() {
            out.append(&mut self.first);
            return Ok(1);
        }
        let Some(high_first) = self.wide else { return self.stream.fill(out, n) };
        let mut raw = Vec::with_capacity(n + 2);
        self.stream.fill(&mut raw, (n / 2 * 2).max(2))?;
        let unit = |c: &[u8; 2]| if high_first { u16::from_be_bytes(*c) } else { u16::from_le_bytes(*c) };
        // Half of a character belongs to the other one.
        if raw.last_chunk::<2>().is_some_and(|c| (0xd800..0xdc00).contains(&unit(c))) {
            self.stream.fill(&mut raw, 2)?;
        }
        let before = out.len();
        for c in char::decode_utf16(raw.as_chunks().0.iter().map(unit)) {
            out.extend_from_slice(c.unwrap_or('\u{fffd}').encode_utf8(&mut [0; 4]).as_bytes());
        }
        Ok(out.len() - before)
    }
}

/// How much text is in the memory at once. Tests go through all formats with less.
pub fn block() -> usize {
    #[cfg(test)]
    return tests::BLOCK.get();
    #[cfg(not(test))]
    return 1 << 25;
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use std::io::Write;

    thread_local! {
        pub static BLOCK: std::cell::Cell<usize> = const { std::cell::Cell::new(1 << 25) };
    }

    /// Runs `f` as if the memory were small.
    pub fn with_blocks<T>(size: usize, f: impl FnOnce() -> T) -> T {
        BLOCK.set(size);
        let out = f();
        BLOCK.set(1 << 25);
        out
    }

    fn gzip(b: &[u8]) -> Vec<u8> {
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        gz.write_all(b).unwrap();
        gz.finish().unwrap()
    }

    #[test]
    fn layers_are_unpacked_from_any_place() {
        let plain: Vec<u8> = (0..3_000_000u32).map(|i| (i.wrapping_mul(i) >> 7) as u8).collect();
        let packed = gzip(&gzip(&plain));
        let file = [&b"before"[..], &packed, b"after"].concat();
        let b = Bytes::new(&file).part(6, packed.len() as u64).unpacked(Packing::Gzip).unpacked(Packing::Gzip);
        assert!(!b.is_file() && b.head(3).unwrap() == plain[..3]);
        assert!(b.whole(None, &mut Vec::new()).unwrap() == plain);
        for at in [0, 5, 2_999_999, 4_000_000] {
            let mut out = Vec::new();
            b.stream_at(at).unwrap().fill(&mut out, 10).unwrap();
            assert_eq!(out, slice(&plain, at, 10));
        }
        let own = b.anywhere(&mut Vec::new()).unwrap();
        assert_eq!(*own.read(7, 4).unwrap(), plain[7..11]);
        assert!(own.exact(2_999_998, 4).unwrap().is_none());
    }

    #[test]
    fn damage_ends_a_stream() {
        let packed = gzip(&vec![7; 5_000_000]);
        let mut notes = Vec::new();
        let some = Bytes::new(&&packed[..packed.len() / 2]).unpacked(Packing::Gzip).whole(None, &mut notes).unwrap();
        assert!(some.len() > 100_000 && some.len() < 5_000_000 && notes == [CUT_OFF]);
        let none = Bytes::new(&&b"\x1f\x8bnothing"[..]).unpacked(Packing::Gzip).whole(None, &mut notes);
        assert!(none.unwrap_err().contains("damaged"));
    }

    #[test]
    fn a_file_that_cannot_be_read_is_not_damaged() {
        struct Gone;
        impl Source for Gone {
            fn size(&self) -> u64 {
                100
            }
            fn read(&self, _: u64, _: usize) -> io::Result<Cow<'_, [u8]>> {
                Err(io::Error::other("no such device"))
            }
        }
        let b = Bytes::new(&Gone).unpacked(Packing::Zstd);
        assert!(b.head(9).unwrap_err().contains("no such device"));
    }

    #[test]
    fn wide_text_in_pieces() {
        let text = "a😀bc€\n".repeat(5);
        let units = |f: fn(u16) -> [u8; 2]| text.encode_utf16().flat_map(f).collect::<Vec<_>>();
        let files = [
            [&[0xff, 0xfe][..], &units(u16::to_le_bytes)].concat(),
            [&[0xfe, 0xff][..], &units(u16::to_be_bytes)].concat(),
            [&[0xef, 0xbb, 0xbf][..], text.as_bytes()].concat(),
            text.clone().into_bytes(),
        ];
        for file in &files {
            for (at, step) in [(0, 2), (0, 5), (1, 4), (23, 1000)] {
                let (mut t, mut out) = (Text::at(&Bytes::new(file), at).unwrap(), Vec::new());
                while t.fill(&mut out, step).unwrap() > 0 {}
                assert_eq!(out, text.as_bytes()[at as usize..], "{at} {step}");
            }
        }
    }

    #[test]
    fn files_rest_between_reads() {
        use std::{fs, time::Duration};
        let path = std::env::temp_dir().join(format!("graph-dracula-rest-{}", std::process::id()));
        fs::write(&path, "abcdef").unwrap();
        let file = open(&path).unwrap();
        file.rest();
        assert_eq!((file.size(), &*file.read(2, 3).unwrap(), &*file.read(4, 9).unwrap()), (6, &b"cde"[..], &b"ef"[..]));
        // More of it does not matter.
        file.rest();
        io::Write::write_all(&mut fs::OpenOptions::new().append(true).open(&path).unwrap(), b"ghi").unwrap();
        assert_eq!((file.size(), &*file.read(4, 9).unwrap()), (6, &b"ef"[..]));
        // Another file with this name does. Clocks may be too coarse to tell them apart in a test.
        file.rest();
        let other = path.with_extension("new");
        fs::write(&other, "ghijkl").unwrap();
        let later = fs::metadata(&path).unwrap().modified().unwrap() + Duration::from_secs(9);
        fs::OpenOptions::new().write(true).open(&other).unwrap().set_modified(later).unwrap();
        fs::rename(&other, &path).unwrap();
        assert!(file.read(0, 1).is_err());
        fs::remove_file(&path).unwrap();
        assert!(file.read(0, 1).is_err());
    }
}
