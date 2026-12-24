//! Unpacks Zstandard data, as described in RFC 8878. It does without dictionaries, and does not compare checksums.

use super::unpack::{MOST, PAD, copy, repeat};
use crate::spare;
use std::io::{self, Read};

/// The most that a block can have after unpacking.
const BLOCK: usize = 1 << 17;
/// Copies from further back would need too much memory. Files that need this are not common.
const WINDOW: usize = 1 << 27;

fn damaged() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "The zstd data is damaged.")
}

// ---------------------------------------------------------------- bits

/// The eight bytes at a place, with zeros behind the end.
#[inline(always)]
fn word(data: &[u8], at: usize) -> u64 {
    match data.get(at..).and_then(|d| d.first_chunk()) {
        Some(b) => u64::from_le_bytes(*b),
        None => data.iter().skip(at).rev().fold(0, |v, b| v << 8 | *b as u64),
    }
}

/// Reads bits from the last one to the first one.
struct Back<'a> {
    data: &'a [u8],
    /// How many are left. Those that are missing are zeros, and make this negative.
    left: isize,
    /// The next ones, of which the first is the highest: at least 57 after `refill`, or all that are left.
    bits: u64,
}

impl<'a> Back<'a> {
    /// The last byte has a one after its last bit.
    fn new(data: &'a [u8]) -> Option<Self> {
        let last = data.last().filter(|b| **b > 0)?;
        let mut new = Self { data, left: (data.len() * 8) as isize - last.leading_zeros() as isize - 1, bits: 0 };
        new.refill();
        Some(new)
    }

    #[inline(always)]
    fn refill(&mut self) {
        let left = self.left.max(0) as usize;
        let from = left.div_ceil(8).saturating_sub(8);
        // Up to 64 of the word are for this.
        self.bits = if left == 0 { 0 } else { word(self.data, from) << (64 - (left - from * 8)) };
    }

    /// Up to 56 bits.
    #[inline(always)]
    fn take(&mut self, n: u8) -> u64 {
        let v = self.bits >> 1 >> (63 - (n & 63));
        self.bits <<= n & 63;
        self.left -= n as isize;
        v
    }
}

/// Reads bits from the first one to the last one.
struct Forth<'a> {
    data: &'a [u8],
    at: usize,
}

impl Forth<'_> {
    fn peek(&self, n: u32) -> u32 {
        (word(self.data, self.at / 8) >> (self.at % 8)) as u32 & ((1 << n) - 1)
    }

    fn take(&mut self, n: u32) -> u32 {
        let v = self.peek(n);
        self.at += n as usize;
        v
    }
}

// ---------------------------------------------------------------- tables

/// What a state stands for, and how the next one comes about.
#[derive(Clone, Copy, Default)]
struct Step {
    /// The least value, or a symbol.
    base: u32,
    next: u16,
    /// How many bits are added to `next`, and to `base`.
    bits: u8,
    more: u8,
}

/// The states for one kind of symbols.
struct States {
    steps: Box<[Step; 512]>,
    log: u8,
    known: bool,
}

impl Default for States {
    fn default() -> Self {
        Self { steps: Box::new([Step::default(); 512]), log: 0, known: false }
    }
}

/// How often each symbol comes up out of `1 << log`, or -1 for less than once. Also returns how many bytes this took.
fn shares(data: &[u8], most_log: u8, most: usize) -> Option<(Vec<i16>, u8, usize)> {
    let mut b = Forth { data, at: 0 };
    let log = b.take(4) as u8 + 5;
    let (mut left, mut out) = (1i32 << log, Vec::with_capacity(most));
    if log > most_log {
        return None;
    }
    while left > 0 {
        // Small numbers take one bit less if there is no need for all of them.
        let n = 32 - (left as u32 + 1).leading_zeros();
        let (half, short) = ((1 << (n - 1)) - 1, (1 << n) - 1 - (left as u32 + 1));
        let all = b.peek(n);
        let v = if all & half < short {
            b.at += n as usize - 1;
            all & half
        } else {
            b.at += n as usize;
            if all > half { all - short } else { all }
        };
        let share = v as i32 - 1;
        left -= share.abs();
        out.push(share as i16);
        if share == 0 {
            loop {
                let zeros = b.take(2);
                out.extend((0..zeros).map(|_| 0));
                if zeros < 3 {
                    break;
                }
            }
        }
        if out.len() > most || b.at > data.len() * 8 {
            return None;
        }
    }
    (left == 0).then_some((out, log, b.at.div_ceil(8)))
}

impl States {
    /// `of` tells the base and the further bits of a symbol.
    fn build(&mut self, shares: &[i16], log: u8, of: impl Fn(usize) -> (u32, u8)) {
        let size = 1usize << log;
        let (mut symbols, mut next) = ([0u8; 512], [0u16; 256]);
        let mut high = size;
        for (s, share) in shares.iter().enumerate() {
            next[s] = share.unsigned_abs();
            if *share == -1 {
                high -= 1;
                symbols[high] = s as u8;
            }
        }
        let mut at = 0;
        for (s, share) in shares.iter().enumerate() {
            for _ in 0..(*share).max(0) {
                symbols[at] = s as u8;
                loop {
                    at = (at + size / 2 + size / 8 + 3) & (size - 1);
                    if at < high || high == 0 {
                        break;
                    }
                }
            }
        }
        for (step, s) in self.steps.iter_mut().zip(symbols).take(size) {
            let state = &mut next[s as usize];
            let bits = log - state.ilog2() as u8;
            let (base, more) = of(s as usize);
            *step = Step { base, more, bits, next: (*state << bits) - size as u16 };
            *state += 1;
        }
        (self.log, self.known) = (log, true);
    }
}

/// What the symbols of a sequence stand for, and how many bits come with them.
const LITERALS: [(u32, u8); 36] = {
    let more = [1, 1, 1, 1, 2, 2, 3, 3, 4, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16];
    let (mut out, mut base, mut i) = ([(0, 0); 36], 0, 0);
    while i < 36 {
        let bits = if i < 16 { 0 } else { more[i - 16] };
        out[i] = (base, bits);
        base += 1 << bits;
        i += 1;
    }
    out
};
const MATCHES: [(u32, u8); 53] = {
    let more = [1, 1, 1, 1, 2, 2, 3, 3, 4, 4, 5, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16];
    let (mut out, mut base, mut i) = ([(0, 0); 53], 3, 0);
    while i < 53 {
        let bits = if i < 32 { 0 } else { more[i - 32] };
        out[i] = (base, bits);
        base += 1 << bits;
        i += 1;
    }
    out
};

const USUAL_LITERALS: [i16; 36] =
    [4, 3, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 1, 1, 1, 2, 2, 2, 2, 2, 2, 2, 2, 2, 3, 2, 1, 1, 1, 1, 1, -1, -1, -1, -1];
const USUAL_OFFSETS: [i16; 29] =
    [1, 1, 1, 1, 1, 1, 2, 2, 2, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, -1, -1, -1, -1, -1];
const USUAL_MATCHES: [i16; 53] = [
    1, 4, 3, 2, 2, 2, 2, 2, 2, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1,
    1, 1, 1, 1, 1, 1, 1, 1, -1, -1, -1, -1, -1, -1, -1,
];

/// The number of bits in a code, and what it stands for, by the next 11 bits.
struct Codes {
    codes: Box<[(u8, u8); 2048]>,
    known: bool,
}

impl Default for Codes {
    fn default() -> Self {
        Self { codes: Box::new([(0, 0); 2048]), known: false }
    }
}

impl Codes {
    /// Returns how many bytes the description took.
    fn read(&mut self, data: &[u8]) -> Option<usize> {
        let (first, data) = data.split_first()?;
        let n = *first as usize;
        let mut weights = Vec::with_capacity(256);
        let taken = if n >= 128 {
            let count = n - 127;
            let packed = data.get(..count.div_ceil(2))?;
            weights.extend(packed.iter().flat_map(|b| [b >> 4, b & 15]).take(count));
            packed.len()
        } else {
            let data = data.get(..n)?;
            let (shares, log, at) = shares(data, 6, 16)?;
            let mut states = States::default();
            states.build(&shares, log, |s| (s as u32, 0));
            let mut b = Back::new(data.get(at..)?)?;
            // Two states take turns. The last one has no bits left to go on.
            let (mut now, mut other) = (b.take(log) as usize, b.take(log) as usize);
            loop {
                b.refill();
                let step = states.steps[now % 512];
                weights.push(step.base as u8);
                now = step.next as usize + b.take(step.bits) as usize;
                if b.left < 0 {
                    weights.push(states.steps[other % 512].base as u8);
                    break;
                }
                if weights.len() > 255 {
                    return None;
                }
                (now, other) = (other, now);
            }
            n
        };
        // The last one is not written, as all of them fill the table.
        let size = |w: u8| (1usize << w) >> 1;
        if weights.len() > 255 || weights.iter().any(|w| *w > 11) {
            return None;
        }
        let sum: usize = weights.iter().map(|w| size(*w)).sum();
        if sum == 0 || sum >= 2048 {
            return None;
        }
        let bits = sum.ilog2() as u8 + 1;
        let rest = (1 << bits) - sum;
        if !rest.is_power_of_two() {
            return None;
        }
        weights.push(rest.ilog2() as u8 + 1);
        let mut at = 0;
        for w in 1..=bits {
            for (s, _) in weights.iter().enumerate().filter(|(_, v)| **v == w) {
                let n = size(w) << (11 - bits);
                self.codes.get_mut(at..at + n)?.fill((bits + 1 - w, s as u8));
                at += n;
            }
        }
        self.known = at == 2048;
        self.known.then_some(taken + 1)
    }

    /// The rest of a stream, one after the other.
    fn finish(&self, mut b: Back, out: &mut [u8]) -> Option<()> {
        for some in out.chunks_mut(5) {
            b.refill();
            for out in some {
                let (n, s) = self.codes[(b.bits >> 53) as usize];
                b.take(n);
                *out = s;
            }
        }
        (b.left == 0).then_some(())
    }

    fn one(&self, data: &[u8], out: &mut [u8]) -> Option<()> {
        self.finish(Back::new(data)?, out)
    }

    /// Four streams at the same time, since each code has to wait for the one before it.
    fn four(&self, data: &[u8], out: &mut [u8]) -> Option<()> {
        let (sizes, data) = data.split_at_checked(6)?;
        let size = |i: usize| u16::from_le_bytes([sizes[i * 2], sizes[i * 2 + 1]]) as usize;
        let (a, rest) = data.split_at_checked(size(0))?;
        let (b, rest) = rest.split_at_checked(size(1))?;
        let (c, d) = rest.split_at_checked(size(2))?;
        let streams = [a, b, c, d];
        let part = out.len().div_ceil(4);
        let mut parts = out.chunks_mut(part.max(1));
        let mut outs: [&mut [u8]; 4] = std::array::from_fn(|_| parts.next().unwrap_or_default());
        let mut done = 0;
        let mut left = [0isize; 4];
        for (s, left) in streams.iter().zip(&mut left) {
            *left = Back::new(s)?.left;
        }
        if streams.iter().all(|s| s.len() >= 8) {
            // Where the bits are from, and the next ones with a one behind them, which tells how many are gone.
            let mut at = streams.map(|s| s.len() - 8);
            let mut bits: [u64; 4] = std::array::from_fn(|i| {
                let gone = streams[i].len() as isize * 8 - left[i];
                (word(streams[i], at[i]) | 1) << gone
            });
            loop {
                // Five codes take up to seven bytes.
                let rounds = at.iter().map(|at| at / 7).min().unwrap_or(0);
                let rounds = rounds.min((outs[3].len().saturating_sub(done)) / 5);
                if rounds == 0 {
                    break;
                }
                for _ in 0..rounds {
                    let [Some(a), Some(b), Some(c), Some(d)] =
                        outs.each_mut().map(|o| o.get_mut(done..).and_then(|o| o.first_chunk_mut::<5>()))
                    else {
                        return None;
                    };
                    for i in 0..5 {
                        for (bits, out) in bits.iter_mut().zip([&mut a[i], &mut b[i], &mut c[i], &mut d[i]]) {
                            let (n, s) = self.codes[(*bits >> 53) as usize];
                            *bits <<= n & 63;
                            *out = s;
                        }
                    }
                    for i in 0..4 {
                        let gone = bits[i].trailing_zeros() as usize;
                        at[i] = at[i].wrapping_sub(gone / 8);
                        bits[i] = (word(streams[i], at[i]) | 1) << (gone % 8);
                    }
                    done += 5;
                }
            }
            for i in 0..4 {
                left[i] = (at[i] * 8 + 64) as isize - bits[i].trailing_zeros() as isize;
            }
        }
        for (i, out) in outs.into_iter().enumerate() {
            self.finish(Back { data: streams[i], left: left[i], bits: 0 }, out.get_mut(done..)?)?;
        }
        Some(())
    }
}

// ---------------------------------------------------------------- blocks

/// Unpacks frames, one block after the other.
#[derive(Default)]
struct Unpacker {
    /// How far back a copy can be from.
    window: usize,
    checksum: bool,
    /// The size of the frame, if it tells.
    expected: usize,
    /// What was unpacked, with room behind it, and how much there is.
    out: Vec<u8>,
    size: usize,
    /// Where this frame starts in it.
    start: usize,
    literals: States,
    offsets: States,
    matches: States,
    codes: Codes,
    /// The last three distances.
    last: [usize; 3],
    /// The literals of a block, with room behind them.
    text: Vec<u8>,
    block: Vec<u8>,
}

/// The states for the next sequences. Returns how many bytes tell them.
fn states<const N: usize>(
    states: &mut States,
    mode: u8,
    data: &[u8],
    most_log: u8,
    usual: (&[i16; N], u8),
    of: impl Fn(usize) -> (u32, u8),
    most: usize,
) -> Option<usize> {
    match mode {
        0 => {
            states.build(usual.0, usual.1, of);
            Some(0)
        }
        1 => {
            let symbol = *data.first()? as usize;
            let (base, more) = (symbol < most).then(|| of(symbol))?;
            states.steps[0] = Step { base, more, ..Default::default() };
            (states.log, states.known) = (0, true);
            Some(1)
        }
        2 => {
            let (shares, log, n) = shares(data, most_log, most)?;
            states.build(&shares, log, of);
            Some(n)
        }
        // The same as before, if there were any.
        _ => states.known.then_some(0),
    }
}

impl Unpacker {
    /// Reads the header of a frame after its first four bytes.
    fn open(&mut self, from: &mut impl Read) -> io::Result<()> {
        let mut some = |n: usize| {
            let mut b = [0; 8];
            from.read_exact(&mut b[..n]).map(|()| u64::from_le_bytes(b))
        };
        let about = some(1)? as usize;
        let single = about >> 5 & 1 == 1;
        let window = if single { 0 } else { some(1)? };
        let dictionary = some([0, 1, 2, 4][about & 3])?;
        let size = some([single as usize, 2, 4, 8][about >> 6])? + if about >> 6 == 1 { 256 } else { 0 };
        if dictionary != 0 || about >> 3 & 1 == 1 {
            return Err(io::Error::new(io::ErrorKind::Unsupported, "The zstd data needs something else."));
        }
        let base = 1u64 << (10 + (window >> 3));
        let window = if single { size } else { base + base / 8 * (window & 7) };
        self.window = usize::try_from(window).ok().filter(|w| *w <= WINDOW).ok_or_else(damaged)?;
        self.checksum = about >> 2 & 1 == 1;
        (self.start, self.last) = (self.size, [1, 4, 8]);
        self.codes.known = false;
        for s in [&mut self.literals, &mut self.offsets, &mut self.matches] {
            s.known = false;
        }
        self.expected = usize::try_from(size).unwrap_or(0);
        Ok(())
    }

    /// Unpacks the next block of a frame. Returns whether that was the last one.
    fn next(&mut self, from: &mut impl Read) -> io::Result<bool> {
        let mut head = [0; 4];
        from.read_exact(&mut head[..3])?;
        let head = u32::from_le_bytes(head);
        let (last, kind, n) = (head & 1 == 1, head >> 1 & 3, (head >> 3) as usize);
        if n > BLOCK || kind == 3 {
            return Err(damaged());
        }
        if self.out.len() < self.size + BLOCK + PAD {
            self.out.resize((self.out.len() * 2).max(self.size + BLOCK + PAD), 0);
        }
        let to = self.size;
        match kind {
            0 => {
                from.read_exact(&mut self.out[to..to + n])?;
                self.size += n;
            }
            1 => {
                let mut b = [0];
                from.read_exact(&mut b)?;
                self.out[to..to + n].fill(b[0]);
                self.size += n;
            }
            _ => {
                let mut block = std::mem::take(&mut self.block);
                block.resize(n, 0);
                from.read_exact(&mut block)?;
                self.unpack(&block).ok_or_else(damaged)?;
                self.block = block;
            }
        }
        if last && self.checksum {
            from.read_exact(&mut [0; 4])?;
        }
        Ok(last)
    }

    fn unpack(&mut self, data: &[u8]) -> Option<()> {
        let rest = self.read_literals(data)?;
        let text = self.text.len() - PAD;
        let (first, rest) = rest.split_first()?;
        let (count, rest) = match *first as usize {
            n @ 0..128 => (n, rest),
            n @ 128..255 => ((n - 128) << 8 | *rest.first()? as usize, &rest[1..]),
            _ => (0x7f00 + u16::from_le_bytes(*rest.first_chunk()?) as usize, &rest[2..]),
        };
        let mut done = 0;
        if count > 0 {
            let (modes, mut rest) = rest.split_first()?;
            let literal = |s: usize| LITERALS[s];
            let n = states(&mut self.literals, modes >> 6, rest, 9, (&USUAL_LITERALS, 6), literal, 36)?;
            rest = rest.get(n..)?;
            let offset = |s: usize| (1 << s, s as u8);
            let n = states(&mut self.offsets, modes >> 4 & 3, rest, 8, (&USUAL_OFFSETS, 5), offset, 32)?;
            rest = rest.get(n..)?;
            let matches = |s: usize| MATCHES[s];
            let n = states(&mut self.matches, modes >> 2 & 3, rest, 9, (&USUAL_MATCHES, 6), matches, 53)?;
            done = self.sequences(rest.get(n..)?, count)?;
        }
        // What is left comes after the last copy.
        let left = self.text.get(done..text)?;
        self.out.get_mut(self.size..self.size + left.len())?.copy_from_slice(left);
        self.size += left.len();
        Some(())
    }

    /// Returns what comes after them.
    fn read_literals<'d>(&mut self, data: &'d [u8]) -> Option<&'d [u8]> {
        let head = word(data, 0);
        // Up to 18 bits from a place on.
        let part = |from: u32, bits: u32| (head >> from) as usize & ((1 << bits) - 1);
        let (kind, form) = (part(0, 2), part(2, 2));
        if kind < 2 {
            let (at, n) = match form {
                0 | 2 => (1, part(3, 5)),
                1 => (2, part(4, 12)),
                _ => (3, part(4, 20)),
            };
            if n > BLOCK {
                return None;
            }
            let data = data.get(at..)?;
            self.text.clear();
            let taken = if kind == 0 {
                self.text.extend_from_slice(data.get(..n)?);
                n
            } else {
                self.text.resize(n, *data.first()?);
                1
            };
            self.text.resize(n + PAD, 0);
            return Some(&data[taken..]);
        }
        let (at, bits) = [(3, 10), (3, 10), (4, 14), (5, 18)][form];
        let (n, packed) = (part(4, bits), part(4 + bits, bits));
        if n > BLOCK {
            return None;
        }
        let (mut packed, rest) = data.get(at..)?.split_at_checked(packed)?;
        if kind == 2 {
            packed = &packed[self.codes.read(packed)?..];
        } else if !self.codes.known {
            return None;
        }
        // All of it is written.
        self.text.resize(n + PAD, 0);
        let out = &mut self.text[..n];
        if form == 0 {
            self.codes.one(packed, out)?
        } else {
            self.codes.four(packed, out)?
        }
        Some(rest)
    }

    /// Writes `count` pieces of new text, each followed by a copy. Returns how much of the text was used.
    fn sequences(&mut self, data: &[u8], count: usize) -> Option<usize> {
        let mut b = Back::new(data)?;
        let [literals, offsets, matches] = [&self.literals, &self.offsets, &self.matches].map(|s| &*s.steps);
        let mut state = [&self.literals, &self.offsets, &self.matches].map(|s| b.take(s.log) as usize);
        let [mut last, mut second, mut third] = self.last;
        let (mut size, mut done) = (self.size, 0);
        let (most, text) = (size + BLOCK, self.text.len() - PAD);
        if self.out.len() < most + PAD {
            return None;
        }
        let (to, from) = (self.out.as_mut_ptr(), self.text.as_ptr());
        for left in (0..count).rev() {
            let (l, o, m) = (literals[state[0] % 512], offsets[state[1] % 512], matches[state[2] % 512]);
            b.refill();
            let offset = o.base as usize + b.take(o.more) as usize;
            let copied = m.base as usize + b.take(m.more) as usize;
            // Up to 47 bits are gone, and up to 42 have yet to come.
            if l.more + m.more + o.more > 30 {
                b.refill();
            }
            let new = l.base as usize + b.take(l.more) as usize;
            if left > 0 {
                state[0] = l.next as usize + b.take(l.bits) as usize;
                state[2] = m.next as usize + b.take(m.bits) as usize;
                state[1] = o.next as usize + b.take(o.bits) as usize;
            }
            let back = if offset > 3 {
                (third, second, last) = (second, last, offset - 3);
                last
            } else {
                // One of the last three again. Without new text, it would be the one just used, so it is another one.
                let which = offset + (new == 0) as usize;
                let back = match which {
                    1 => last,
                    2 => second,
                    3 => third,
                    _ => last.wrapping_sub(1),
                };
                if which > 2 {
                    third = second;
                }
                if which > 1 {
                    (second, last) = (last, back);
                }
                back
            };
            if new > text - done || new + copied > most - size || back == 0 || back > size + new - self.start {
                return None;
            }
            // Both have `PAD` bytes more than what was just compared.
            unsafe {
                copy(from.add(done), to.add(size), new);
                repeat(to.add(size + new), back, copied);
            }
            done += new;
            size += new + copied;
        }
        (self.size, self.last) = (size, [last, second, third]);
        (b.left == 0).then_some(done)
    }
}

/// The frames of a zstd file, one after the other.
pub struct Frames<R: Read> {
    from: R,
    unpacker: Unpacker,
    /// How much was passed on.
    passed: usize,
    inside: bool,
}

impl<R: Read> Frames<R> {
    pub fn new(from: R) -> Self {
        Self { from, unpacker: Unpacker::default(), passed: 0, inside: false }
    }

    /// Passes over frames with something else than data. False at the end.
    fn open(&mut self) -> io::Result<bool> {
        loop {
            let (mut magic, mut n) = ([0; 4], 0);
            while n < 4 {
                match self.from.read(&mut magic[n..])? {
                    0 => return Ok(false),
                    more => n += more,
                }
            }
            match u32::from_le_bytes(magic) {
                0xfd2f_b528 => {
                    self.unpacker.open(&mut self.from)?;
                    return Ok(true);
                }
                magic if magic >> 4 == 0x0184_d2a5 => {
                    let mut size = [0; 4];
                    self.from.read_exact(&mut size)?;
                    io::copy(&mut self.from.by_ref().take(u32::from_le_bytes(size) as u64), &mut io::sink())?;
                }
                _ => return Err(damaged()),
            }
        }
    }

    /// Unpacks more. False at the end.
    fn more(&mut self) -> io::Result<bool> {
        self.inside = self.inside || self.open()?;
        if self.inside {
            self.inside = !self.unpacker.next(&mut self.from)?;
            return Ok(true);
        }
        Ok(false)
    }
}

impl<R: Read> Read for Frames<R> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        while self.passed == self.unpacker.size {
            // Copies refer to what is in the window. It moves to the start now and then.
            let u = &mut self.unpacker;
            let keep = if self.inside { u.window.min(u.size - u.start) } else { 0 };
            if u.size - keep >= keep.max(1 << 20) {
                u.out.copy_within(u.size - keep..u.size, 0);
                (u.start, u.size, self.passed) = (0, keep, keep);
            }
            if out.is_empty() || !self.more()? {
                return Ok(0);
            }
        }
        let now = &self.unpacker.out[self.passed..self.unpacker.size];
        let n = now.len().min(out.len());
        out[..n].copy_from_slice(&now[..n]);
        self.passed += n;
        Ok(n)
    }
}

/// Unpacks data that must be complete.
pub fn block(data: &[u8]) -> Option<Vec<u8>> {
    let mut frames = Frames::new(data);
    if !frames.open().ok()? {
        return Some(Vec::new());
    }
    frames.inside = true;
    // A damaged file may expect anything.
    let size = frames.unpacker.expected.min(data.len().saturating_mul(MOST));
    frames.unpacker.out = spare::take(size + BLOCK + PAD);
    while frames.more().ok()? {}
    let Unpacker { mut out, size, .. } = frames.unpacker;
    out.truncate(size);
    Some(out)
}
