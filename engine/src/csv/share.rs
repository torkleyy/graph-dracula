//! Lets several programs without common memory read a text file together, such as the workers of the web version.
//!
//! The first one begins to load the file, finds out what is in its columns, and stops with a `Plan`. With this, each of
//! them can read blocks of the file on its own. Then the first one starts again, and takes over what they found instead of
//! reading it.

use super::*;
use crate::{cut::Cut, pack, parcel::Pack, source::Source};
use std::cell::RefCell;

/// How much text a block has. The smaller they are, the better the work is spread.
fn size() -> u64 {
    block() as u64 / 8
}

/// What others need to know to read a block.
#[derive(Clone)]
pub struct Plan {
    format: Format,
    kinds: Vec<Kind>,
    /// Where the blocks begin and end in the file.
    from: u64,
    end: u64,
    /// The rows that come before them.
    pub rows: usize,
}

pack!(Plan { format, kinds, from, end, rows });

enum State {
    /// Nobody helps.
    Alone,
    /// Others could help with a large file.
    Offered,
    Planned(Plan, Samples),
    /// What they found, one block after the other.
    Found(Samples, Box<dyn Iterator<Item = Vec<u8>>>),
}

thread_local! {
    static STATE: RefCell<State> = const { RefCell::new(State::Alone) };
}

/// The next file may be shared. If it is worth it, loading fails, and there is a plan.
pub fn offer() {
    STATE.set(State::Offered);
}

/// The plan for the file that was not loaded, and what `found` needs. Without that, it is read as a whole the next time.
pub fn plan() -> Option<(Plan, Samples)> {
    match STATE.replace(State::Alone) {
        State::Planned(plan, samples) => Some((plan, samples)),
        _ => None,
    }
}

/// Has to come before the file is loaded again.
pub fn found(samples: Samples, blocks: impl Iterator<Item = Vec<u8>> + 'static) {
    STATE.set(State::Found(samples, Box::new(blocks)));
}

/// How much text of a file to read at once.
pub(super) fn step(bytes: &Bytes) -> usize {
    let is_large = bytes.is_file() && bytes.size() >= 3 * size();
    let shared = is_large && STATE.with_borrow(|s| !matches!(s, State::Alone));
    if shared { size() as usize } else { block() }
}

/// Makes a plan for the blocks after the first one, which is an error, or takes over what others have found in them.
/// False if they cannot help. `plain` tells whether the text is in the file as it is.
pub(super) fn join_in(rows: &mut Rows, l: &Layout, bytes: &Bytes, plain: bool) -> Result<bool, String> {
    match STATE.replace(State::Alone) {
        State::Found(samples, blocks) => {
            rows.samples = Some(samples);
            rows.rest = Some(Box::new(Others(blocks)));
            return Ok(true);
        }
        State::Offered if plain => {}
        _ => return Ok(false),
    }
    let Some(first) = rows.first.as_ref().filter(|f| is_regular(&f.text, &l.format)) else { return Ok(false) };
    // A mark at the start of the file is no text.
    let skipped = if bytes.head(3)? == b"\xef\xbb\xbf" { 3 } else { 0 };
    let Some(samples) = samples(bytes, skipped, rows.start as u64, l)? else { return Ok(false) };
    let plan = Plan {
        format: l.format.clone(),
        kinds: (0..l.names.len()).map(|c| samples.kind(c, l)).collect(),
        from: skipped + first.text.len() as u64,
        end: bytes.size(),
        rows: count(&first.text[rows.start..], *b"\n")[0],
    };
    STATE.set(State::Planned(plan, samples));
    Err("Others have to read this file first.".into())
}

/// Takes the samples that one program would take on its way through the whole file, since they decide what is in a
/// column. The text starts after some `skipped` bytes, and its rows `start` bytes later. None if it has no rows to
/// divide it.
fn samples(bytes: &Bytes, skipped: u64, start: u64, l: &Layout) -> Result<Option<Samples>, String> {
    let mut all = Samples::new(l.names.len());
    let (mut from, mut at, mut before, mut windows) = (skipped, skipped, start, FIRST_WINDOWS);
    while from < bytes.size() {
        // These are the blocks of `FileBlocks`, or end some rows later if a line break there is in a quoted cell.
        at += block() as u64 + (at == from) as u64;
        let end = if at > bytes.size() { Some(bytes.size()) } else { last_break(bytes, from, at)? };
        let Some(end) = end else { return Ok(None) };
        let body = (from + before).min(end);
        let n = end - body;
        for w in 0..windows as u64 {
            let at_end = all.take_from(bytes, body + n / windows as u64 * w, end, w == 0, &l.format)?;
            if n < 1 << 16 && w == 0 && at_end {
                break;
            }
        }
        (from, before, windows) = (end, 0, WINDOWS);
    }
    Ok(Some(all))
}

/// Where the last line ends that does so in a part of the file.
fn last_break(bytes: &Bytes, from: u64, mut to: u64) -> Result<Option<u64>, String> {
    while to > from {
        let start = to.saturating_sub(1 << 16).max(from);
        let part = bytes.read(start, (to - start) as usize)?;
        if let Some(i) = part.iter().rposition(|c| *c == b'\n') {
            return Ok(Some(start + i as u64 + 1));
        }
        to = start;
    }
    Ok(None)
}

impl Samples {
    /// Adds the rows from a place in the file on, or from the next line on. Returns whether these are all up to the end.
    fn take_from(&mut self, bytes: &Bytes, at: u64, end: u64, here: bool, format: &Format) -> Result<bool, String> {
        let mut n = 1 << 16;
        loop {
            let text = bytes.read(at, (end - at).min(n) as usize)?;
            let start = if here { 0 } else { next_line(&text, 0) };
            let mut some = Self::new(self.0.len());
            let stop = some.take_rows(&text, start, format);
            // The last row may go on after what was read.
            let is_cut = || stop >= text.len() || !count(&text[start..stop], *b"\"")[0].is_multiple_of(2);
            let is_all = text.len() as u64 >= end - at || text.is_empty();
            if is_all || !is_cut() {
                self.0.iter_mut().zip(&mut some.0).for_each(|(all, some)| all.append(some));
                return Ok(is_all && stop >= text.len());
            }
            n *= 8;
        }
    }
}

/// Whether all quotes in some rows are around whole cells, and the last one is closed. If that is so from the start of
/// the file on, it is certain for each line break whether a row ends there.
fn is_regular(text: &[u8], format: &Format) -> bool {
    if format.lines {
        // Every line is a row.
        return true;
    }
    let ends = |i: usize| text.get(i).is_none_or(|c| *c == format.delimiter || *c == b'\n');
    let (mut open, mut second) = (None, usize::MAX);
    for at in (0..text.len()).step_by(64) {
        let [mut quotes] = marks(&near(text, at), *b"\"");
        while quotes != 0 {
            let i = at + quotes.trailing_zeros() as usize;
            quotes &= quotes - 1;
            match open {
                None if i == 0 || ends(i - 1) => open = Some(i),
                None => return false,
                Some(_) if i == second => {}
                // Two of them are a quote in the cell.
                Some(_) if text.get(i + 1) == Some(&b'"') => second = i + 1,
                Some(start) => {
                    let after = i + 1 + (text[i + 1..].starts_with(b"\r\n") as usize);
                    if !ends(after) || i - start > LONGEST {
                        return false;
                    }
                    open = None;
                }
            }
        }
    }
    open.is_none()
}

/// What others have found.
struct Others(Box<dyn Iterator<Item = Vec<u8>>>);

impl Blocks for Others {
    fn next(&mut self) -> Result<Option<Block>, String> {
        Ok(self.0.next().map(|found| Block { found: Some(found), ..Default::default() }))
    }
}

/// The text of a block, which are whole rows.
pub struct Rest {
    text: Vec<u8>,
    /// How many line breaks it has, which is nearly always the number of its rows.
    pub lines: usize,
}

impl Plan {
    pub fn blocks(&self) -> usize {
        (self.end - self.from).div_ceil(size()) as usize
    }

    /// Reads the text of a block. None if it cannot be read on its own, since only what comes before tells whether its
    /// line breaks are in quoted cells.
    pub fn read(&self, file: &dyn Source, number: usize) -> Option<Rest> {
        let at = self.from + number as u64 * size();
        let (start, end) = (self.row_from(file, at)?, self.row_from(file, at + size())?);
        let mut text = Vec::new();
        text.try_reserve_exact((end - start) as usize).ok()?;
        while text.len() < (end - start) as usize {
            let at = start + text.len() as u64;
            match file.read(at, (end - at) as usize).ok()? {
                part if part.is_empty() => return None,
                part => text.extend_from_slice(&part),
            }
        }
        let [lines] = count(&text, *b"\n");
        is_regular(&text, &self.format).then_some(Rest { text, lines })
    }

    /// Where the first row starts that does so at this place or later.
    fn row_from(&self, file: &dyn Source, at: u64) -> Option<u64> {
        if at <= self.from {
            return Some(self.from);
        }
        let mut at = at - 1;
        while at < self.end {
            let part = file.read(at, (self.end - at).min(1 << 14) as usize).ok()?;
            if let Some(i) = part.iter().position(|c| *c == b'\n') {
                return Some(at + i as u64 + 1);
            }
            at += part.len().max(1) as u64;
        }
        Some(self.end)
    }

    /// Reads the cells of a block, of which `row` is the first row.
    pub fn parse(&self, rest: &Rest, row: usize) -> Vec<u8> {
        let part = Part { data: &rest.text, line: 0, lines: rest.lines };
        let mut out = Vec::new();
        for b in parse_chunk(&part, &self.format, &self.kinds, &vec![row; self.kinds.len()]) {
            b.put(&mut out);
        }
        out
    }
}

/// The cells in a block, for each column.
pub(super) fn cells<'a>(found: &'a [u8], kinds: &[Kind], decimal: u8) -> Vec<Buffer<'a>> {
    let mut rest = Cut(found);
    kinds.iter().map_while(|k| Buffer::get(*k, decimal, &mut rest)).collect()
}

impl<'a> Buffer<'a> {
    fn put(&self, out: &mut Vec<u8>) {
        match self {
            Self::Skip => {}
            Self::Number { v, bad, filled, large, .. } => {
                v.put(out);
                ((*bad, *filled), *large).put(out);
            }
            Self::Time { v, bad, .. } => {
                v.put(out);
                bad.put(out);
            }
            Self::Text { v, words, .. } => {
                v.put(out);
                words.len().put(out);
                for w in words {
                    w.len().put(out);
                    out.extend_from_slice(w);
                }
            }
        }
    }

    fn get(kind: Kind, decimal: u8, from: &mut Cut<'a>) -> Option<Self> {
        Some(match kind {
            Kind::Skip => Self::Skip,
            Kind::Number => {
                let (v, ((bad, filled), large)) = Pack::get(from)?;
                Self::Number { v, decimal, bad, filled, large }
            }
            Kind::Time(stamp, _) => Self::Time { v: Pack::get(from)?, like: Like::new(stamp), bad: Pack::get(from)? },
            Kind::Text => {
                let (v, n) = (Pack::get(from)?, usize::get(from)?);
                let mut word = || {
                    let n = usize::get(from)?;
                    from.take(n)
                };
                let words = (0..n).map(|_| word()).collect::<Option<_>>()?;
                Self::Text { v, words, map: Dictionary::default(), last: (b"", NO_TEXT) }
            }
        })
    }
}

impl Pack for Kind {
    fn put(&self, out: &mut Vec<u8>) {
        match self {
            Kind::Skip => out.push(0),
            Kind::Number => out.push(1),
            Kind::Text => out.push(2),
            Kind::Time(stamp, offset) => {
                out.push(3);
                stamp.put(out);
                offset.put(out);
            }
        }
    }

    fn get(from: &mut Cut) -> Option<Self> {
        Some(match from.u8()? {
            0 => Kind::Skip,
            1 => Kind::Number,
            2 => Kind::Text,
            _ => Kind::Time(Pack::get(from)?, Pack::get(from)?),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::source::tests::BLOCK;

    /// Loads a text like several workers do, and tells whether they could.
    fn together(text: &[u8]) -> (Result<Table, String>, bool) {
        offer();
        let alone = load(text, &Overrides::default());
        let Some((plan, samples)) = plan() else { return (alone, false) };
        assert!(alone.is_err());
        let (mut sent, mut row) = (Vec::new(), plan.rows);
        plan.put(&mut sent);
        let plan = Plan::get(&mut Cut(&sent)).unwrap();
        let blocks = (0..plan.blocks()).map(|n| {
            let rest = plan.read(&text, n)?;
            let found = plan.parse(&rest, row);
            row += rest.lines;
            Some(found)
        });
        let blocks = blocks.collect::<Option<Vec<_>>>();
        let shared = blocks.is_some();
        if let Some(blocks) = blocks {
            found(samples, blocks.into_iter());
        }
        (load(text, &Overrides::default()), shared)
    }

    fn all(t: &Table) -> Vec<String> {
        let of = |c: &Column| match &c.data {
            Data::Empty => "empty".into(),
            Data::Prose => "prose".into(),
            Data::Number(v) => format!("{:?}", v.iter().map(f64::to_bits).collect::<Vec<_>>()),
            Data::Time { ns, .. } => format!("{ns:?}"),
            Data::Text { codes, labels } => {
                let label = |c: f64| labels.get(c as usize).filter(|_| !c.is_nan()).cloned();
                format!("{:?}", codes.iter().map(label).collect::<Vec<_>>())
            }
        };
        t.columns
            .iter()
            .map(|c| format!("{} {:?} {} {} {:?} {}", c.name, c.unit, c.decimals, c.bad, c.exact, of(c)))
            .collect()
    }

    #[test]
    fn together_is_the_same_as_alone() {
        let before = BLOCK.replace(1 << 14);
        let row = |i: usize, end: &str, quote: &str| {
            let (time, word) = (format!("2025-06-14 {:02}:{:02}:{:02}", i / 3600, i / 60 % 60, i % 60), i * i % 7);
            let gap = if i.is_multiple_of(11) { String::new() } else { format!("{}.{:02}", i % 97, i * 7 % 100) };
            let large = 9_007_199_254_740_993 + i;
            // Only the later rows tell that this is text.
            let late = if i < 3000 { i.to_string() } else { format!("no {}", i % 9) };
            format!("{time},{gap},{quote}word {word}{quote},{large},{},{late}{end}", if i == 700 { "off" } else { "5" })
        };
        for (mark, end, quote) in [("", "\n", ""), ("\u{feff}", "\r\n", "\""), ("", "\n", "\"")] {
            for n in [3, 100, 1500, 4096, 6001] {
                let rows: String = (0..n).map(|i| row(i, end, quote)).collect();
                let text = format!("{mark}time,value [V],word,id,mostly,late{end}{rows}");
                for text in [&text[..], text.trim_end()] {
                    let alone = load(text.as_bytes(), &Overrides::default()).unwrap();
                    let (table, shared) = together(text.as_bytes());
                    let table = table.unwrap();
                    assert_eq!((table.rows, shared), (alone.rows, n > 100), "{n}");
                    assert!(all(&table) == all(&alone), "{n} {quote}");
                }
            }
        }
        BLOCK.set(before);
    }

    /// What one program samples on its way through a text.
    fn samples_alone(text: &[u8]) -> Samples {
        let (encoding, plain, cut_off) = (Cell::new(""), Cell::new(false), Cell::new(false));
        let open = || {
            let text = Text::new(&Bytes::new(&text))?;
            let (rest, step, encoding, plain, cut_off) = (Vec::new(), block(), &encoding, &plain, &cut_off);
            Ok(Box::new(FileBlocks { text, rest, step, lines: false, old: None, encoding, plain, cut_off })
                as Box<dyn Blocks>)
        };
        let (mut rows, l) = begin(&open, &Overrides::default()).unwrap();
        let (mut samples, mut windows) = (Samples::new(l.names.len()), FIRST_WINDOWS);
        let mut take = |body: Body, _| {
            samples.take(body, &l.format, windows);
            windows = WINDOWS;
        };
        rows.pass(&mut take).unwrap();
        samples
    }

    #[test]
    fn samples_are_the_same() {
        let before = BLOCK.replace(1 << 17);
        for (head, end) in
            [("a;b;c\n", "\n"), ("\u{feff}sep=;\r\na;b;c\r\n", "\r\n"), ("# Device\n\na;b;c\n[s];[V];\n", "\n")]
        {
            for n in [4000, 9000, 9001, 30_000] {
                let rows: String = (0..n).map(|i| format!("{i};{};\"x{}\"{end}", i * i % 1009, i % 13)).collect();
                let text = format!("{head}{rows}");
                for text in [&text[..], text.trim_end()] {
                    offer();
                    assert!(load(text.as_bytes(), &Overrides::default()).is_err());
                    let (_, samples) = plan().unwrap();
                    assert!(samples.0[0].len() > 1000);
                    assert!(samples.0 == samples_alone(text.as_bytes()).0, "{n} {head}");
                }
            }
        }
        BLOCK.set(before);
    }

    /// What comes late in a file decides how all of it is read.
    #[test]
    fn late_surprises_are_seen_together() {
        let before = BLOCK.replace(1 << 16);
        let n = 5000;
        let date = |i: usize| format!("02/{:02}/2025 {:02}:{:02}:00", 8 + i / 1440, i / 60 % 24, i % 60);
        let digits = |i: usize| if i < n / 2 { format!("{}.5", i % 9) } else { format!("{}.125", i % 9) };
        let filled = |i: usize| if i < n * 2 / 3 { String::new() } else { date(i) };
        let rows: String = (0..n).map(|i| format!("{},{},{}\n", date(i), digits(i), filled(i))).collect();
        let text = format!("time,value,finished at\n{rows}");
        let alone = load(text.as_bytes(), &Overrides::default()).unwrap();
        let (table, shared) = together(text.as_bytes());
        let table = table.unwrap();
        assert!(shared && all(&table) == all(&alone));
        assert_eq!(table.columns[1].decimals, 3);
        assert!(matches!(table.columns[2].data, Data::Time { .. }));
        BLOCK.set(before);
    }

    #[test]
    fn odd_quotes_are_noticed() {
        let format = Format { delimiter: b',', decimal: b'.', header: true, encoding: "", lines: false };
        let long = "x".repeat(70);
        for (text, good) in [
            ("1,2\n3,4\n", true),
            ("\"a\",\"b,\nc\"\r\n\"\",\"\"\"d\"\"\"\n", true),
            (&format!("{long},\"{long}\"\"\n{long}\",5\n"), true),
            ("24\" screen,2\n", false),
            ("\"24\" screen\",2\n", false),
            ("1,\"never closed\n2,3\n", false),
            // The end of a cell that began before.
            ("by hand\",2\n1,\"checked\n", false),
            (&format!("{long},\"{long}\"{long}\n"), false),
        ] {
            assert_eq!(is_regular(text.as_bytes(), &format), good, "{text}");
        }
        assert!(is_regular(b"24\" screen,2\n", &Format { lines: true, ..format }));
    }

    #[test]
    fn some_files_are_not_shared() {
        let before = BLOCK.replace(1 << 14);
        let rows = |cell: &str| (0..2000).map(|i| format!("{i},{cell},{}\n", i % 5)).collect::<String>();
        // Line breaks in cells, half of a quote, lines that end like on old computers, and two bytes for each character.
        let wide: Vec<u8> = "\u{feff}a,b\n1,2\n".repeat(3000).encode_utf16().flat_map(u16::to_le_bytes).collect();
        let old = rows("x").replace('\n', "\r");
        for (text, may) in [(rows("\"a\nb\"").into_bytes(), true), (old.into_bytes(), false), (wide, false)] {
            let alone = load(&text, &Overrides::default()).unwrap();
            let (table, shared) = together(&text);
            assert!(may || !shared);
            assert!(all(&table.unwrap()) == all(&alone));
        }
        BLOCK.set(before);
    }
}
