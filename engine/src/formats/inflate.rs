//! Unpacks deflate, as in ZIP archives, and gzip.
//!
//! Follows <https://www.rfc-editor.org/rfc/rfc1951>. The order of steps is that of libdeflate, and so is the idea to look
//! up two symbols at once. Together they are more than twice as fast as zlib.

use super::unpack::{PAD, copy, repeat};
use std::io::{self, BufRead, Read};

/// How many bits of a code the first table for literals and lengths looks at, and the one for distances. A code that is
/// longer goes on in a second table.
const BITS: u32 = 12;
const FAR_BITS: u32 = 8;

// The entries of these tables. The lowest eight bits say how many bits to skip, which are the code and the extra bits
// behind it. The next four are the length of the code, or that of the index of a second table. The upper half is one or
// two literals, or a length less 3 and perhaps the literal before it, or a distance, or the place of the second table.
const LITERAL: u32 = 1 << 12;
/// Two literals, or a literal and a length.
const PAIR: u32 = 1 << 13;
/// The end, or a second table, or a code that does not exist.
const SPECIAL: u32 = 1 << 14;
const SECOND: u32 = SPECIAL | 1 << 15;
const END: u32 = SPECIAL | PAIR;

/// A length, less 3, and the number of its extra bits.
const LENGTHS: [(u16, u8); 29] = steps::<29>(0, 4);
const FAR: [(u16, u8); 30] = steps::<30>(1, 2);

/// `same` codes in a row have the same number of extra bits, which starts with none for the first two rows.
const fn steps<const N: usize>(least: u16, same: usize) -> [(u16, u8); N] {
    let mut all = [(0, 0); N];
    let (mut i, mut next) = (0, least);
    while i < N {
        let extra = (i / same).saturating_sub(1) as u8;
        all[i] = (next, extra);
        next += 1 << extra;
        i += 1;
    }
    if least == 0 {
        // The longest one has a code of its own.
        all[N - 1] = (255, 0);
    }
    all
}

fn literal_or_length(symbol: usize) -> u32 {
    match symbol {
        0..256 => LITERAL | (symbol as u32) << 16,
        256 => END,
        257..286 => (LENGTHS[symbol - 257].0 as u32) << 16 | LENGTHS[symbol - 257].1 as u32,
        _ => SPECIAL,
    }
}

fn distance(symbol: usize) -> u32 {
    FAR.get(symbol).map_or(SPECIAL, |(least, extra)| (*least as u32) << 16 | *extra as u32)
}

/// Fills a table from the lengths of all codes, of which 0 means that there is none. None if they don't fit together.
fn build(table: &mut [u32], bits: u32, lengths: &[u8], of: fn(usize) -> u32) -> Option<()> {
    let mut counts = [0usize; 16];
    lengths.iter().for_each(|n| counts[*n as usize] += 1);
    let used = lengths.len() - counts[0];
    let entry = |symbol: usize, length: u32| of(symbol) + (length << 8 | length);
    if used <= 1 {
        // The only case in which some codes may be missing.
        table[..1 << bits].fill(SPECIAL | 1);
        if used == 1 {
            let symbol = lengths.iter().position(|n| *n > 0)?;
            if lengths[symbol] != 1 {
                return None;
            }
            table[..1 << bits].iter_mut().step_by(2).for_each(|e| *e = entry(symbol, 1));
        }
        return Some(());
    }
    // All codes together have to use up all there are.
    if (1..16).map(|n| counts[n] << (15 - n)).sum::<usize>() != 1 << 15 {
        return None;
    }
    let mut places = [0; 16];
    (1..15).for_each(|n| places[n + 1] = places[n] + counts[n]);
    let mut sorted = [0u16; 288];
    for (symbol, n) in lengths.iter().enumerate().filter(|(_, n)| **n > 0) {
        sorted[places[*n as usize]] = symbol as u16;
        places[*n as usize] += 1;
    }

    // Codes start with their highest bit but are read from the lowest one, so this is the code backwards.
    let mut code = 0usize;
    let (mut length, mut left) = (1, counts[1]);
    // The part of the table that is ready. It repeats for each further bit.
    let mut ready = 2;
    // The second table that is being filled, and the codes that lead to it.
    let (mut second, mut prefix) = (0..1usize << bits, usize::MAX);
    for symbol in &sorted[..used] {
        while left == 0 {
            length += 1;
            left = counts[length as usize];
            if length <= bits {
                table.copy_within(0..ready, ready);
                ready *= 2;
            }
        }
        left -= 1;
        if length <= bits {
            table[code] = entry(*symbol as usize, length);
        } else {
            let start = code & ((1 << bits) - 1);
            if start != prefix {
                // As many bits as the codes that start this way need.
                let (mut more, mut room) = (length - bits, left + 1);
                while room < 1 << more {
                    more += 1;
                    room = room * 2 + counts[(bits + more) as usize];
                }
                (second, prefix) = (second.end..second.end + (1 << more), start);
                table[start] = SECOND | (second.start as u32) << 16 | more << 8 | bits;
            }
            let places = table.get_mut(second.clone())?;
            let one = entry(*symbol as usize, length - bits);
            places[code >> bits..].iter_mut().step_by(1 << (length - bits)).for_each(|e| *e = one);
        }
        // Adds one to the code, whose lowest bit is at the top.
        let zeros = !code & ((1 << length) - 1);
        if zeros > 0 {
            let bit = 1 << zeros.ilog2();
            code = code & (bit - 1) | bit;
        }
    }
    while ready < 1 << bits {
        table.copy_within(0..ready, ready);
        ready *= 2;
    }
    Some(())
}

/// Joins literals with what comes next, where both fit in an entry.
fn pair(table: &mut [u32; 1 << BITS]) {
    // What comes next is at a lower index, whose entry is still a single one then.
    for i in (0..table.len()).rev() {
        let (a, length) = (table[i], table[i] & 0xff);
        let b = table[i >> (length & 31)];
        // Bits that are not there are zero, but don't matter if the code ends before them.
        if a & LITERAL > 0 && b & SPECIAL == 0 && length + (b >> 8 & 15) <= BITS {
            let two =
                if b & LITERAL > 0 { a & 0xff0000 | (b & 0xff0000) << 8 } else { b & 0xff0000 | (a & 0xff0000) << 8 };
            table[i] = PAIR + two + (b & 0xffff) + (length << 8 | length);
        }
    }
}

enum Block {
    /// Between two blocks.
    Head,
    /// So many bytes that are not packed.
    Plain(usize),
    Codes,
}

/// Why unpacking stopped.
enum Stop {
    /// There is no more room.
    Full,
    Ended,
    /// The rest of the file is missing.
    Cut,
    Damaged,
}

/// Bytes that are read ahead.
const INPUT: usize = 1 << 16;
/// The most that the head of a block needs.
const HEAD: usize = 600;
/// What one round of the loop may write.
const ROOM: usize = 5 + 258 + PAD;

struct Unpacker<R> {
    from: R,
    /// Followed by some zeros.
    input: Vec<u8>,
    at: usize,
    end: usize,
    all_read: bool,
    /// Why there is no more, unless the file ends there.
    trouble: Option<io::Error>,
    /// The next bits, and how many there are.
    word: u64,
    count: u32,
    block: Block,
    is_last: bool,
    codes: Box<[u32; 8192]>,
    far: Box<[u32; 512]>,
    /// The tables are those that are always the same.
    fixed: bool,
}

fn word(data: &[u8], at: usize) -> u64 {
    data.get(at..).and_then(|d| d.first_chunk()).map_or(0, |b| u64::from_le_bytes(*b))
}

/// The lowest `n` bits.
#[inline(always)]
fn low(word: u64, n: u32) -> u64 {
    word & !(!0 << (n & 63))
}

impl<R: Read> Unpacker<R> {
    fn new(from: R) -> Self {
        let (codes, far) = (Box::new([0; 8192]), Box::new([0; 512]));
        let (input, block) = (vec![0; INPUT + 32], Block::Head);
        let (at, end, word, count) = (0, 0, 0, 0);
        let (all_read, trouble, is_last, fixed) = (false, None, false, false);
        Self { from, input, at, end, all_read, trouble, word, count, block, is_last, codes, far, fixed }
    }

    /// Reads on until there are at least `n` bytes, or all.
    fn more(&mut self, n: usize) {
        if self.end.saturating_sub(self.at) >= n || self.all_read {
            return;
        }
        // The bytes that are in `word` may be needed again.
        let from = self.at.saturating_sub(8);
        self.input.copy_within(from..self.end, 0);
        (self.at, self.end) = (self.at - from, self.end - from);
        while self.end < self.at + n && !self.all_read {
            match self.from.read(&mut self.input[self.end..INPUT]) {
                Ok(0) => self.all_read = true,
                Ok(n) => self.end += n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => (self.all_read, self.trouble) = (true, Some(e)),
            }
        }
        self.input[self.end..self.end + 32].fill(0);
    }

    /// Whether more bits were used than there are.
    fn beyond(&self) -> bool {
        self.at * 8 > self.end * 8 + self.count as usize
    }

    fn take(&mut self, n: u32) -> usize {
        if self.count < n {
            self.word |= word(&self.input, self.at) << self.count;
            self.at += (63 - self.count as usize) >> 3;
            self.count |= 56;
        }
        let bits = low(self.word, n);
        self.word >>= n;
        self.count -= n;
        bits as usize
    }

    /// Goes back to the start of a byte.
    fn align(&mut self) {
        self.at -= self.count as usize / 8;
        (self.word, self.count) = (0, 0);
    }

    /// Reads the bytes between two streams.
    fn bytes<const N: usize>(&mut self) -> Option<[u8; N]> {
        self.more(N);
        let some = self.input[self.at..self.end].first_chunk().copied()?;
        self.at += N;
        Some(some)
    }

    /// Starts with the next stream.
    fn restart(&mut self) {
        (self.block, self.is_last) = (Block::Head, false);
    }

    /// Reads the head of a block.
    fn head(&mut self) -> Option<()> {
        self.is_last = self.take(1) == 1;
        match self.take(2) {
            0 => {
                self.align();
                let [a, b, c, d] = word(&self.input, self.at).to_le_bytes()[..4].try_into().ok()?;
                self.at += 4;
                let n = u16::from_le_bytes([a, b]);
                if n != !u16::from_le_bytes([c, d]) {
                    return None;
                }
                self.block = Block::Plain(n as usize);
            }
            1 => {
                if !self.fixed {
                    let mut lengths = [8; 288];
                    lengths[144..256].fill(9);
                    lengths[256..280].fill(7);
                    build(&mut self.codes[..], BITS, &lengths, literal_or_length)?;
                    self.pair();
                    build(&mut self.far[..], FAR_BITS, &[5; 32], distance)?;
                    self.fixed = true;
                }
                self.block = Block::Codes;
            }
            2 => {
                let (near, far, n) = (self.take(5) + 257, self.take(5) + 1, self.take(4) + 4);
                if near > 286 || far > 30 {
                    return None;
                }
                let mut lengths = [0; 19];
                const ORDER: [usize; 19] = [16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15];
                ORDER[..n].iter().for_each(|i| lengths[*i] = self.take(3) as u8);
                if lengths.iter().filter(|n| **n > 0).count() < 2 {
                    return None;
                }
                let mut table = [0; 128];
                build(&mut table, 7, &lengths, |symbol| (symbol as u32) << 16)?;
                let mut all = [0; 286 + 30 + 138];
                let mut i = 0;
                while i < near + far {
                    // The longest code and its extra bits.
                    if self.count < 14 {
                        self.word |= word(&self.input, self.at) << self.count;
                        self.at += (63 - self.count as usize) >> 3;
                        self.count |= 56;
                    }
                    let entry = table[low(self.word, 7) as usize];
                    self.take(entry & 0xff);
                    let (value, n) = match entry >> 16 {
                        value @ 0..16 => (value as u8, 1),
                        16 => (*all.get(i.wrapping_sub(1))?, 3 + self.take(2)),
                        17 => (0, 3 + self.take(3)),
                        _ => (0, 11 + self.take(7)),
                    };
                    all[i..i + n].fill(value);
                    i += n;
                }
                // Without a code for the end, there would be none.
                if i != near + far || all[256] == 0 {
                    return None;
                }
                self.fixed = false;
                build(&mut self.codes[..], BITS, &all[..near], literal_or_length)?;
                self.pair();
                build(&mut self.far[..], FAR_BITS, &all[near..near + far], distance)?;
                self.block = Block::Codes;
            }
            _ => return None,
        }
        Some(())
    }

    fn pair(&mut self) {
        if let Some(first) = self.codes.first_chunk_mut() {
            pair(first);
        }
    }

    /// Goes on from `n` in `out`, until less than `ROOM` is left there. The stream started at `start`, or before it.
    fn unpack(&mut self, out: &mut [u8], n: &mut usize, start: usize) -> Stop {
        loop {
            let room = out.len().saturating_sub(*n + ROOM);
            match self.block {
                Block::Head if self.is_last => {
                    self.align();
                    return Stop::Ended;
                }
                Block::Head => {
                    self.more(HEAD);
                    let good = self.head().is_some();
                    if self.beyond() {
                        return Stop::Cut;
                    }
                    if !good {
                        return Stop::Damaged;
                    }
                }
                Block::Plain(0) => self.block = Block::Head,
                _ if room == 0 => return Stop::Full,
                Block::Plain(left) => {
                    self.more(1);
                    let some = left.min(room).min(self.end - self.at);
                    if some == 0 {
                        return Stop::Cut;
                    }
                    out[*n..*n + some].copy_from_slice(&self.input[self.at..self.at + some]);
                    (*n, self.at, self.block) = (*n + some, self.at + some, Block::Plain(left - some));
                }
                Block::Codes => {
                    self.more(32);
                    let stop = if self.at + 24 <= self.end {
                        self.codes::<false>(out, n, start)
                    } else {
                        self.codes::<true>(out, n, start)
                    };
                    match stop {
                        Some(Stop::Ended) => self.block = Block::Head,
                        Some(stop) => return stop,
                        None => {}
                    }
                }
            }
        }
    }

    /// Goes on while there is enough input and room. `LAST` only does one step, and looks whether there was enough input.
    ///
    /// Each code has to wait for the one before it, which tells where it starts. So the next one is looked up as early as
    /// possible, even before more bits are read. A function of its own has enough registers for this.
    #[inline(never)]
    fn codes<const LAST: bool>(&mut self, out: &mut [u8], end: &mut usize, start: usize) -> Option<Stop> {
        let (codes, far) = (&*self.codes, &*self.far);
        let (most_in, most_out) = (self.end.wrapping_sub(24), out.len().checked_sub(ROOM)?);
        let (input, to) = (self.input.as_ptr(), out.as_mut_ptr());
        let (mut at, mut word, mut count, mut n) = (self.at, self.word, self.count, *end);
        // At least 56 bits then. Only the lowest eight bits of `count` count, since `skip` takes away a whole entry.
        macro_rules! refill {
            () => {
                // SAFETY: 24 bytes were left at the start of this step, which reads up to three times and moves on by up
                // to 7 bytes in between. The last steps have 32 bytes of zeros behind the end, and stop once `at` is 8
                // bytes there.
                word |= u64::from_le(unsafe { input.add(at).cast::<u64>().read_unaligned() }).wrapping_shl(count);
                at += ((count ^ 63) >> 3 & 7) as usize;
                count |= 56;
            };
        }
        macro_rules! skip {
            ($entry:expr) => {
                word = word.wrapping_shr($entry);
                count = count.wrapping_sub($entry);
            };
        }
        macro_rules! put {
            ($entry:expr) => {
                // SAFETY: a step begins with `ROOM` bytes, and this happens up to three times in it.
                unsafe { to.add(n).cast::<[u8; 2]>().write((($entry >> 16) as u16).to_le_bytes()) };
                n += 1 + ($entry & PAIR != 0) as usize;
            };
        }
        let first = |word: u64| codes[low(word, BITS) as usize];
        // The bits behind a code and before what comes next.
        let extra = |word: u64, entry: u32| (low(word, entry) >> (entry >> 8 & 15)) as usize;
        refill!();
        let mut next = first(word);
        let stop = loop {
            if !LAST && (at > most_in || n > most_out) {
                break None;
            }
            let mut e = next;
            if e & LITERAL > 0 {
                put!(e);
                skip!(e);
                if LAST {
                    break None;
                }
                e = first(word);
                if e & LITERAL > 0 {
                    put!(e);
                    skip!(e);
                    e = first(word);
                    if e & LITERAL > 0 {
                        put!(e);
                        skip!(e);
                        next = first(word);
                        refill!();
                        continue;
                    }
                }
            }
            // Those took up to 24 bits, and a length takes up to 20. So 12 are left, which are enough for the next index.
            if e & SPECIAL > 0 {
                if e & SECOND == SECOND {
                    skip!(e & 0xff);
                    e = codes[((e >> 16) as usize + low(word, e >> 8 & 15) as usize) & 8191];
                }
                if e & LITERAL > 0 {
                    put!(e);
                    skip!(e);
                    next = first(word);
                    refill!();
                    if LAST {
                        break None;
                    }
                    continue;
                }
                if e & SPECIAL > 0 {
                    skip!(e);
                    break Some(if e & END == END { Stop::Ended } else { Stop::Damaged });
                }
            }
            // The literal before it, or something that is overwritten.
            // SAFETY: as in `put`.
            unsafe { *to.add(n) = (e >> 24) as u8 };
            n += (e & PAIR != 0) as usize;
            let length = 3 + (e >> 16 & 0xff) as usize + extra(word, e);
            skip!(e);
            let mut e = far[low(word, FAR_BITS) as usize];
            // A distance takes up to 28 bits, and the next index 12.
            if (count as u8) < 40 {
                refill!();
            }
            if e & SPECIAL > 0 {
                if e & SECOND == SECOND {
                    skip!(e & 0xff);
                    e = far[((e >> 16) as usize + low(word, e >> 8 & 15) as usize) & 511];
                }
                if e & SPECIAL > 0 {
                    skip!(e);
                    break Some(Stop::Damaged);
                }
            }
            let back = (e >> 16) as usize + extra(word, e);
            skip!(e);
            if back > n - start {
                break Some(Stop::Damaged);
            }
            next = first(word);
            refill!();
            // SAFETY: there are `back` bytes, at least one, and `ROOM` is for the longest one and `PAD`.
            unsafe {
                let (from, to) = (to.add(n - back), to.add(n));
                if back < 16 {
                    repeat(to, back, length);
                } else {
                    // Most are shorter, and how much shorter would be hard to predict.
                    copy(from, to, 32);
                    if length > 32 {
                        copy(from.add(32), to.add(32), length - 32);
                    }
                }
            };
            n += length;
            if LAST {
                break None;
            }
        };
        count &= 0xff;
        (self.at, self.word, self.count) = (at, word, count);
        if LAST && self.beyond() {
            return Some(Stop::Cut);
        }
        *end = n;
        stop
    }
}

/// Goes on with the checksum of gzip.
#[cfg(not(all(target_arch = "aarch64", target_feature = "crc")))]
use zlib_rs::crc32::crc32 as checksum;

/// Goes on with the checksum of gzip.
#[cfg(all(target_arch = "aarch64", target_feature = "crc"))]
fn checksum(sum: u32, data: &[u8]) -> u32 {
    use std::arch::aarch64::{__crc32b, __crc32d};

    /// Three parts at once, since the processor has a step for each of them under way. A part is this many words.
    const PART: usize = 512;
    /// What the bytes of a checksum become after that many words of zeros.
    static LATER: [[u32; 256]; 4] = {
        let mut bits = [0; 32];
        let mut i = 0;
        while i < 32 {
            let (mut sum, mut n) = (1u32 << i, PART * 64);
            while n > 0 {
                sum = (sum >> 1) ^ ((sum & 1) * 0xedb88320);
                n -= 1;
            }
            bits[i] = sum;
            i += 1;
        }
        let mut all = [[0; 256]; 4];
        let mut i = 0;
        while i < 4 * 256 * 8 {
            let (byte, value, bit) = (i / 2048, i / 8 % 256, i % 8);
            if value >> bit & 1 == 1 {
                all[byte][value] ^= bits[byte * 8 + bit];
            }
            i += 1;
        }
        all
    };
    let later = |sum: u32| (0..4).fold(0, |all, i| all ^ LATER[i][(sum >> (8 * i)) as usize & 255]);
    // SAFETY: the processor has these instructions.
    let word = |sum, b: &[u8; 8]| unsafe { __crc32d(sum, u64::from_le_bytes(*b)) };

    let mut sum = !sum;
    let (words, rest) = data.as_chunks::<8>();
    let (threes, words) = words.as_chunks::<{ 3 * PART }>();
    for three in threes {
        let (a, bc) = three.split_at(PART);
        let (b, c) = bc.split_at(PART);
        let mut sums = [sum, 0, 0];
        for ((a, b), c) in a.iter().zip(b).zip(c) {
            sums = [word(sums[0], a), word(sums[1], b), word(sums[2], c)];
        }
        sum = later(later(sums[0]) ^ sums[1]) ^ sums[2];
    }
    sum = words.iter().fold(sum, word);
    // SAFETY: as above.
    !rest.iter().fold(sum, |sum, b| unsafe { __crc32b(sum, *b) })
}

enum Place {
    /// Before a part of a gzip file.
    Head,
    Body,
    Ended,
    Damaged,
}

/// Matches reach so far back.
const WINDOW: usize = 1 << 15;

/// Passes on all bytes before something that is damaged, and only then an error.
pub struct Inflated<R> {
    from: Unpacker<R>,
    place: Place,
    /// For gzip: the checksum and the size of the current part.
    sum: Option<(u32, u32)>,
    /// What is unpacked, of which `given..n` was not passed on yet. The current part started at `start`, or before.
    out: Vec<u8>,
    given: usize,
    n: usize,
    start: usize,
}

impl<R: Read> Inflated<R> {
    pub fn deflate(from: R) -> Self {
        Self { from: Unpacker::new(from), place: Place::Body, sum: None, out: Vec::new(), given: 0, n: 0, start: 0 }
    }

    pub fn gzip(from: R) -> Self {
        Self { place: Place::Head, sum: Some((0, 0)), ..Self::deflate(from) }
    }

    /// Passes over what comes before the packed bytes of a gzip file.
    fn head(&mut self) -> Option<()> {
        let [a, b, method, flags, ..] = self.from.bytes::<10>()?;
        if (a, b, method) != (0x1f, 0x8b, 8) || flags & 0xe0 != 0 {
            return None;
        }
        if flags & 4 > 0 {
            let n = u16::from_le_bytes(self.from.bytes()?);
            for _ in 0..n {
                self.from.bytes::<1>()?;
            }
        }
        // The name of the file and a comment.
        for _ in 0..(flags >> 3 & 1) + (flags >> 4 & 1) {
            while self.from.bytes()? != [0] {}
        }
        if flags & 2 > 0 {
            self.from.bytes::<2>()?;
        }
        Some(())
    }

    /// Unpacks more to `out`, which has room for `ROOM` bytes and one more.
    fn step(&mut self, out: &mut [u8]) -> io::Result<()> {
        let before = self.n;
        while self.n == before {
            match self.place {
                Place::Head => {
                    let good = self.head().is_some();
                    self.from.restart();
                    (self.sum, self.start) = (Some((0, 0)), self.n);
                    self.place = if good { Place::Body } else { Place::Damaged };
                }
                Place::Body => {
                    let stop = self.from.unpack(out, &mut self.n, self.start);
                    if let Some((sum, size)) = &mut self.sum {
                        *sum = checksum(*sum, &out[before..self.n]);
                        *size = size.wrapping_add((self.n - before) as u32);
                    }
                    match stop {
                        Stop::Full => {}
                        Stop::Ended => self.place = self.end().unwrap_or(Place::Damaged),
                        // An archive tells the size, but gzip has something behind each part.
                        Stop::Cut if self.sum.is_none() && self.from.trouble.is_none() => self.place = Place::Ended,
                        Stop::Cut | Stop::Damaged => self.place = Place::Damaged,
                    }
                }
                Place::Ended => return Ok(()),
                Place::Damaged => return Err(self.from.trouble.take().unwrap_or_else(damaged)),
            }
        }
        Ok(())
    }

    /// What comes after a part.
    fn end(&mut self) -> Option<Place> {
        let Some((sum, size)) = self.sum else { return Some(Place::Ended) };
        let [a, b, c, d, rest @ ..] = self.from.bytes::<8>()?;
        if (sum, size) != (u32::from_le_bytes([a, b, c, d]), u32::from_le_bytes(rest)) {
            return None;
        }
        self.from.more(1);
        Some(if self.from.at >= self.from.end { Place::Ended } else { Place::Head })
    }

    /// Unpacks everything at once. `size` is how much there probably is.
    pub fn all(mut self, size: usize) -> io::Result<Vec<u8>> {
        let mut out = crate::spare::take(size + ROOM + 1);
        loop {
            let before = self.n;
            self.step(&mut out)?;
            if self.n == before {
                out.truncate(self.n);
                return Ok(out);
            }
            if out.len() - self.n <= ROOM {
                out.resize(out.len() * 2, 0);
            }
        }
    }
}

fn damaged() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "damaged")
}

impl<R: Read> BufRead for Inflated<R> {
    fn fill_buf(&mut self) -> io::Result<&[u8]> {
        if self.given == self.n {
            let mut out = std::mem::take(&mut self.out);
            if out.is_empty() {
                out = vec![0; WINDOW * 4];
            } else if out.len() - self.n < WINDOW {
                let from = self.n - WINDOW;
                out.copy_within(from..self.n, 0);
                (self.n, self.start) = (WINDOW, self.start.saturating_sub(from));
            }
            self.given = self.n;
            let done = self.step(&mut out);
            self.out = out;
            done?;
        }
        Ok(&self.out[self.given..self.n])
    }

    fn consume(&mut self, n: usize) {
        self.given += n;
    }
}

impl<R: Read> Read for Inflated<R> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        let some = self.fill_buf()?;
        let n = some.len().min(out.len());
        out[..n].copy_from_slice(&some[..n]);
        self.consume(n);
        Ok(n)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::{Compression, GzBuilder, write::DeflateEncoder};
    use std::io::Write;

    fn text() -> Vec<u8> {
        (0..30_000).flat_map(|i| format!("{},{}\n", i, i * i % 977).into_bytes()).collect()
    }

    /// What there is before an error, and whether there was one.
    fn read(mut from: impl Read) -> (Vec<u8>, bool) {
        let (mut out, mut part) = (Vec::new(), vec![0; 100_000]);
        loop {
            match from.read(&mut part) {
                Ok(0) => return (out, true),
                Ok(n) => out.extend_from_slice(&part[..n]),
                Err(_) => return (out, false),
            }
        }
    }

    #[test]
    fn gzip_in_parts() {
        let part = |extra: bool| {
            let head = GzBuilder::new().filename("a.csv").comment("no");
            let head = if extra { head.extra(vec![7; 300]) } else { head };
            let mut w = head.write(Vec::new(), Compression::fast());
            w.write_all(&text()).unwrap();
            w.finish().unwrap()
        };
        let data = [part(true), part(false)].concat();
        assert!(read(Inflated::gzip(&data[..])) == (text().repeat(2), true));
        // With another sum, and with something else behind it.
        let mut wrong = part(false);
        let n = wrong.len();
        wrong[n - 6] ^= 1;
        assert!(read(Inflated::gzip(&wrong[..])) == (text(), false));
        assert!(read(Inflated::gzip(&[&part(false)[..], b"more"].concat()[..])) == (text(), false));
        assert!(read(Inflated::gzip(&b"no gzip file"[..])) == (vec![], false));
    }

    /// Gives some bytes at a time, and only errors after the last.
    struct Unplugged<'a>(&'a [u8]);

    impl Read for Unplugged<'_> {
        fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
            match self.0.read(&mut out[..777])? {
                0 => Err(io::Error::other("unplugged")),
                n => Ok(n),
            }
        }
    }

    #[test]
    fn keeps_what_comes_before_an_error() {
        let mut w = GzBuilder::new().write(Vec::new(), Compression::default());
        w.write_all(&text()).unwrap();
        let data = w.finish().unwrap();
        for n in [1, 700, 20_000, data.len() - 9, data.len() - 2] {
            let (some, good) = read(Inflated::gzip(Unplugged(&data[..n])));
            assert!(!good && text().starts_with(&some) && some.len() + 1200 > n, "{n}: {}", some.len());
        }
        assert!(read(Inflated::gzip(Unplugged(&data))).0 == text());
    }

    #[test]
    fn keeps_what_comes_before_damage() {
        let mut w = DeflateEncoder::new(Vec::new(), Compression::default());
        w.write_all(&text()).unwrap();
        let mut data = w.finish().unwrap();
        assert!(read(Inflated::deflate(&data[..])) == (text(), true));
        let (some, good) = read(Inflated::deflate(&data[..data.len() / 2]));
        assert!(good && some.len() > text().len() / 3 && text().starts_with(&some));
        let half = data.len() / 2;
        data[half..half + 40].fill(0xff);
        let (some, good) = read(Inflated::deflate(&data[..]));
        assert!(!good && some[..text().len() / 3] == text()[..text().len() / 3]);
    }
}
