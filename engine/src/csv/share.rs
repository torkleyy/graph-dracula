//! Lets several programs without common memory read a text file together, such as the workers of the web version.
//!
//! The first one begins to load the file, finds out what is in its columns, and stops with a `Plan`. With this, each of
//! them can read blocks of the file on its own. Then the first one starts again, and takes over what they found instead of
//! reading it.

use super::*;
use crate::{cut::Cut, pack, parcel::Pack, source::Source};
use std::cell::RefCell;

/// How many blocks there are for one that is not shared. The smaller they are, the better the work is spread.
const PARTS: usize = 8;

/// How much text a block has.
fn size() -> u64 {
    (block() / PARTS) as u64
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
    Planned(Plan),
    /// What they found, one block after the other.
    Found(Box<dyn Iterator<Item = Vec<u8>>>),
}

thread_local! {
    static STATE: RefCell<State> = const { RefCell::new(State::Alone) };
}

/// The next file may be shared. If it is worth it, loading fails, and there is a plan.
pub fn offer() {
    STATE.set(State::Offered);
}

/// The plan for the file that was not loaded. Without the blocks, it will be read as a whole the next time.
pub fn plan() -> Option<Plan> {
    match STATE.replace(State::Alone) {
        State::Planned(plan) => Some(plan),
        _ => None,
    }
}

/// Has to come before the file is loaded again.
pub fn found(blocks: impl Iterator<Item = Vec<u8>> + 'static) {
    STATE.set(State::Found(Box::new(blocks)));
}

/// How much text of a file to read at once.
pub(super) fn step(bytes: &Bytes) -> usize {
    let shared = STATE.with_borrow(|s| !matches!(s, State::Alone)) && is_large(bytes);
    if shared { size() as usize } else { block() }
}

fn is_large(bytes: &Bytes) -> bool {
    bytes.is_file() && bytes.size() >= 3 * size()
}

/// Makes a plan for the blocks after the first one, or takes over what others have found in them. `plain` tells whether
/// the text is in the file as it is.
pub(super) fn join_in(rows: &mut Rows, l: &Layout, bytes: &Bytes, plain: bool) -> Result<(), String> {
    if !is_large(bytes) {
        return Ok(());
    }
    match STATE.replace(State::Alone) {
        State::Found(blocks) => rows.rest = Some(Box::new(Others(blocks))),
        State::Offered if plain => {
            let Some(first) = &rows.first else { return Ok(()) };
            let body = first.body(rows.start, rows.before);
            let mut samples = Samples(vec![Vec::new(); l.names.len()]);
            samples.take(body, &l.format, FIRST_WINDOWS);
            // A mark at the start of the file is no text.
            let skipped = if bytes.head(3)? == b"\xef\xbb\xbf" { 3 } else { 0 };
            let plan = Plan {
                format: l.format.clone(),
                kinds: (0..l.names.len()).map(|c| samples.kind(c, l)).collect(),
                from: skipped + first.text.len() as u64,
                end: bytes.size(),
                rows: if let Body::Text(text) = body { count(text, *b"\n")[0] } else { 0 },
            };
            STATE.set(State::Planned(plan));
            return Err("Others have to read this file first.".into());
        }
        _ => {}
    }
    Ok(())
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
    number: usize,
    text: Vec<u8>,
    /// How many line breaks it has, which is nearly always the number of its rows.
    pub lines: usize,
}

impl Plan {
    pub fn blocks(&self) -> usize {
        (self.end - self.from).div_ceil(size()) as usize
    }

    /// Reads the text of a block. None if it cannot be read on its own: if a line break may be in a quoted cell, only
    /// what comes before tells.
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
        let [quotes, lines] = count(&text, *b"\"\n");
        (self.format.lines || quotes.is_multiple_of(2)).then_some(Rest { number, text, lines })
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
        let mut samples = Samples(vec![Vec::new(); self.kinds.len()]);
        // As many as if the file was not shared, since they decide what is in a column.
        if rest.number.is_multiple_of(PARTS / WINDOWS) {
            samples.take(Body::Text(&rest.text), &self.format, 1);
        }
        let part = Part { data: &rest.text, line: 0, lines: rest.lines };
        let (mut out, mut some) = (Vec::new(), Vec::new());
        samples.0.put(&mut some);
        some.put(&mut out);
        for b in parse_chunk(&part, &self.format, &self.kinds, &vec![row; self.kinds.len()]) {
            b.put(&mut out);
        }
        out
    }
}

/// The samples in a block.
pub(super) fn samples(found: &[u8]) -> Vec<Vec<Vec<u8>>> {
    let some = Cut(found).size_and_rest().map(|(some, _)| some);
    some.and_then(|s| Pack::get(&mut Cut(s))).unwrap_or_default()
}

/// The cells in a block, for each column.
pub(super) fn cells<'a>(found: &'a [u8], kinds: &[Kind], decimal: u8) -> Vec<Buffer<'a>> {
    let Some((_, mut rest)) = Cut(found).size_and_rest() else { return Vec::new() };
    kinds.iter().map_while(|k| Buffer::get(*k, decimal, &mut rest)).collect()
}

impl<'a> Cut<'a> {
    /// The bytes of a list, and what comes after it.
    fn size_and_rest(mut self) -> Option<(&'a [u8], Self)> {
        let n = usize::get(&mut self)?;
        Some((self.take(n)?, self))
    }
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
        let Some(plan) = plan() else { return (alone, false) };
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
        blocks.into_iter().for_each(|b| found(b.into_iter()));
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
            let gap = if i % 11 == 0 { String::new() } else { format!("{}.{:02}", i % 97, i * 7 % 100) };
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
