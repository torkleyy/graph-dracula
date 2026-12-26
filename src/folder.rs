//! Folders with more than fits into the memory, or than a slow drive has within some seconds. Of these, only the files
//! around the view are loaded, and dropped again when the view has moved on. Any other folder is loaded as a whole.

use crate::{
    csv::{Column, Data, Overrides, Table},
    doc::{Doc, Input, Open, Plan, with_folders},
    formats,
    join::{self, Axis, Share},
    load::{self, Failure, Loaded, Named, name_of},
    par,
    time::{Backwards, Stamp},
    timeline::{self, Stats, statistics},
};
use engine::source::Source;
use std::{
    collections::{HashMap, HashSet},
    path::PathBuf,
    sync::Arc,
    time::SystemTime,
};
use web_time::Instant;

/// Moments in nanoseconds, as the files have them.
pub type Span = (i64, i64);

/// The seconds to wait for a whole folder, which then needs no more loading, and for a part of one.
const PATIENCE: f64 = 5.0;
const STEP: f64 = 3.0;
/// The bytes of text that a core gets through in a second.
const PARSED: f64 = 150e6;
/// How much larger packed logs usually get.
const PACKED: u64 = 6;
/// What is read from both ends of a file to see which time it is from.
const ENDS: usize = 16 << 10;

/// What decides whether a folder is loaded as a whole.
#[derive(Clone, Copy)]
pub struct Limits {
    /// The bytes of text to have at once. In the memory, that takes at most about half as much, but twice while the
    /// files are joined.
    all: u64,
    /// The same for a part of a folder, whose files stay there on their own as well.
    part: u64,
    /// Bytes for which nothing else is worth a look.
    small: u64,
    /// The bytes that the drive has in a second, if that is known.
    speed: Option<f64>,
    /// The seconds to wait for all of it.
    patience: f64,
}

impl Limits {
    pub fn here() -> Self {
        let memory = memory().unwrap_or(8 << 30);
        // A script can show with small files what happens to large ones.
        #[cfg(feature = "script")]
        if let Some(n) = std::env::var("GRAPH_DRACULA_FOLDER").ok().and_then(|n| n.parse().ok()) {
            return Self { all: n, part: n, small: 0, speed: Some(1e9), patience: PATIENCE };
        }
        Self { all: memory / 4, part: memory / 8, small: 32 << 20, speed: None, patience: PATIENCE }
    }

    /// For a folder that was loaded as a whole before, which should not depend on how busy the drive is now.
    pub fn patient(self) -> Self {
        Self { patience: f64::INFINITY, ..self }
    }
}

/// The bytes of memory that this computer has.
fn memory() -> Option<u64> {
    #[cfg(target_os = "macos")]
    {
        unsafe extern "C" {
            fn sysctlbyname(name: *const i8, old: *mut u64, size: *mut usize, new: *const u8, n: usize) -> i32;
        }
        let (mut bytes, mut size) = (0u64, 8);
        let failed = unsafe { sysctlbyname(c"hw.memsize".as_ptr(), &mut bytes, &mut size, std::ptr::null(), 0) };
        (failed == 0).then_some(bytes)
    }
    #[cfg(windows)]
    {
        /// How large it is and the load, then the bytes there are, with others that do not matter.
        #[repr(C)]
        struct Status(u32, u32, [u64; 7]);
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn GlobalMemoryStatusEx(status: *mut Status) -> i32;
        }
        let mut status = Status(size_of::<Status>() as u32, 0, [0; 7]);
        (unsafe { GlobalMemoryStatusEx(&mut status) } != 0).then_some(status.2[0])
    }
    #[cfg(not(any(target_os = "macos", windows)))]
    {
        let text = std::fs::read_to_string("/proc/meminfo").ok()?;
        let line = text.lines().find_map(|l| l.strip_prefix("MemTotal:"))?;
        Some(line.trim().strip_suffix("kB")?.trim().parse::<u64>().ok()? << 10)
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn whole(inputs: &[Input], how: &Open) -> Result<Vec<Doc>, Failure> {
    Doc::open_files(inputs, true, how)
}

#[cfg(target_arch = "wasm32")]
fn whole(_: &[Input], _: &Open) -> Result<Vec<Doc>, Failure> {
    Err("Folders need the desktop app".to_owned().into())
}

#[cfg(not(target_arch = "wasm32"))]
fn open(input: &Input) -> Result<Box<dyn Source + Send>, Failure> {
    engine::source::open(&input.path).map_err(|e| Failure { text: e.to_string(), unreadable: true })
}

/// A page gets files, but no folders.
#[cfg(target_arch = "wasm32")]
fn open(_: &Input) -> Result<Box<dyn Source + Send>, Failure> {
    Err("Folders need the desktop app".to_owned().into())
}

/// When a file was written, and its size.
type Written = (Option<SystemTime>, u64);

fn written(input: &Input) -> Option<Written> {
    let about = std::fs::metadata(&input.path).ok()?;
    Some((about.modified().ok(), about.len()))
}

/// Which columns the times are from, and how they are written. Only files with the same ones go together in parts, since
/// the others would have to be known to read them.
#[derive(Clone, PartialEq, Debug)]
struct Clock {
    columns: Vec<String>,
    stamps: Vec<Stamp>,
    /// The nanoseconds in 1, if they are numbers.
    unit: Option<f64>,
    zoned: bool,
}

/// The time that a table is from.
fn span(t: &Table, x: Option<&str>) -> Option<(Span, Clock)> {
    let Axis::Times(times) = timeline::axis_of(t, x) else { return None };
    let known = || times.ns.iter().copied().filter(|t| *t != i64::MIN);
    let of = |i: &usize| &t.columns[*i];
    let stamp = |c: &Column| if let Data::Time { stamp, .. } = c.data { Some(stamp) } else { None };
    let clock = Clock {
        columns: times.from.0.iter().map(|i| of(i).name.clone()).collect(),
        stamps: times.from.0.iter().filter_map(|i| stamp(of(i))).collect(),
        unit: times.from.1,
        zoned: times.offset.is_some(),
    };
    Some(((known().min()?, known().max()?), clock))
}

#[derive(Clone)]
struct File {
    input: Input,
    written: Written,
    span: Span,
    is_packed: bool,
    /// The end of the span is a guess until the file is loaded, since a packed one only has a start to look at.
    is_open: bool,
    /// What it has, if it is loaded.
    content: Option<Arc<Named>>,
    /// Why it could not be read.
    failed: Option<String>,
}

impl File {
    /// The bytes of text that it has.
    fn weight(&self) -> u64 {
        weight(self.written.1, self.is_packed)
    }

    fn is_within(&self, view: Span) -> bool {
        self.span.0 <= view.1 && self.span.1 >= view.0
    }

    /// Whether most of a view is from this file.
    fn fills(&self, view: Span) -> bool {
        let shared = self.span.1.min(view.1).saturating_sub(self.span.0.max(view.0));
        shared > view.1.saturating_sub(view.0) / 2
    }

    fn away(&self, from: i64) -> i64 {
        self.span.0.saturating_sub(from).max(from.saturating_sub(self.span.1)).max(0)
    }

    /// The name without digits, which files have in common if one follows the other.
    fn series(&self) -> String {
        name_of(&self.input.path).chars().filter(|c| !c.is_ascii_digit()).collect()
    }
}

fn weight(size: u64, is_packed: bool) -> u64 {
    if is_packed { size.saturating_mul(PACKED) } else { size }
}

fn middle((from, to): Span) -> i64 {
    from / 2 + to / 2
}

/// How long it takes to load so many bytes of a drive, which are so many of text.
fn seconds(size: u64, text: u64, speed: f64) -> f64 {
    size as f64 / speed + text as f64 / (par::cores() as f64 * PARSED)
}

/// The bytes that a drive has in a second. What was read before mostly is in the memory, so this looks at places that
/// nobody has looked at yet, wherever most of the bytes are.
fn speed(files: &[(Input, Written)]) -> f64 {
    const AT_ONCE: u64 = 1 << 19;
    let mut all = 0;
    let ends: Vec<u64> = files.iter().map(|(_, w)| (all += w.1, all).1).collect();
    if all == 0 {
        return f64::INFINITY;
    }
    let time = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map_or(0, |t| t.as_nanos() as u64);
    let start = Instant::now();
    let read = par::map(8, |i| {
        let n = (time ^ i as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15);
        let at = (n ^ n >> 32) % all;
        let k = ends.partition_point(|end| *end <= at);
        let (input, (_, size)) = &files[k];
        let at = (at + size - ends[k]).min(size.saturating_sub(AT_ONCE));
        open(input).ok().and_then(|f| f.read(at, AT_ONCE as usize).ok().map(|b| b.len())).unwrap_or(0)
    });
    read.iter().sum::<usize>().max(1) as f64 / start.elapsed().as_secs_f64().max(1e-6)
}

/// The start and the end of a file, if these are lines of text.
struct Look {
    input: Input,
    written: Written,
    sample: Option<formats::Sample>,
}

impl Look {
    fn at(input: &Input, written: Written) -> Self {
        let sample = open(input).ok().and_then(|c| formats::sample(&name_of(&input.path), &*c, ENDS));
        Self { input: input.clone(), written, sample }
    }

    fn table(&self, csv: &Overrides) -> Option<Table> {
        let s = self.sample.as_ref()?;
        let formats::Tables { mut list, .. } = formats::tables(&s.file, &s.text, &[], 1).ok()?;
        let (part, table) = list.pop()?;
        if csv.is_empty() { Some(table) } else { part.load(csv).ok() }
    }
}

/// How to read the files.
#[derive(Clone, PartialEq, Default)]
struct Manner {
    csv: Overrides,
    x: Option<String>,
}

/// What is best for a folder.
enum Survey {
    /// To load all of it.
    Whole,
    /// The same, since it is not known what its files have.
    Unclear,
    Parts(Box<Folder>),
}

/// What is loaded of a folder, and what is known about the rest.
#[derive(Clone)]
pub struct Folder {
    inputs: Vec<Input>,
    /// The first file goes by this name, and all of them have these columns. With that, a config is chosen.
    first: (PathBuf, String),
    names: Vec<String>,
    /// In the order of time.
    files: Vec<File>,
    clock: Clock,
    manner: Manner,
    /// Another x axis that the files turned out not to have in common.
    unclear: Option<Vec<String>>,
    /// The columns of all files, without rows, and what was seen of each so far in how many rows. So they look the same
    /// wherever the view goes.
    known: Option<Table>,
    seen: Vec<(Stats, usize)>,
    /// What was in view.
    view: Span,
    /// The bytes of text to have at once.
    most: u64,
    /// The seconds that all of it would take.
    seconds: f64,
    /// The files that are left out.
    notes: Vec<String>,
}

impl Folder {
    /// Loads the latest part of a folder. None if it is better to load all of it.
    pub fn open(inputs: &[Input], how: &Open, limits: Limits) -> Result<Option<Doc>, Failure> {
        let start = Instant::now();
        let Survey::Parts(mut folder) = Self::survey(inputs, how, limits)? else { return Ok(None) };
        // Half of what has room is there sooner. The other half comes next, so that a move finds something.
        let (most, end) = (folder.most, folder.span().1);
        folder.most /= 2;
        let mut doc = folder.show(Some((end, end)), how, start)?;
        doc.folder.as_mut().expect("the folder").most = most;
        Ok(Some(doc))
    }

    fn survey(inputs: &[Input], how: &Open, limits: Limits) -> Result<Survey, Failure> {
        if inputs.iter().any(|i| !i.parts.is_empty()) {
            return Ok(Survey::Whole);
        }
        // What goes wrong here is told when the files are loaded the usual way.
        let Ok(list) = with_folders(inputs) else { return Ok(Survey::Whole) };
        let list: Vec<(Input, Written)> = list.into_iter().filter_map(|i| written(&i).map(|w| (i, w))).collect();
        if list.len() < 2 {
            return Ok(Survey::Whole);
        }
        let is_packed = |i: &Input| [".gz", ".zst"].iter().any(|e| name_of(&i.path).to_lowercase().ends_with(e));
        let size: u64 = list.iter().map(|(_, w)| w.1).sum();
        let text: u64 = list.iter().map(|(i, w)| weight(w.1, is_packed(i))).sum();
        if text < limits.small {
            return Ok(Survey::Whole);
        }
        let speed = limits.speed.unwrap_or_else(|| speed(&list));
        let seconds = seconds(size, text, speed);
        if text <= limits.all && seconds <= limits.patience {
            return Ok(Survey::Whole);
        }
        let most = limits.part.min((text as f64 * STEP / seconds) as u64);

        let first = list[0].0.path.clone();
        let looks = par::map(list.len(), |i| Look::at(&list[i].0, list[i].1));
        let tables = par::map(looks.len(), |i| looks[i].table(&Overrides::default()));
        let (mut names, mut found) = (Vec::new(), HashSet::new());
        for c in tables.iter().flatten().flat_map(|t| &t.columns) {
            if found.insert(&c.name) {
                names.push(c.name.clone());
            }
        }
        let file = looks[0].sample.as_ref().map_or_else(|| name_of(&first), |s| s.file.clone());
        let plan = Plan::new(&first, how)?;
        let config = plan.choice.pick(&file, &names).map(|i| &plan.choice.configs[i]);
        let mut manner = config.map(|c| Manner { csv: c.csv.clone(), x: c.x.clone() }).unwrap_or_default();
        if let Open::Again(a) = how
            && let Some([x]) = a.x()
        {
            manner.x = Some(x.clone());
        }
        let mut folder = Self {
            inputs: inputs.to_vec(),
            first: (first, file),
            names,
            files: Vec::new(),
            clock: Clock { columns: Vec::new(), stamps: Vec::new(), unit: None, zoned: false },
            manner,
            unclear: None,
            known: None,
            seen: Vec::new(),
            view: (0, 0),
            most,
            seconds,
            notes: Vec::new(),
        };
        // If that does not work out for some of them, these are left out as always. But if it hardly ever does, the
        // files are of another kind.
        let unclear = folder.add(looks);
        let good = folder.files.len();
        Ok(if good > 1 && good >= unclear * 9 { Survey::Parts(Box::new(folder)) } else { Survey::Unclear })
    }

    /// Takes in files after a look at them. Those that do not go with the others are left out. Returns how many of them
    /// have rows.
    fn add(&mut self, looks: Vec<Look>) -> usize {
        let (csv, x) = (&self.manner.csv, self.manner.x.as_deref());
        let found = par::map(looks.len(), |i| {
            let table = looks[i].table(csv);
            let span = table.as_ref().filter(|t| t.rows > 0).and_then(|t| span(t, x));
            (table, span)
        });
        if self.files.is_empty() {
            // The one that most of them have.
            let mut clocks: Vec<(&Clock, usize)> = Vec::new();
            for (_, clock) in found.iter().filter_map(|f| f.1.as_ref()) {
                match clocks.iter_mut().find(|c| c.0 == clock) {
                    Some(c) => c.1 += 1,
                    None => clocks.push((clock, 1)),
                }
            }
            self.clock = clocks.iter().rev().max_by_key(|c| c.1).map_or_else(|| self.clock.clone(), |c| c.0.clone());
        }
        let (mut samples, mut unclear) = (Vec::new(), 0);
        for (look, (table, found)) in looks.into_iter().zip(found) {
            let name = name_of(&look.input.path);
            let is_empty = table.as_ref().map_or(look.written.1 == 0, |t| t.rows == 0);
            let Some(((span, _), table)) = found.filter(|f| f.1 == self.clock).zip(table) else {
                let why = if is_empty { "it has no rows" } else { "its times are unclear" };
                unclear += !is_empty as usize;
                self.notes.push(format!("{name} is left out: {why}"));
                continue;
            };
            samples.push((name, table));
            let is_packed = look.sample.is_some_and(|s| s.is_packed);
            let Look { input, written, .. } = look;
            self.files.push(File { input, written, span, is_packed, is_open: is_packed, content: None, failed: None });
        }
        if !samples.is_empty() {
            let j = join::join_with(self.known.as_ref(), samples, self.manner.x.as_deref(), Some(Backwards::Sort));
            self.learn(&j.table, &statistics(&j.table), &j.shares);
        }
        self.files.sort_by_key(|f| f.span);
        self.guess_ends();
        unclear
    }

    /// Without a known end, a file goes on until the next one of its kind, and the last one as long as that before it.
    fn guess_ends(&mut self) {
        let mut starts: HashMap<String, Vec<i64>> = HashMap::new();
        for f in &self.files {
            let of_kind = starts.entry(f.series()).or_default();
            if of_kind.last() != Some(&f.span.0) {
                of_kind.push(f.span.0);
            }
        }
        for f in self.files.iter_mut().filter(|f| f.is_open) {
            let (from, to) = f.span;
            let starts = &starts[&f.series()];
            let next = starts.iter().copied().find(|s| *s > from && *s >= to);
            let usual = if let [.., a, b] = starts[..] { from.saturating_add(b - a) } else { to };
            f.span.1 = next.unwrap_or(usual.max(to));
        }
    }

    /// Remembers what the columns of some files are like.
    fn learn(&mut self, t: &Table, stats: &[Stats], shares: &[Share]) {
        for (i, (s, share)) in stats.iter().zip(shares).enumerate() {
            match self.seen.get_mut(i) {
                Some((all, rows)) => {
                    all.combine(s);
                    *rows += share.rows;
                }
                None => self.seen.push((*s, share.rows)),
            }
        }
        self.known = Some(join::columns_of(t));
    }

    /// From the first row of all files to the last one.
    pub fn span(&self) -> Span {
        let from = self.files.iter().map(|f| f.span.0).min();
        let to = self.files.iter().map(|f| f.span.1).max();
        (from.unwrap_or(0), to.unwrap_or(0))
    }

    /// Whether the files are told apart by the times in these columns.
    pub fn goes_by(&self, x: &[String]) -> bool {
        self.clock.columns == x
    }

    /// The files to have for a view, as many as may be there at once: first one that fills it, then what is there
    /// already, then what is missing in the view, and then what is next to it.
    fn wanted(&self, view: Span) -> Vec<usize> {
        let there = self.files.iter().filter(|f| f.content.is_some() && f.is_within(view)).map(|f| f.span);
        let there = there.reduce(|a, b| (a.0.min(b.0), a.1.max(b.1))).map(|t| (t.0.max(view.0), t.1.min(view.1)));
        let (center, anchor) = (middle(view), middle(there.unwrap_or(view)));
        let rank = |f: &File| match (f.is_within(view), f.content.is_some()) {
            (true, _) if f.fills(view) => (0, f.away(center)),
            (true, true) => (1, f.away(center)),
            (true, false) => (2, f.away(anchor)),
            (false, _) => (3, f.away(center)),
        };
        let mut order: Vec<_> = self.files.iter().enumerate().map(|(i, f)| (rank(f), i)).collect();
        order.sort_unstable();
        let (mut out, mut used) = (Vec::new(), 0);
        for (_, i) in order {
            used += self.files[i].weight();
            if used > self.most && !out.is_empty() {
                break;
            }
            out.push(i);
        }
        out
    }

    /// Whether something of the view, or close to it, is still to be loaded and has room. With another `x` axis, the
    /// files have to be looked at again.
    pub fn is_missing(&self, view: Span, x: &[String]) -> bool {
        if !self.goes_by(x) {
            return self.unclear.as_deref() != Some(x);
        }
        let around = (view.1.saturating_sub(view.0)) / 2;
        let near = (view.0.saturating_sub(around), view.1.saturating_add(around));
        let is_missing = |f: &File| f.content.is_none() && f.failed.is_none() && f.is_within(near);
        self.wanted(view).iter().any(|i| is_missing(&self.files[*i]))
    }

    /// The times of files that are not loaded. Those that follow each other are one.
    pub fn missing(&self) -> Vec<Span> {
        let mut out: Vec<Span> = Vec::new();
        let mut goes_on = false;
        for f in &self.files {
            let (a, b) = f.span;
            if f.content.is_some() {
                goes_on = false;
                continue;
            }
            match out.last_mut().filter(|_| goes_on) {
                Some(last) if a.saturating_sub(last.1) <= b.saturating_sub(a) => last.1 = last.1.max(b),
                _ => out.push((a, b)),
            }
            goes_on = true;
        }
        out
    }

    /// How many files are loaded, and how many there are.
    pub fn count(&self) -> (usize, usize) {
        (self.files.iter().filter(|f| f.content.is_some()).count(), self.files.len())
    }

    /// The bytes on the drive, and the seconds that all of them take.
    pub fn size(&self) -> (u64, f64) {
        (self.files.iter().map(|f| f.written.1).sum(), self.seconds)
    }

    /// Makes a document of what to have for a view, after loading what is missing of it. Without one, that is what was
    /// in view before.
    fn show(mut self, view: Option<Span>, how: &Open, start: Instant) -> Result<Doc, Failure> {
        self.view = view.unwrap_or(self.view);
        let wanted: HashSet<usize> = self.wanted(self.view).into_iter().collect();
        for i in (0..self.files.len()).filter(|i| !wanted.contains(i)) {
            self.files[i].content = None;
        }
        let new: Vec<usize> = wanted.into_iter().filter(|i| self.files[*i].content.is_none()).collect();
        let loaded = par::map(new.len(), |k| {
            let input = &self.files[new[k]].input;
            load::named(input, &*open(input)?, &self.manner.csv)
        });
        let mut unreadable = None;
        for (i, found) in new.into_iter().zip(loaded) {
            let f = &mut self.files[i];
            let left_out = |e: &Failure| format!("{} is left out: {}", name_of(&f.input.path), e.text);
            let content = match found {
                Ok(found) => found,
                Err(e) if e.unreadable => {
                    // It may be back in a moment.
                    f.failed = Some(left_out(&e));
                    unreadable = Some(e);
                    continue;
                }
                Err(e) => Named { notes: vec![left_out(&e)], tables: Vec::new() },
            };
            if f.is_open {
                let of = |(_, t): &(String, Table)| Some(span(t, self.manner.x.as_deref())?.0.1);
                f.span.1 = content.tables.iter().filter_map(of).max().unwrap_or(f.span.1);
            }
            (f.is_open, f.failed, f.content) = (false, None, Some(Arc::new(content)));
        }
        match unreadable {
            Some(e) if self.count().0 == 0 => Err(e),
            _ => self.document(how, start),
        }
    }

    fn document(mut self, how: &Open, start: Instant) -> Result<Doc, Failure> {
        let loaded = || self.files.iter().filter_map(|f| f.content.as_ref());
        let named: Vec<_> = loaded().flat_map(|c| c.tables.iter().cloned()).collect();
        let failed = self.files.iter().filter_map(|f| f.failed.as_ref());
        let notes: Vec<_> = self.notes.iter().chain(failed).chain(loaded().flat_map(|c| &c.notes)).cloned().collect();
        if named.is_empty() {
            return Err("There are no rows in these files.".to_owned().into());
        }
        let plan = Plan::new(&self.first.0, how)?;
        let all = named.len();
        // Whether a clock was set back would depend on which files are loaded, so times count as they are written.
        let mut j = join::join_with(self.known.as_ref(), named, self.manner.x.as_deref(), Some(Backwards::Sort));
        j.table.notes = notes.into_iter().chain(j.notes).collect();
        let mut stats = statistics(&j.table);
        self.learn(&j.table, &stats, &j.shares);
        for (i, (s, (seen, rows))) in stats.iter_mut().zip(&self.seen).enumerate() {
            if !self.clock.columns.contains(&j.table.columns[i].name) {
                if s.filled == 0 {
                    j.shares[i].rows = *rows;
                }
                s.widen(seen);
            }
        }
        let loaded = Loaded {
            file: self.first.1.clone(),
            part: None,
            several: false,
            end: None,
            stats,
            table: j.table,
            config: plan.choice.pick(&self.first.1, &self.names),
            joined: all - j.without,
            shares: j.shares,
        };
        let mut doc = plan.document(loaded, start, Some(Box::new(self)));
        doc.finish();
        doc.load_time = start.elapsed();
        Ok(doc)
    }

    /// Loads what a view needs, after looking for files that are new or have `changed`.
    pub fn go_on(mut self, view: Option<Span>, how: &Open, changed: bool, limits: Limits) -> Result<Vec<Doc>, Failure> {
        let start = Instant::now();
        let (csv, x) = if let Open::Again(a) = how { (Some(a.csv()), a.x()) } else { (None, None) };
        let other_x = x.filter(|&x| view.is_some() && !self.goes_by(x) && self.unclear.as_deref() != Some(x));
        let same = csv == Some(&self.manner.csv);
        if !same || other_x.is_some() {
            // These files have to be looked at in another way.
            match (Self::survey(&self.inputs, how, limits)?, other_x) {
                (Survey::Parts(folder), _) => {
                    return folder.show(view.or(Some(self.view)), how, start).map(|d| vec![d]);
                }
                // What is there has this x axis at least.
                (Survey::Unclear, Some(x)) if same => self.unclear = Some(x.to_vec()),
                _ => return whole(&self.inputs, how),
            }
        }
        let view = view.filter(|_| x.is_none_or(|x| self.goes_by(x)));
        let folder = if changed { self.refresh()? } else { self };
        folder.show(view, how, start).map(|d| vec![d])
    }

    fn refresh(mut self) -> Result<Self, Failure> {
        let list = with_folders(&self.inputs).map_err(|e| Failure { text: e.to_string(), unreadable: true })?;
        let now: HashMap<PathBuf, Written> = list.iter().filter_map(|i| Some((i.path.clone(), written(i)?))).collect();
        self.files.retain(|f| now.get(&f.input.path) == Some(&f.written));
        let known: HashSet<&PathBuf> = self.files.iter().map(|f| &f.input.path).collect();
        let new = list.iter().filter(|i| !known.contains(&i.path));
        let new: Vec<_> = new.filter_map(|i| Some((i, *now.get(&i.path)?))).collect();
        let looks = par::map(new.len(), |k| Look::at(new[k].0, new[k].1));
        self.notes.clear();
        self.add(looks);
        Ok(self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::time::{DAY, SEC, days_from_civil};

    const LINE: usize = "2025-01-01 00:00:00,000,0\n".len();
    /// Rows of a day: one every ten minutes.
    const ROWS: usize = 144;

    fn day(n: i64) -> i64 {
        (days_from_civil(2025, 1, 1) + n) * DAY
    }

    /// What a logger writes on a day. `v` counts the rows of all days, and `odd` changes only on the third one.
    fn log(n: usize) -> String {
        let row = |i: usize| {
            let (h, m, odd) = (i / 6, i % 6 * 10, (n == 2 && i > 9) as u8);
            format!("2025-01-{:02} {h:02}:{m:02}:00,{:03},{odd}\n", n + 1, (n * ROWS + i) % 1000)
        };
        format!("time,v,odd\n{}", (0..ROWS).map(row).collect::<String>())
    }

    struct Dir(PathBuf);

    impl Dir {
        fn new(name: &str, days: usize) -> Self {
            let dir = std::env::temp_dir().join(format!("graph-dracula-parts-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            (0..days).for_each(|n| std::fs::write(dir.join(format!("{:02}.csv", n + 1)), log(n)).unwrap());
            Self(dir)
        }

        fn open(&self, limits: Limits) -> Option<Doc> {
            Folder::open(&[self.0.clone().into()], &Open::Matching, limits).unwrap()
        }
    }

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// Room for so many days at once.
    fn room(days: usize) -> Limits {
        let part = (days * (ROWS * LINE + 20)) as u64;
        Limits { all: part, part, small: 0, speed: Some(1e12), patience: PATIENCE }
    }

    fn loaded(doc: &Doc) -> Vec<usize> {
        let files = &doc.folder.as_ref().unwrap().files;
        (0..files.len()).filter(|i| files[*i].content.is_some()).collect()
    }

    /// Looks at a part of the time, and loads what that needs, as the app does.
    fn look(doc: &mut Doc, from: i64, to: i64, limits: Limits) {
        let at = |doc: &Doc, ns: i64| (ns - doc.moments((0.0, 0.0)).unwrap().0) as f64 / SEC as f64;
        doc.view = (at(doc, from), at(doc, to));
        for _ in 0..5 {
            let (view, folder) = (doc.moments(doc.view).unwrap(), doc.folder.clone().unwrap());
            if !doc.lacks_files() {
                return;
            }
            let how = Open::Again(Box::new(doc.arrangement()));
            let mut new = folder.go_on(Some(view), &how, false, limits).unwrap().remove(0);
            new.resume(doc);
            let now = new.moments(new.view).unwrap();
            assert!((now.0 - view.0).abs() < SEC && (now.1 - view.1).abs() < SEC, "the view stays");
            *doc = new;
        }
        panic!("it loads again and again");
    }

    #[test]
    fn small_and_fast_folders_load_as_a_whole() {
        let dir = Dir::new("whole", 5);
        assert!(dir.open(room(5)).is_none(), "all of it has room");
        assert!(dir.open(Limits { small: 1 << 20, ..room(2) }).is_none(), "too small for a further look");
        assert!(dir.open(room(4)).is_some());
        // Ten seconds for all of it, but the memory has room.
        let slow = Limits { speed: Some((ROWS * LINE) as f64 / 2.0), ..room(100) };
        let doc = dir.open(slow).unwrap();
        assert_eq!(loaded(&doc), [4], "what takes some seconds");
        assert!(Limits::here().all >= 1 << 28);
        assert!(speed(&[(dir.0.join("01.csv").into(), written(&dir.0.join("01.csv").into()).unwrap())]) > 1e3);
    }

    #[test]
    fn the_files_around_the_view_are_loaded() {
        let (dir, room) = (Dir::new("view", 20), room(4));
        let mut doc = dir.open(room).unwrap();
        // Half of what has room at first, and then the rest.
        assert_eq!((loaded(&doc), doc.table.rows, doc.joined), (vec![18, 19], 2 * ROWS, 2));
        assert_eq!(doc.view, doc.loaded_view());
        look(&mut doc, day(18), day(20) - SEC, room);
        assert_eq!((loaded(&doc), doc.table.rows, doc.joined), (vec![16, 17, 18, 19], 4 * ROWS, 4));
        // The timeline is that of all files.
        let all = doc.moments(doc.full_view()).unwrap();
        assert_eq!(all, (day(0), day(20) - 600 * SEC));
        assert_eq!(doc.folder.as_ref().unwrap().missing(), [(day(0), day(16) - 600 * SEC)]);
        assert_eq!(doc.not_loaded().len(), 1);
        // A move brings what comes into view, and what was there already stays.
        look(&mut doc, day(15), day(18), room);
        assert_eq!(loaded(&doc), [15, 16, 17, 18]);
        look(&mut doc, day(5) + DAY / 4, day(5) + DAY / 2, room);
        assert!(loaded(&doc).contains(&4) && loaded(&doc).contains(&6) && loaded(&doc).len() == 4);
        let v = doc.channels.iter().find(|c| c.name == "v").unwrap();
        let first = loaded(&doc)[0];
        assert_eq!(v.at(0), (first * ROWS % 1000) as f64);
        assert_eq!(doc.not_loaded().len(), 2);
        // All of it at once has no room. What is there stays, instead of something from the middle.
        let before = loaded(&doc);
        look(&mut doc, day(0), day(20), room);
        assert_eq!(loaded(&doc), before);
        look(&mut doc, day(12), day(20), room);
        assert_eq!(loaded(&doc).len(), 4);
        assert!(loaded(&doc).iter().all(|i| *i >= 12));
        // Beyond the files there is nothing to load.
        look(&mut doc, day(30), day(31), room);
    }

    #[test]
    fn the_layout_stays_while_other_files_load() {
        let (dir, room) = (Dir::new("layout", 12), room(3));
        std::fs::write(dir.0.join("06.csv"), log(5).replace("v,odd", "v,extra")).unwrap();
        let mut doc = dir.open(room).unwrap();
        let names = |d: &Doc| {
            d.channels.iter().map(|c| (c.name.clone(), c.plot, c.visible, c.ink)).map(|c| format!("{c:?}")).collect()
        };
        let columns = doc.columns.clone();
        assert_eq!(columns, ["time", "v", "odd", "extra"]);
        look(&mut doc, day(2), day(3) - SEC, room);
        assert_eq!(doc.columns, columns);
        // `odd` was seen to change, so it stays from now on.
        let before: Vec<String> = names(&doc);
        assert!(doc.channels.iter().any(|c| c.name == "odd" && c.visible));
        look(&mut doc, day(8), day(9) - SEC, room);
        assert_eq!(names(&doc), before);
        // The same for what the user has changed, also for a column that is not in these files.
        let i = doc.channels.iter().position(|c| c.name == "extra").unwrap();
        doc.toggle(i);
        let shown = doc.channels[i].visible;
        look(&mut doc, day(1), day(2) - SEC, room);
        look(&mut doc, day(5), day(6) - SEC, room);
        assert_eq!(doc.channels.iter().find(|c| c.name == "extra").unwrap().visible, shown);
    }

    #[test]
    fn new_and_changed_files_are_noticed() {
        let (dir, room) = (Dir::new("changed", 8), room(3));
        let doc = dir.open(room).unwrap();
        let end = doc.moments(doc.full_view()).unwrap().1;
        let view = doc.moments(doc.view).unwrap();
        std::fs::write(dir.0.join("09.csv"), log(8)).unwrap();
        std::fs::remove_file(dir.0.join("01.csv")).unwrap();
        std::fs::write(dir.0.join("notes.csv"), "Nothing to see here\n").unwrap();
        let again = |doc: &Doc, view| {
            let how = Open::Again(Box::new(doc.arrangement()));
            let mut new = doc.folder.clone().unwrap().go_on(Some(view), &how, true, room).unwrap().remove(0);
            new.resume(doc);
            new
        };
        let mut new = again(&doc, view);
        assert_eq!(new.folder.as_ref().unwrap().count().1, 8);
        assert!(new.messages.iter().any(|m| m.contains("notes.csv is left out")), "{:?}", new.messages);
        let all = new.moments(new.full_view()).unwrap();
        assert_eq!(all, (day(1), end + DAY));
        // A view at the end goes along.
        assert!((new.moments(new.view).unwrap().1 - all.1).abs() < SEC);
        // The last file gets longer.
        std::fs::write(dir.0.join("09.csv"), log(8) + "2025-01-10 00:00:00,7,0\n").unwrap();
        let view = new.moments(new.view).unwrap();
        new = again(&new, view);
        assert_eq!(new.moments(new.loaded_view()).unwrap().1, day(9));
    }

    #[test]
    fn a_config_applies_to_each_part() {
        let (dir, room) = (Dir::new("config", 10), room(3));
        for n in 0..10 {
            std::fs::write(dir.0.join(format!("{:02}.csv", n + 1)), log(n).replace("time,", "t,")).unwrap();
        }
        let config = "name = \"Logger\"\nx = \"t\"\n[match]\nfile = \"*.csv\"\n[csv]\nscale = { v = 0.1 }\n\
                      [time]\nshift = \"1h\"\n[[channel]]\ncolumn = \"v\"\nname = \"Tenths\"\n";
        std::fs::write(dir.0.join("graph-dracula.toml"), config).unwrap();
        let mut doc = dir.open(room).unwrap();
        for from in [7, 2] {
            look(&mut doc, day(from), day(from + 1) - SEC, room);
            assert_eq!((doc.config.name.as_str(), doc.channels[0].name.as_str()), ("Logger", "Tenths"));
            let first = loaded(&doc)[0];
            assert!((doc.channels[0].at(0) - (first * ROWS % 1000) as f64 / 10.0).abs() < 1e-9);
            // The clock is corrected for the marks, too.
            let gap = doc.not_loaded().last().copied().unwrap();
            assert!(gap.0 > doc.loaded_view().1 || gap.1 < doc.loaded_view().0);
        }
        // Another one that reads the files in another way.
        let folder = doc.folder.clone().unwrap();
        let view = doc.moments(doc.view).unwrap();
        let plain = folder.go_on(Some(view), &Open::Automatic, true, room).unwrap().remove(0);
        let v = plain.columns.iter().position(|c| c == "v").unwrap();
        let Data::Number(v) = &plain.table.columns[v].data else { panic!("no numbers") };
        assert_eq!(v.at(1) - v.at(0), 1.0);
        assert!(plain.folder.is_some());
    }

    #[test]
    fn packed_files_end_where_the_next_one_begins() {
        use std::io::Write;
        let (dir, room) = (Dir::new("packed", 8), room(3));
        for n in 0..6 {
            let name = dir.0.join(format!("{:02}.csv", n + 1));
            let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
            gz.write_all(&std::fs::read(&name).unwrap()).unwrap();
            std::fs::write(name.with_extension("csv.gz"), gz.finish().unwrap()).unwrap();
            std::fs::remove_file(name).unwrap();
        }
        let mut doc = dir.open(room).unwrap();
        assert_eq!(doc.folder.as_ref().unwrap().files[2].span, (day(2), day(3)));
        look(&mut doc, day(2), day(3) - SEC, room);
        assert_eq!(doc.folder.as_ref().unwrap().files[2].span, (day(2), day(3) - 600 * SEC));
    }

    #[test]
    fn files_that_cannot_be_told_apart_load_as_a_whole() {
        let dir = Dir::new("other", 0);
        let write = |of: &dyn Fn(usize) -> String| {
            (0..6).for_each(|n| std::fs::write(dir.0.join(format!("{n}.csv")), of(n)).unwrap());
        };
        write(&|n| format!("s,v\n{}", (0..300).map(|i| format!("{i},{n}\n")).collect::<String>()));
        assert!(dir.open(room(1)).is_none(), "no dates");
        // Days and months could be mixed up.
        let row = |n: usize, i: usize| match n % 2 {
            0 => format!("{:02}/12/2024 {:02}:00,{i}\n", 14 + i / 24, i % 24),
            _ => format!("12/{:02}/2024 {:02}:00,{i}\n", 14 + i / 24, i % 24),
        };
        write(&|n| format!("time,v\n{}", (0..300).map(|i| row(n, i)).collect::<String>()));
        assert!(dir.open(room(1)).is_none(), "different clocks");
    }

    /// Files with a row every ten minutes: their names, first and last hours of 2025, and what they have but the time.
    fn write(dir: &Dir, files: &[(&str, i64, i64)], columns: &str, row: impl Fn(&str, i64) -> String) {
        for (name, from, to) in files {
            let line = |i: i64| {
                let (day, h, m) = (i / 144, i / 6 % 24, i % 6 * 10);
                format!("2025-01-{:02} {h:02}:{m:02}:00,{}\n", day + 1, row(name, i))
            };
            let text = format!("time,{columns}\n{}", (from * 6..to * 6).map(line).collect::<String>());
            std::fs::write(dir.0.join(name), text).unwrap();
        }
    }

    fn pack(dir: &Dir, name: &str) {
        use std::io::Write;
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        gz.write_all(&std::fs::read(dir.0.join(name)).unwrap()).unwrap();
        std::fs::write(dir.0.join(format!("{name}.gz")), gz.finish().unwrap()).unwrap();
        std::fs::remove_file(dir.0.join(name)).unwrap();
    }

    fn names(doc: &Doc) -> Vec<String> {
        let files = &doc.folder.as_ref().unwrap().files;
        files.iter().filter(|f| f.content.is_some()).map(|f| name_of(&f.input.path)).collect()
    }

    fn channel<'d>(doc: &'d Doc, name: &str) -> &'d crate::doc::Channel {
        doc.channels.iter().find(|c| c.name == name).unwrap()
    }

    fn some(limits: Limits, bytes: u64) -> Limits {
        Limits { all: bytes, part: bytes, ..limits }
    }

    const HOUR: i64 = 3600 * SEC;

    #[test]
    fn packed_files_of_devices_side_by_side_are_all_loaded() {
        let dir = Dir::new("devices", 0);
        // The start of a file says nothing about its end if it has more than what is looked at.
        let long = "x".repeat(300);
        let days: Vec<(String, i64)> =
            (0..16).map(|i| (format!("{}-{:02}.csv", ["a", "b"][i % 2], i / 2), i as i64 / 2)).collect();
        let files: Vec<_> = days.iter().map(|(n, d)| (&**n, d * 24, d * 24 + 24)).collect();
        write(&dir, &files, "v,note", |name, i| format!("{},{long}", if name < "b" { i } else { -i }));
        files.iter().for_each(|f| pack(&dir, f.0));
        let size = std::fs::metadata(dir.0.join("a-00.csv.gz")).unwrap().len();
        let limits = some(room(1), size * PACKED * 4 + 100);
        let mut doc = dir.open(limits).unwrap();
        look(&mut doc, day(3) + 18 * HOUR, day(3) + 20 * HOUR, limits);
        for name in ["a-03.csv.gz", "b-03.csv.gz"] {
            assert!(names(&doc).iter().any(|n| n == name), "{name} of {:?}", names(&doc));
        }
        // What is known of an end is not forgotten when the file is dropped.
        look(&mut doc, day(6), day(6) + HOUR, limits);
        let ends = |doc: &Doc| doc.folder.as_ref().unwrap().files.iter().map(|f| f.span.1).collect::<Vec<_>>();
        let before = ends(&doc);
        let how = Open::Again(Box::new(doc.arrangement()));
        let folder = doc.folder.clone().unwrap();
        let after = folder.go_on(doc.moments(doc.view), &how, true, limits).unwrap().remove(0);
        assert_eq!(ends(&after), before);
        assert!(before.contains(&(day(4) - 600 * SEC)), "the end of a file that was loaded");
    }

    #[test]
    fn marks_leave_out_what_is_loaded() {
        let dir = Dir::new("marks", 0);
        let files = [
            ("1", 0, 67),
            ("2", 67, 134),
            ("3", 134, 135),
            ("4", 135, 136),
            ("5", 136, 137),
            ("6", 137, 204),
            ("7", 204, 271),
        ];
        let files: Vec<_> = files.iter().map(|f| (format!("{}.csv", f.0), f.1, f.2)).collect();
        let files: Vec<_> = files.iter().map(|f| (&*f.0, f.1, f.2)).collect();
        write(&dir, &files, "v", |_, i| format!("{:04}", i % 9999));
        let limits = some(room(1), 2000);
        let mut doc = dir.open(limits).unwrap();
        look(&mut doc, day(0) + 134 * HOUR, day(0) + 136 * HOUR + 1800 * SEC, limits);
        assert_eq!(names(&doc), ["3.csv", "4.csv", "5.csv"]);
        let bands = doc.not_loaded();
        assert_eq!(bands.len(), 2);
        let view = doc.loaded_view();
        assert!(bands[0].1 <= view.0 && bands[1].0 >= view.1);
    }

    #[test]
    fn units_and_states_stay_the_same() {
        let dir = Dir::new("units", 0);
        let files: Vec<_> = (0..10).map(|d| (format!("{d:02}.csv"), d * 24, d * 24 + 24)).collect();
        for f in &files {
            let unit = if f.1 < 5 * 24 { "t [°C]" } else { "t [°F]" };
            let state = ["RUN", "IDLE", "OFF"][f.1 as usize / 24 % 3];
            let other = if f.1 % 48 == 0 { "IDLE" } else { "RUN" };
            let row = |_: &str, i: i64| format!("{},{}", 20 + i % 7, if i % 100 < 50 { state } else { other });
            write(&dir, &[(&f.0, f.1, f.2)], &format!("{unit},mode"), row);
        }
        let size = std::fs::metadata(dir.0.join("00.csv")).unwrap().len() * 7 / 2;
        let limits = some(room(1), size);
        let mut doc = dir.open(limits).unwrap();
        doc.channels[0].ink = crate::theme::Ink::series(5);
        let code = |doc: &Doc, text: &str| {
            let Data::Text { labels, .. } = &doc.table.columns.iter().find(|c| c.name == "mode").unwrap().data else {
                panic!()
            };
            labels.iter().position(|l| l == text).unwrap()
        };
        let codes = ["RUN", "IDLE", "OFF"].map(|t| code(&doc, t));
        let states = channel(&doc, "mode").shown().unwrap().states.clone();
        for d in [1, 4, 8, 0] {
            look(&mut doc, day(d), day(d) + 20 * HOUR, limits);
            let unit = |n: &str| channel(&doc, n).unit.clone();
            assert_eq!((unit("t"), unit("t [°F]")), ("°C".into(), "°F".into()));
            let own = if d < 5 { "t" } else { "t [°F]" };
            assert!(channel(&doc, own).shown().unwrap().series.values.iter().any(|v| v >= 20.0), "{own} on day {d}");
            assert_eq!(["RUN", "IDLE", "OFF"].map(|t| code(&doc, t)), codes);
            assert_eq!(channel(&doc, "mode").shown().unwrap().states, states);
        }
    }

    #[test]
    fn columns_of_other_files_are_there_from_the_start() {
        let dir = Dir::new("absent", 0);
        // The oldest files have a mode, and one of the middle has an empty cell for each error.
        for d in 0..9i64 {
            let name = format!("{d:02}.csv");
            let (columns, more) = if d < 3 { ("v,error,w,mode", true) } else { ("v,error,w", false) };
            let row = |_: &str, i: i64| {
                let error = if d == 5 { String::new() } else { (i / 5 % 2).to_string() };
                format!("{},{error},{}{}", i % 13, i % 17, if more { [",on", ",off"][i as usize / 30 % 2] } else { "" })
            };
            write(&dir, &[(&name, d * 24, d * 24 + 24)], columns, row);
        }
        let config = "name = \"L\"\n[match]\nfile = \"*.csv\"\n[[channel]]\ncolumn = \"v\"\nplot = 1\n\
                      [[channel]]\ncolumn = \"error\"\nplot = 2\n[[channel]]\ncolumn = \"w\"\nplot = 3\n";
        let limits = some(room(1), std::fs::metadata(dir.0.join("03.csv")).unwrap().len() * 3 / 2);
        let mut doc = dir.open(limits).unwrap();
        let mode = channel(&doc, "mode");
        assert!(mode.visible && mode.style == crate::config::Style::State, "it is known from the other files");
        look(&mut doc, day(1), day(1) + 20 * HOUR, limits);
        let mode = channel(&doc, "mode");
        assert!(mode.visible && mode.shown().unwrap().lanes[0].runs.value.len() > 2);

        std::fs::write(dir.0.join("graph-dracula.toml"), config).unwrap();
        let mut doc = dir.open(limits).unwrap();
        assert_eq!((&*doc.config.name, doc.plots.len()), ("L", 3));
        (doc.plots[0].axes[0].view, doc.plots[0].axes[0].manual) = ((2.0, 4.0), true);
        for d in [5, 2, 7] {
            look(&mut doc, day(d) + 2 * HOUR, day(d) + 20 * HOUR, limits);
            assert_eq!(doc.plots.len(), 3, "on day {d}");
            assert_eq!((doc.plots[0].axes[0].view, doc.plots[0].axes[0].manual), ((2.0, 4.0), true));
        }
    }

    #[test]
    fn a_clock_that_was_set_back_shifts_nothing() {
        let dir = Dir::new("clock", 0);
        let files: Vec<_> = (0..10).map(|d| (format!("{d:02}.csv"), d * 24, d * 24 + 24)).collect();
        let files: Vec<_> = files.iter().map(|f| (&*f.0, f.1, f.2)).collect();
        write(&dir, &files, "v", |_, i| (i % 144).to_string());
        let text = std::fs::read_to_string(dir.0.join("04.csv")).unwrap();
        let lines: Vec<_> = text.lines().collect();
        std::fs::write(dir.0.join("04.csv"), [&lines[..91], &lines[85..]].concat().join("\n") + "\n").unwrap();
        let limits = room(4);
        let mut doc = dir.open(limits).unwrap();
        for d in [4, 6, 9] {
            look(&mut doc, day(d) + HOUR, day(d) + 20 * HOUR, limits);
            let x = &doc.x.as_ref().unwrap().values;
            let from = doc.moments((0.0, 0.0)).unwrap().0;
            let noon = (day(d) + 12 * HOUR - from) as f64 / SEC as f64;
            let row = (0..x.len()).find(|i| x.at(*i) == noon).unwrap();
            assert_eq!(channel(&doc, "v").at(row), 72.0, "on day {d}");
        }
    }

    #[test]
    fn another_time_column_goes_by_its_own_times() {
        let dir = Dir::new("other-x", 0);
        let files: Vec<_> = (0..12).map(|d| (format!("{d:02}.csv"), d * 24, d * 24 + 24)).collect();
        let files: Vec<_> = files.iter().map(|f| (&*f.0, f.1, f.2)).collect();
        // It arrives ten hours later.
        let late = |i: i64| format!("2025-01-{:02} {:02}:{:02}:00", (i + 60) / 144 + 1, (i + 60) / 6 % 24, i % 6 * 10);
        write(&dir, &files, "received,v", |_, i| format!("{},{}", late(i), i % 1000));
        let limits = some(room(1), std::fs::metadata(dir.0.join("00.csv")).unwrap().len() * 5 / 2);
        let mut doc = dir.open(limits).unwrap();
        look(&mut doc, day(5), day(5) + 2 * HOUR, limits);
        let received = doc.columns.iter().position(|c| c == "received").unwrap();
        doc.set_x(crate::timeline::XSource::Column(received));
        let view = doc.view;
        look(&mut doc, day(8) + HOUR, day(8) + 8 * HOUR, limits);
        assert!(names(&doc).contains(&"07.csv".to_owned()), "{:?}", names(&doc));
        assert_eq!(doc.moments(doc.full_view()).unwrap(), (day(0) + 10 * HOUR, day(12) + 10 * HOUR - 600 * SEC));
        assert_ne!(view, doc.full_view());

        // A curve stays with its files when another one changes.
        let v = doc.columns.iter().position(|c| c == "v").unwrap();
        let before = names(&doc);
        doc.set_x(crate::timeline::XSource::Column(v));
        assert!(!doc.lacks_files() && doc.not_loaded().is_empty());
        std::fs::write(dir.0.join("11.csv"), std::fs::read(dir.0.join("10.csv")).unwrap()).unwrap();
        let how = Open::Again(Box::new(doc.arrangement()));
        let doc = doc.folder.clone().unwrap().go_on(doc.moments(doc.view), &how, true, limits).unwrap().remove(0);
        assert_eq!(names(&doc), before);
    }

    #[test]
    fn columns_with_new_names_keep_their_config() {
        let dir = Dir::new("renamed", 0);
        for d in 0..6 {
            let rows = (0..144).map(|i| format!("2025-01-{:02} {:02}:{:02}:00,{i}\n", d + 1, i / 6, i % 6 * 10));
            std::fs::write(dir.0.join(format!("{d}.csv")), format!("2025,10\n{}", rows.collect::<String>())).unwrap();
        }
        let names = Folder::open(&[dir.0.clone().into()], &Open::Matching, room(2)).unwrap().unwrap().columns;
        let config = format!("name = \"N\"\n[match]\ncolumns = [{:?}]\n[csv]\nheader = true\n", names[1]);
        std::fs::write(dir.0.join("graph-dracula.toml"), config).unwrap();
        assert_eq!(dir.open(room(2)).unwrap().config.name, "N");
    }

    #[test]
    fn a_large_file_loads_if_it_fills_the_view() {
        let dir = Dir::new("large", 0);
        write(&dir, &[("1.csv", 0, 24), ("2.csv", 24, 48), ("3.csv", 48, 360), ("4.csv", 360, 384)], "v", |_, i| {
            (i % 9).to_string()
        });
        let limits = some(room(1), std::fs::metadata(dir.0.join("1.csv")).unwrap().len() * 5 / 2);
        let mut doc = dir.open(limits).unwrap();
        look(&mut doc, day(0), day(1) + 23 * HOUR, limits);
        assert_eq!(names(&doc), ["1.csv", "2.csv"]);
        look(&mut doc, day(1) + 22 * HOUR, day(2) + 20 * HOUR, limits);
        assert_eq!(names(&doc), ["3.csv"]);
    }

    #[test]
    fn files_that_are_empty_or_cannot_be_read_are_left_out() {
        let dir = Dir::new("empty", 12);
        for (name, text) in [("03.csv", "time,v,odd\n"), ("05.csv", ""), ("06.csv", "time,v,odd\n")] {
            std::fs::write(dir.0.join(name), text).unwrap();
        }
        let mut doc = dir.open(room(3)).unwrap();
        assert_eq!(doc.folder.as_ref().unwrap().count().1, 9);
        assert!(doc.messages.iter().any(|m| m == "03.csv is left out: it has no rows"), "{:?}", doc.messages);
        // The others are there without it.
        std::fs::rename(dir.0.join("08.csv"), dir.0.join("gone")).unwrap();
        look(&mut doc, day(6), day(9) - SEC, room(3));
        assert!(doc.messages.iter().any(|m| m.starts_with("08.csv is left out")), "{:?}", doc.messages);
        assert_eq!(names(&doc).len(), 2);
        assert_eq!(doc.not_loaded().len(), 4, "around the empty one, between and after them");
        // It is back.
        std::fs::rename(dir.0.join("gone"), dir.0.join("08.csv")).unwrap();
        look(&mut doc, day(10), day(11), room(3));
        look(&mut doc, day(6), day(9) - SEC, room(3));
        assert_eq!(names(&doc), ["07.csv", "08.csv", "09.csv"]);
    }

    #[test]
    fn the_drive_is_measured_where_the_bytes_are() {
        let dir = Dir::new("speed", 200);
        std::fs::write(dir.0.join("large.csv"), log(1).repeat(8000)).unwrap();
        let list: Vec<(Input, Written)> = tables(&dir).into_iter().map(|i| (i.clone(), written(&i).unwrap())).collect();
        assert!(speed(&list) > 50e6, "{}", speed(&list));
        assert_eq!(speed(&[]), f64::INFINITY);
        // What was loaded as a whole stays so, even if the drive is slow for a while.
        let slow = Limits { speed: Some(1.0), ..room(100) };
        let small = Dir::new("patient", 5);
        assert!(small.open(slow).is_some());
        assert!(small.open(slow.patient()).is_none());
        assert!(small.open(some(slow, 100).patient()).is_some(), "but not without room");
    }

    fn tables(dir: &Dir) -> Vec<Input> {
        with_folders(&[dir.0.clone().into()]).unwrap()
    }

    #[test]
    fn wide_files_have_a_start_as_well() {
        let dir = Dir::new("wide", 0);
        let columns: String = (0..1500).map(|i| format!(",a rather long name {i}")).collect();
        let row = ",1".repeat(1500);
        for d in 1..6 {
            let rows: String = (0..24).map(|h| format!("2025-01-{d:02} {h:02}:00:00{row}\n")).collect();
            std::fs::write(dir.0.join(format!("{d}.csv")), format!("time{columns}\n{rows}")).unwrap();
        }
        let doc = dir.open(some(room(1), 220_000)).unwrap();
        assert_eq!((doc.folder.as_ref().unwrap().count().1, doc.columns.len()), (5, 1501));
    }

    #[test]
    fn all_of_it_takes_over_what_changed_meanwhile() {
        let dir = Dir::new("meanwhile", 8);
        let mut doc = dir.open(room(3)).unwrap();
        let how = Open::Again(Box::new(doc.arrangement()));
        let all = whole(&[dir.0.clone().into()], &how).unwrap().remove(0);
        look(&mut doc, day(2), day(3), room(3));
        let v = doc.channels.iter().position(|c| c.name == "v").unwrap();
        doc.channels[v].ink = crate::theme::Ink::series(7);
        let mut all = all.arranged(&doc.arrangement());
        all.resume(&doc);
        assert_eq!((channel(&all, "v").ink, all.table.rows), (doc.channels[v].ink, 8 * ROWS));
        let (a, b) = (all.moments(all.view).unwrap(), doc.moments(doc.view).unwrap());
        assert!((a.0 - b.0).abs() < SEC && (a.1 - b.1).abs() < SEC);
        assert!(all.folder.is_none() && all.channels.iter().filter(|c| c.visible).all(|c| c.shown().is_some()));
    }

    #[test]
    fn parts_have_the_same_rows_as_the_whole() {
        for (devices, form) in [(&["a"][..], "csv"), (&["a", "b"], "csv"), (&["a", "b"], "csv.gz"), (&["a"], "jsonl")] {
            let dir = Dir::new(&format!("same-{}-{form}", devices.len()), 0);
            for (n, device) in (0..10).flat_map(|n| devices.iter().map(move |d| (n, *d))) {
                let row = |s: i64| {
                    let time = format!("2025-01-{:02}T{:02}:{:02}:{:02}+01:00", n + 1, s / 3600, s / 60 % 60, s % 60);
                    let (v, all) = ((n * 86400 + s) % 9973, s % 11);
                    if form == "jsonl" {
                        format!("{{\"time\":\"{time}\",\"{device}\":{v},\"all\":{all}}}\n")
                    } else {
                        format!("{time},{v},{all}\n")
                    }
                };
                let head = if form == "jsonl" { String::new() } else { format!("time,{device},all\n") };
                let from = if device == "a" { 0 } else { 5 };
                let name = format!("{device}{n:02}.{}", form.trim_end_matches(".gz"));
                let rows: String = (from..86400).step_by(60).map(row).collect();
                std::fs::write(dir.0.join(&name), head + &rows).unwrap();
                if form.ends_with("gz") {
                    pack(&dir, &name);
                }
            }
            let whole = whole(&[dir.0.clone().into()], &Open::Matching).unwrap().remove(0);
            let rows = |d: &Doc, (from, to): Span| {
                let (x, base) = (&d.x.as_ref().unwrap().values, d.moments((0.0, 0.0)).unwrap().0);
                let time = |i: usize| base + (x.at(i) * 1e9).round() as i64;
                let shown: Vec<_> =
                    ["a", "b", "all"].iter().filter_map(|n| d.channels.iter().find(|c| c.name == *n)).collect();
                let of = |i: usize| (time(i), shown.iter().map(|c| c.at(i).to_string()).collect::<Vec<_>>());
                (0..x.len()).filter(|i| (from..=to).contains(&time(*i))).map(of).collect::<Vec<_>>()
            };
            let sizes = tables(&dir).iter().map(|i| written(i).unwrap().1).max().unwrap();
            let limits = some(room(1), 5 * (sizes + 50) * if form.ends_with("gz") { PACKED } else { 1 });
            let mut doc = dir.open(limits).unwrap();
            let (mut seed, mut same) = (7u64, 0);
            for _ in 0..40 {
                seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
                let from = day(0) + ((seed >> 20) % 950) as i64 * DAY / 100;
                let to = from + ((seed >> 40) % 150 + 1) as i64 * DAY / 100;
                look(&mut doc, from, to, limits);
                if !doc.not_loaded().iter().any(|m| m.0 < doc.view.1 && m.1 > doc.view.0) {
                    assert_eq!(rows(&doc, (from, to)), rows(&whole, (from, to)), "{devices:?} {form}");
                    same += 1;
                }
            }
            assert!(same > 25, "{same} without marks for {devices:?} {form}");
        }
    }
}
