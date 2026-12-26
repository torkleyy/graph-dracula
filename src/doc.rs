//! One open file: its data, x axis, channels and plots.

use crate::{
    axis::{self, XKind},
    config::{
        self, AxisConfig, BitDetails, ChannelConfig, Config, Entry, Match, Names, PlotConfig, Side, Style, Text,
        TimeConfig,
    },
    csv::{Data, Overrides, Table, find_columns},
    expr::{self, Expr, Scope},
    folder::Folder,
    formats,
    join::Share,
    live::Lines,
    load::{self, Choice, End, Failure, File, Input, Loaded, name_of},
    numbers::{Builder, Numbers},
    par,
    series::{self, Runs, Series},
    theme::Ink,
    time::{Backwards, SEC, Stamp},
    timeline::{
        Stats, XSource, detect_time, detect_x, extend_statistics, median_step, place, plain_values, statistics, times,
    },
    zone::Zone,
};
#[cfg(not(target_arch = "wasm32"))]
use engine::source;
use std::{
    cmp::Reverse,
    collections::{BTreeMap, HashMap},
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use web_time::Instant;

pub type Range = (f64, f64);

pub struct XAxis {
    pub source: XSource,
    pub name: String,
    pub unit: String,
    pub kind: XKind,
    pub values: Arc<Numbers>,
    /// Row numbers in x order, if that differs from the file order.
    order: Option<Vec<u32>>,
    /// The values once more if they decrease somewhere. The lines are drawn as free curves then.
    pub curve: Option<Arc<Series>>,
    /// Typical distance between samples.
    pub step: f64,
    /// Decimals of the numbers in the file.
    pub decimals: u8,
    pub note: Option<String>,
    /// The file spells out UTC offsets.
    pub zoned: bool,
    /// Times jump back somewhere in the file.
    pub turned: bool,
    /// Where the clock was set back, in seconds, if time goes on there.
    pub jumps: Vec<(f64, f64)>,
}

impl XAxis {
    /// Whether the values never decrease.
    pub fn sorted(&self) -> bool {
        self.curve.is_none()
    }
}

#[derive(Clone, PartialEq, Debug)]
pub enum Source {
    Column(usize),
    Formula(String),
}

pub struct Lane {
    pub bit: Option<u8>,
    pub runs: Runs,
}

pub struct Cache {
    pub series: Series,
    pub lanes: Vec<Lane>,
    /// Distinct values of a state channel, for stable colours.
    pub states: Vec<f64>,
    /// Every bit of values that are too large for `series`.
    exact: Option<Arc<Vec<u64>>>,
}

impl Cache {
    /// Whether a lane is only ever on or off.
    pub fn is_switch(&self, lane: &Lane) -> bool {
        lane.bit.is_some() || self.states.iter().all(|v| *v == 0.0 || *v == 1.0)
    }

    /// The bits of the value at a row.
    #[inline(always)]
    fn register(&self, row: usize) -> u64 {
        self.exact.as_ref().map_or_else(|| series::register(self.series.values.at(row)), |e| e[row])
    }

    /// Goes on with the values of a column, of which those from row `from` on are new. False if that needs other
    /// lanes, so that all has to be computed again.
    fn grow(&mut self, c: &Channel, values: Arc<Numbers>, exact: Option<Arc<Vec<u64>>>, from: usize) -> bool {
        let sparse = self.series.sparse;
        self.series.grow(values, from);
        self.exact = exact;
        if self.series.sparse != sparse {
            return false;
        }
        let mut lanes = std::mem::take(&mut self.lanes);
        let values = &self.series.values;
        match c.style {
            Style::Bits => {
                let exact = self.exact.as_ref().map(|e| &e[..]);
                let used = series::used(values, exact, from);
                let known = |b: u8| lanes.iter().any(|l| l.bit == Some(b));
                let wanted = |b: u8| c.bits.is_empty() || c.bits.contains_key(&b);
                if (0..64).any(|b| used >> b & 1 == 1 && wanted(b) && !known(b)) {
                    return false;
                }
                let mut runs: Vec<_> = lanes.iter_mut().map(|l| (l.bit, &mut l.runs)).collect();
                series::grow_bits(&mut runs, values, exact, from, sparse);
            }
            Style::State | Style::Events => {
                let state = c.style == Style::State;
                for lane in &mut lanes {
                    let before = lane.runs.value.len();
                    lane.runs.grow(values, from, state && sparse);
                    for v in lane.runs.value[before..].iter().filter(|v| state && !v.is_nan()) {
                        if let Err(at) = self.states.binary_search_by(|s| s.total_cmp(v)) {
                            self.states.insert(at, *v);
                        }
                    }
                }
            }
            _ => {}
        }
        self.lanes = lanes;
        true
    }
}

#[derive(Clone)]
pub struct Channel {
    pub source: Source,
    pub name: String,
    /// The name from the config in every language. Formulas may use any of them.
    names: Option<Text>,
    pub unit: String,
    pub style: Style,
    /// `None`: listed under “Other columns”.
    pub plot: Option<usize>,
    pub side: Side,
    pub ink: Ink,
    pub decimals: Option<u8>,
    pub lookup: Option<String>,
    pub bits: BTreeMap<u8, BitDetails>,
    pub visible: bool,
    /// It was visible until another one was shown alone.
    set_aside: bool,
    pub cache: Option<Result<Arc<Cache>, String>>,
}

impl Channel {
    pub fn shown(&self) -> Option<&Arc<Cache>> {
        self.cache.as_ref()?.as_ref().ok().filter(|_| self.visible)
    }

    fn column(&self) -> Option<usize> {
        match self.source {
            Source::Column(i) => Some(i),
            Source::Formula(_) => None,
        }
    }

    pub fn error(&self) -> Option<&str> {
        self.cache.as_ref()?.as_ref().err().map(String::as_str)
    }

    /// A formula in which nothing has been typed.
    pub fn is_blank(&self) -> bool {
        matches!(&self.source, Source::Formula(f) if f.trim().is_empty())
    }

    /// Whether the user would see no difference in the settings.
    fn same(&self, o: &Self) -> bool {
        let place = |c: &Self| (c.plot, c.side, c.visible, c.style, c.ink, c.decimals);
        let texts = self.name == o.name && self.unit == o.unit && self.lookup == o.lookup && self.bits == o.bits;
        self.source == o.source && place(self) == place(o) && texts
    }

    fn without_values(&self) -> Self {
        Self { cache: None, ..self.clone() }
    }

    /// The value to show at a row. Events only count where they happen.
    pub fn at(&self, row: usize) -> f64 {
        match self.shown() {
            Some(c) if self.style == Style::Events => c.series.values.get(row).unwrap_or(f64::NAN),
            Some(c) => c.series.at(row),
            None => f64::NAN,
        }
    }

    /// The bits of the value to show at a row, if there is one.
    pub fn register(&self, row: usize) -> Option<u64> {
        let c = self.shown()?;
        c.series.held(row).map(|row| c.register(row))
    }

    pub fn bit_name(&self, bit: u8) -> String {
        let name = self.bits.get(&bit).and_then(|b| b.name.as_ref()).map(Text::get);
        name.filter(|n| !n.is_empty()).map_or_else(|| format!("{} · bit {bit}", self.name), str::to_owned)
    }

    /// What a bit means while it is set or not, if the config says so.
    pub fn bit_state(&self, bit: u8, set: bool) -> Option<&str> {
        let b = self.bits.get(&bit)?;
        if set { &b.on } else { &b.off }.as_ref().map(Text::get)
    }

    /// The colour of a lane, which may be the one of a bit.
    pub fn lane_ink(&self, bit: Option<u8>) -> Ink {
        let own = bit.and_then(|b| self.bits.get(&b)?.color.as_deref()).and_then(Ink::parse);
        own.unwrap_or(self.ink)
    }

    /// The names of the bits that have no lane because they are never set.
    pub fn unset_bits(&self) -> Vec<String> {
        let Some(c) = self.shown().filter(|_| self.style == Style::Bits) else { return Vec::new() };
        self.bits.keys().filter(|b| c.lanes.iter().all(|l| l.bit != Some(**b))).map(|b| self.bit_name(*b)).collect()
    }

    pub fn on(&self, plot: usize) -> bool {
        self.plot == Some(plot)
    }
}

#[derive(Clone, Default)]
pub struct Axis {
    pub label: Option<Text>,
    /// Limits from the config, used when the view is reset.
    pub fixed: (Option<f64>, Option<f64>),
    pub ignore_outliers: bool,
    pub view: Range,
    /// The user panned or zoomed this axis.
    pub manual: bool,
}

#[derive(Clone)]
pub struct Plot {
    pub height: f32,
    pub hidden: bool,
    pub axes: [Axis; 2],
}

impl Default for Plot {
    fn default() -> Self {
        Self { height: 1.0, hidden: false, axes: Default::default() }
    }
}

impl Plot {
    /// Whether they are set up alike, wherever the user has zoomed to.
    fn same(&self, o: &Self) -> bool {
        let axis = |a: &Axis| (a.label.clone(), a.fixed, a.ignore_outliers);
        (self.height, self.hidden) == (o.height, o.hidden)
            && self.axes.each_ref().map(axis) == o.axes.each_ref().map(axis)
    }
}

pub struct Doc {
    pub path: PathBuf,
    /// The name of the sheet, or of the file in an archive.
    pub part: Option<String>,
    /// The file has other tables than this one.
    pub several: bool,
    pub file: String,
    pub table: Table,
    pub columns: Vec<String>,
    /// How many files the rows are from.
    pub joined: usize,
    /// What each column has of the rows of joined files.
    shares: Vec<Share>,
    stats: Vec<Stats>,
    pub x: Option<XAxis>,
    pub channels: Vec<Channel>,
    pub plots: Vec<Plot>,
    lookups: BTreeMap<String, HashMap<i64, Entry>>,
    pub configs: Vec<Config>,
    /// How to read the times: as the config says, until changed by hand.
    pub time: TimeConfig,
    /// The config in use, or an empty one for the automatic layout.
    pub config: Config,
    /// The server that the rows are from, if it was no file.
    pub feed: Option<Box<crate::source::Feed>>,
    /// The folder of which this is a part.
    pub folder: Option<Box<Folder>>,
    /// The rows are still arriving, and the last column has the times at which they did.
    pub live: bool,
    /// Where the file ended, if rows that are added to it can be read on their own.
    pub end: Option<End>,
    /// The user has chosen the x axis.
    chose_x: bool,
    /// The user has chosen the config, or none.
    chose_config: bool,
    /// How many rows there were when the plots were laid out, and what each column looked like.
    laid_out: (usize, Vec<Look>),
    pub messages: Vec<String>,
    /// What is good to know, but no problem.
    pub remarks: Vec<String>,
    pub load_time: Duration,
    /// The channels as laid out at first, to tell whether the user changed them.
    untouched: (Vec<Channel>, Vec<Plot>),
    pub view: Range,
    /// Bumped whenever cached drawings may be stale.
    pub revision: u64,
    /// The values of the channels are computed later.
    waiting: bool,
}

// ---------------------------------------------------------------- x axis

/// `zone` is that of times which do not tell it.
fn build_x(t: &Table, stats: &[Stats], source: XSource, time: &TimeConfig, zone: Zone) -> Result<XAxis, String> {
    let mut x = XAxis {
        source,
        name: "Row".into(),
        unit: String::new(),
        kind: XKind::Number,
        values: Arc::default(),
        order: None,
        curve: None,
        step: 1.0,
        decimals: 0,
        note: None,
        zoned: false,
        turned: false,
        jumps: Vec::new(),
    };
    match source {
        XSource::Row => {}
        XSource::Column(i) => {
            x.name = t.columns[i].name.clone();
            x.unit = t.columns[i].unit.clone().unwrap_or_default();
        }
        XSource::DateClock(d, c) => x.name = format!("{} {}", t.columns[d].name, t.columns[c].name),
    }
    let Some(times) = times(t, stats, source)? else {
        let XSource::Column(i) = source else {
            x.values = Arc::new(Numbers::counting(t.rows));
            return Ok(x);
        };
        let Data::Number(v) = &t.columns[i].data else { return Err(format!("“{}” cannot be an x axis", x.name)) };
        x.decimals = t.columns[i].decimals;
        x.values = v.clone();
        if stats[i].filled < v.len() {
            // Rows without a finite x cannot be placed, and would hide an ordered axis.
            let keep: Vec<u32> = (0..).zip(v.iter()).filter(|(_, v)| v.is_finite()).map(|(i, _)| i).collect();
            (x.values, x.order) = (Arc::new(v.pick(&keep)), Some(keep));
        }
        x.curve = (!x.values.is_sorted()).then(|| Arc::new(Series::new(x.values.clone())));
        x.step = median_step(&x.values);
        return Ok(x);
    };
    if matches!(source, XSource::Column(i) if matches!(t.columns[i].data, Data::Number(_))) {
        x.unit.clear();
    }
    let dated = times.dated;
    x.zoned = times.offset.is_some();
    let zone = time.zone.filter(|_| dated).unwrap_or(times.offset.map_or(zone, Zone::Fixed));
    let placed = place(times, time.shift.filter(|_| dated).map_or(0, |s| s.0), time.backwards);
    x.kind = XKind::Time { base_ns: placed.base_ns, zone, dated };
    x.step = median_step(&placed.values);
    x.values = Arc::new(placed.values);
    (x.order, x.turned, x.jumps, x.note) = (placed.order, placed.turned, placed.jumps, placed.note);
    Ok(x)
}

/// Drops leading `a.b.` path parts as long as the names stay unique.
fn short_names(names: &[String]) -> Vec<String> {
    let tail = |n: &str, parts: usize| -> String {
        let is_path = !n.contains(' ') && !n.starts_with('.') && !n.ends_with('.');
        let cut = n.char_indices().rev().filter(|(_, c)| matches!(c, '.' | '/')).nth(parts - 1);
        cut.filter(|_| is_path).map_or(n, |(i, _)| &n[i + 1..]).to_owned()
    };
    (0..names.len())
        .map(|i| {
            (1..6)
                .map(|p| (tail(&names[i], p), p))
                .find(|(t, p)| {
                    t.len() >= 3 && names.iter().enumerate().all(|(j, n)| j == i || (tail(n, *p) != *t && n != t))
                })
                .map_or_else(|| names[i].clone(), |(t, _)| t)
        })
        .collect()
}

// ---------------------------------------------------------------- groups for the automatic layout

/// The part of its axis that a channel should at least fill. One that moves less hardly changes.
const ENOUGH: f64 = 1.0 / 50.0;

/// Channels that share a y axis.
struct Group {
    /// Only groups of the same kind can be merged.
    kind: String,
    members: Vec<usize>,
    range: Range,
    /// The smallest span that has to stay readable.
    least: f64,
}

impl Group {
    fn new(kind: String, member: usize, range: Range) -> Self {
        Self { kind, members: vec![member], range, least: range.1 - range.0 }
    }

    /// The part of a common axis that the smallest span would fill.
    fn fit(&self, o: &Self) -> f64 {
        let span = self.range.1.max(o.range.1) - self.range.0.min(o.range.0);
        let fit = self.least.min(o.least) / span;
        let possible = self.kind == o.kind && !self.members.is_empty() && !o.members.is_empty();
        if possible && fit.is_finite() { fit } else { 0.0 }
    }
}

/// Merges the two groups that fit best, again and again, while there are more than `most` groups and the
/// fit is at least `limit`.
fn merge(groups: &mut Vec<Group>, most: usize, limit: f64) {
    let best = |groups: &[Group], i: usize| {
        let fits = (0..groups.len()).filter(|j| *j != i).map(|j| (groups[i].fit(&groups[j]), j));
        fits.max_by(|a, b| a.0.total_cmp(&b.0)).unwrap_or((0.0, i))
    };
    let mut partners: Vec<(f64, usize)> = (0..groups.len()).map(|i| best(groups, i)).collect();
    for _ in most..groups.len() {
        let pairs = partners.iter().enumerate().map(|(i, (fit, j))| (*fit, i, *j));
        let Some((_, i, j)) = pairs.max_by(|a, b| a.0.total_cmp(&b.0)).filter(|p| p.0 >= limit) else { break };
        // The first one keeps its place, so that groups stay in the order of the file.
        let (i, j) = (i.min(j), i.max(j));
        let other = std::mem::take(&mut groups[j].members);
        let (range, least) = (groups[j].range, groups[j].least);
        let g = &mut groups[i];
        g.members.extend(other);
        g.range = (g.range.0.min(range.0), g.range.1.max(range.1));
        g.least = g.least.min(least);
        for k in 0..groups.len() {
            if k == i || k == j || partners[k].1 == i || partners[k].1 == j {
                // Merging never improves a fit, so one that is as good as before is still the best.
                let same = groups[k].fit(&groups[i]);
                partners[k] = if k != i && same >= partners[k].0 { (same, i) } else { best(groups, k) };
            }
        }
    }
    groups.retain(|g| !g.members.is_empty());
    groups.iter_mut().for_each(|g| g.members.sort_unstable());
}

// ---------------------------------------------------------------- document

/// A channel with the name of its column; none for a formula.
type NamedChannel = (Option<String>, Channel);

/// How the user arranged the channels of a file.
/// What decides how a column is shown: whether its value has changed yet, and 0 for states, 1 for bits, 2 for steps and
/// 3 for lines.
type Look = (bool, u8);

pub struct Arrangement {
    config: Config,
    /// The channels and plots, if they differ from what `config` says.
    edited: Option<(Vec<NamedChannel>, Vec<Plot>)>,
    x: Option<Vec<String>>,
    time: TimeConfig,
}

impl Arrangement {
    /// How the file is read, and the columns of the x axis.
    pub fn csv(&self) -> &Overrides {
        &self.config.csv
    }

    pub fn x(&self) -> Option<&[String]> {
        self.x.as_deref()
    }

    /// Follows columns that had only numbers, and have names now.
    fn rename(&mut self, old: &[String], new: &[String]) {
        let numbered = |(i, name): (usize, &String)| name == &format!("Column {}", i + 1) || name == &new[i];
        if old == new || old.len() != new.len() || !old.iter().enumerate().all(numbered) {
            return;
        }
        let renamed = |name: &String| old.iter().position(|o| o == name).map_or(name, |i| &new[i]).clone();
        for name in self.x.iter_mut().flatten() {
            *name = renamed(name);
        }
        for (column, c) in self.edited.iter_mut().flat_map(|e| &mut e.0) {
            if let Some(name) = column {
                *name = renamed(name);
                c.name = renamed(&c.name);
            }
            if let Source::Formula(f) = &mut c.source {
                for (old, new) in old.iter().zip(new) {
                    *f = f.replace(&format!("\"{old}\""), &format!("\"{new}\""));
                }
            }
        }
    }
}

/// Where the config for a file comes from.
pub enum Open {
    /// The one that matches best.
    Matching,
    Config(PathBuf),
    /// Without a config.
    Automatic,
    /// The file was open already.
    Again(Box<Arrangement>),
}

/// The files, with those that are in folders among them.
pub fn with_folders(inputs: &[Input]) -> std::io::Result<Vec<Input>> {
    let mut all: Vec<Input> = Vec::new();
    for input in inputs {
        let of_folder = if input.path.is_dir() { tables_in(&input.path)? } else { Vec::new() };
        let files = if input.path.is_dir() { Vec::new() } else { vec![input.clone()] };
        let files = files.into_iter().chain(of_folder.into_iter().map(Input::from));
        let files: Vec<_> = files.filter(|f| !all.contains(f)).collect();
        all.extend(files);
    }
    Ok(all)
}

/// The reason in plain words.
#[cfg(not(target_arch = "wasm32"))]
fn explain(e: std::io::Error) -> Failure {
    let text = match e.kind() {
        std::io::ErrorKind::NotFound => "The file does not exist.".into(),
        std::io::ErrorKind::PermissionDenied => "You have no permission to read this file.".into(),
        std::io::ErrorKind::IsADirectory => "This is a folder.".into(),
        _ => e.to_string(),
    };
    Failure { text, unreadable: true }
}

/// Everything but the content of the files that a document depends on.
pub struct Plan<'h> {
    path: PathBuf,
    how: &'h Open,
    configs: Vec<Config>,
    messages: Vec<String>,
    /// Those that a file may get.
    chosen: Vec<Config>,
    /// What to load the files with.
    pub choice: Choice,
}

impl<'h> Plan<'h> {
    pub fn new(path: &Path, how: &'h Open) -> Result<Self, String> {
        let (configs, messages) = config::available(Some(path));
        let (chosen, always) = match how {
            Open::Matching => (configs.clone(), false),
            Open::Config(p) => (vec![Config::load(p)?], true),
            Open::Automatic => (Vec::new(), false),
            Open::Again(a) => {
                let time = TimeConfig { backwards: a.time.backwards, ..a.config.time.clone() };
                (vec![Config { time, ..a.config.clone() }], true)
            }
        };
        let choice = Choice { rules: chosen.iter().map(Config::loading).collect(), always };
        Ok(Self { path: path.to_owned(), how, configs, messages, chosen, choice })
    }

    /// Makes a document, of which `finish` has to compute the channels. It may be a part of a `folder`.
    pub fn document(&self, l: Loaded, start: Instant, folder: Option<Box<Folder>>) -> Doc {
        let config = match self.how {
            Open::Again(a) => a.config.clone(),
            _ => l.config.map(|i| self.chosen[i].clone()).unwrap_or_default(),
        };
        let files = (l.joined, l.shares);
        let configs = self.configs.clone();
        let mut doc = Doc { folder, ..Doc::raw(self.path.clone(), l.file, (l.table, l.stats), configs, files, false) };
        doc.apply(config);
        (doc.part, doc.several, doc.end) = (l.part, l.several, l.end);
        if let Open::Again(a) = self.how {
            doc.restore(a);
        }
        doc.messages.extend(self.messages.iter().cloned());
        doc.load_time = start.elapsed();
        doc
    }
}

/// The tables in a folder. If it has several kinds of files, these are the ones that come first in the list of
/// endings, since a text next to CSV files is rather a note.
pub fn tables_in(dir: &Path) -> std::io::Result<Vec<PathBuf>> {
    let kind = |path: &Path| {
        let name = name_of(path).to_lowercase();
        // Old logs are often packed, unlike the current one. A spreadsheet that is open has a file with “~$”, too.
        let ending = name.trim_end_matches(".gz").trim_end_matches(".zst").rsplit_once('.').unwrap_or(("", &name)).1;
        let kind = formats::ENDINGS.iter().position(|e| *e == ending);
        kind.filter(|_| !name.starts_with('.') && !name.starts_with("~$") && path.is_file())
    };
    let entries = std::fs::read_dir(dir)?.filter_map(|e| Some(e.ok()?.path()));
    let mut files: Vec<_> = entries.filter_map(|path| Some((kind(&path)?, path))).collect();
    files.sort();
    let first = files.first().map(|f| f.0);
    Ok(files.into_iter().filter(|f| Some(f.0) == first).map(|f| f.1).collect())
}

impl Doc {
    /// Opens the tables of a file.
    #[cfg(test)]
    pub fn open(input: &Input, how: &Open) -> Result<Vec<Self>, Failure> {
        Self::open_files(std::slice::from_ref(input), false, how)
    }

    /// Opens the tables of a file, or joins those of all files or of a folder into one document.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn open_files(inputs: &[Input], join: bool, how: &Open) -> Result<Vec<Self>, Failure> {
        let start = Instant::now();
        let folder = inputs.len() != 1 || inputs[0].path.is_dir();
        let inputs = if folder { with_folders(inputs).map_err(explain)? } else { inputs.to_vec() };
        if inputs.is_empty() {
            return Err("This folder has no files with tables.".to_owned().into());
        }
        let open = |i: usize| {
            let file = source::open(&inputs[i].path).map_err(|e| explain(e).text);
            // A folder may have more files than can be open at once.
            file.iter().filter(|_| inputs.len() > 1).for_each(|f| f.rest());
            (inputs[i].clone(), file)
        };
        Self::read(par::map(inputs.len(), open), join || folder, how, start)
    }

    /// Reads files whose loading began at `start`.
    pub fn read(files: Vec<File>, join: bool, how: &Open, start: Instant) -> Result<Vec<Self>, Failure> {
        let path = files.first().map(|f| f.0.path.clone()).unwrap_or_default();
        let plan = Plan::new(&path, how)?;
        let loaded = load::load(files, join, &plan.choice)?;
        let mut docs: Vec<_> = loaded.into_iter().map(|l| plan.document(l, start, None)).collect();
        for d in &mut docs {
            d.finish();
            d.load_time = start.elapsed();
        }
        Ok(docs)
    }

    /// Makes a document of all that a stream has sent so far; none if there are no rows yet. It takes over what the
    /// user changed in the `old` one.
    pub fn stream(lines: &mut Lines, path: &Path, how: &Open, old: Option<&Self>) -> Result<Option<Self>, String> {
        let Some(mut table) = lines.table() else { return Ok(None) };
        let (configs, messages) = config::available(Some(path));
        let file = name_of(path);
        let names: Vec<_> = table.columns.iter().map(|c| c.name.clone()).collect();
        let mut kept = old.map(Self::arrangement);
        let config = match (&kept, old) {
            // With other columns, another config may match.
            (Some(a), Some(d))
                if a.edited.is_some() || a.config != Config::default() || d.chose_config || d.columns == names =>
            {
                a.config.clone()
            }
            _ => match how {
                Open::Matching => {
                    config::choose(&configs, &file, &names).map(|i| configs[i].clone()).unwrap_or_default()
                }
                Open::Config(p) => Config::load(p)?,
                Open::Automatic => Config::default(),
                Open::Again(a) => a.config.clone(),
            },
        };
        if lines.set(&config.csv) {
            match lines.table() {
                Some(t) => table = t,
                None => return Ok(None),
            }
        }
        let mut doc = Self::new(path.to_owned(), file, table, config, configs, (1, Vec::new()), true);
        if let (Some(a), Some(old)) = (&mut kept, old) {
            // With more rows, another column may turn out to be the time.
            a.x = a.x.take().filter(|_| old.chose_x);
            a.rename(&old.columns, &names);
            doc.restore(a);
            doc.resume(old);
            (doc.chose_x, doc.chose_config) = (old.chose_x, old.chose_config);
        }
        doc.messages.extend(messages);
        Ok(Some(doc))
    }

    /// `files` is how many files the table is from, and what its columns have of it.
    fn new(
        path: PathBuf,
        file: String,
        table: Table,
        config: Config,
        configs: Vec<Config>,
        files: (usize, Vec<Share>),
        live: bool,
    ) -> Self {
        let stats = statistics(&table);
        let mut doc = Self::raw(path, file, (table, stats), configs, files, live);
        doc.waiting = false;
        doc.apply(config);
        doc
    }

    /// Nothing but the rows. The values of the channels wait for `finish`.
    fn raw(
        path: PathBuf,
        file: String,
        (table, stats): (Table, Vec<Stats>),
        configs: Vec<Config>,
        files: (usize, Vec<Share>),
        live: bool,
    ) -> Self {
        Self {
            path,
            part: None,
            several: false,
            file,
            columns: table.columns.iter().map(|c| c.name.clone()).collect(),
            table,
            joined: files.0,
            shares: files.1,
            stats,
            x: None,
            channels: Vec::new(),
            plots: Vec::new(),
            lookups: BTreeMap::new(),
            configs,
            config: Config::default(),
            time: TimeConfig::default(),
            feed: None,
            folder: None,
            live,
            end: None,
            chose_x: false,
            chose_config: false,
            laid_out: Default::default(),
            messages: Vec::new(),
            remarks: Vec::new(),
            load_time: Duration::ZERO,
            untouched: Default::default(),
            view: (0.0, 1.0),
            revision: 0,
            waiting: true,
        }
    }

    /// Computes the values of all channels.
    pub fn finish(&mut self) {
        self.waiting = false;
        self.refresh();
    }

    /// About how many bytes that takes for the next one.
    #[cfg(target_arch = "wasm32")]
    pub fn next_size(&self) -> u64 {
        let (Some(i), Some(x)) = (self.missing().next(), &self.x) else { return 0 };
        let (rows, c) = (x.values.len() as u64, &self.channels[i]);
        let stats = c.column().map(|c| self.stats[c]);
        let shared = c.column().is_some_and(|c| plain_values(&self.table.columns[c].data).is_some());
        let copy = if shared && x.order.is_none() { 0 } else { 8 };
        let lanes = match c.style {
            Style::Bits => stats.map_or(16, |s| 64 - (s.max as u64).leading_zeros() as u64).clamp(1, 16),
            Style::State | Style::Events => 1,
            _ => 0,
        };
        // Each change has a row and a value, in vectors that may be twice as large as they need to be.
        rows * (copy + 1) + lanes * stats.map_or(rows, |s| s.changes as u64) * 24
    }

    /// The same for only one of them. False if nothing was left to do.
    #[cfg(target_arch = "wasm32")]
    pub fn finish_one(&mut self) -> bool {
        let Some(i) = self.missing().next().filter(|_| self.x.is_some()) else {
            self.waiting = false;
            return false;
        };
        self.channels[i].cache = Some(self.compute(i).map(Arc::new));
        true
    }

    /// The channels that lack their values.
    fn missing(&self) -> impl Iterator<Item = usize> {
        (0..self.channels.len()).filter(|i| self.channels[*i].visible && self.channels[*i].cache.is_none())
    }

    /// Lays out the file as `config` says; an empty config means the automatic layout.
    pub fn apply(&mut self, config: Config) {
        self.messages.clone_from(&self.table.notes);
        self.remarks.clear();
        for c in self.table.columns.iter().filter(|c| c.bad > 0) {
            self.messages.push(format!(
                "{}: {} cells are not {}",
                c.name,
                c.bad,
                match c.data {
                    Data::Time { .. } => "timestamps",
                    _ => "numbers",
                }
            ));
        }
        let wanted = config.x.as_deref().and_then(|x| find_columns(x, &self.columns).first().copied());
        if let (Some(x), None) = (&config.x, wanted) {
            self.messages.push(format!("The config wants “{x}” as x axis, but the file has no such column"));
        }
        let source = wanted.map(XSource::Column).or_else(|| self.detect_x());
        self.time = config.time.clone();
        self.x = source.and_then(|s| self.build_x(s).ok());
        self.chose_x = false;
        self.lookups = config
            .lookups
            .iter()
            .map(|(k, t)| {
                let table = t.iter().filter_map(|(c, e)| Some((config::code(c)?, e.clone()))).collect();
                (k.clone(), table)
            })
            .collect();
        self.config = config;
        self.layout();
        self.refresh();
        self.view = self.loaded_view();
    }

    fn detect_x(&self) -> Option<XSource> {
        if !self.live {
            return detect_x(&self.table, &self.stats);
        }
        // The time of arrival says more than a clock without a date.
        let is_clock = |s: &XSource| match s {
            XSource::Column(i) => matches!(self.table.columns[*i].data, Data::Time { stamp: Stamp::Clock, .. }),
            _ => false,
        };
        let received = self.table.columns.len() - 1;
        let own = detect_time(&self.table, &self.stats, received).filter(|s| !is_clock(s));
        Some(own.unwrap_or(XSource::Column(received)))
    }

    fn build_x(&self, source: XSource) -> Result<XAxis, String> {
        let received = self.live && source == XSource::Column(self.table.columns.len() - 1);
        // Which files are loaded must not change the times of the others.
        let sorted = self.folder.as_ref().map(|_| Backwards::Sort);
        let time = TimeConfig { backwards: sorted.or(self.time.backwards), ..self.time.clone() };
        build_x(&self.table, &self.stats, source, &time, if received { Zone::Local } else { Zone::UTC })
    }

    fn looks(&self) -> Vec<Look> {
        let kind = |style: Style| match style {
            Style::State | Style::Events => 0,
            Style::Bits => 1,
            Style::Step => 2,
            Style::Line => 3,
        };
        (0..self.columns.len()).map(|i| (self.stats[i].changes > 0, kind(self.auto_style(i)))).collect()
    }

    /// Whether a column would be shown in another way now: it is not constant any more, or has more values than before.
    pub fn looks_different(&self) -> bool {
        let now = self.looks();
        now.iter().zip(&self.laid_out.1).any(|(now, was)| now.0 && !was.0 && !self.live || now.1 > was.1)
    }

    /// Takes over a config that the user has chosen.
    pub fn choose(&mut self, config: Config) {
        self.apply(config);
        self.chose_config = true;
    }

    /// Adds the rows that were appended to the file. False if it has to be read as a whole.
    pub fn append(&mut self, lines: &[u8], end: End) -> bool {
        let more = self.table.more(lines, self.table.columns.len(), &self.config.csv);
        // The messages count the cells that do not fit. And with twice as many rows, all may look different.
        let few = |m: &Table| self.table.rows + m.rows >= 2 * self.laid_out.0;
        let good = more.filter(|m| m.columns.iter().all(|c| c.bad == 0) && !few(m));
        let done = good.is_some_and(|m| m.rows == 0 || self.grow(m) && !self.looks_different());
        self.end = done.then_some(end);
        done
    }

    /// Adds rows at the end, for which only what is new is computed. A view that reaches the end goes along. False if
    /// they do not simply go on where the others end; nothing has changed then.
    pub fn grow(&mut self, more: Table) -> bool {
        let Some(x) = &self.x else { return false };
        if self.joined > 1 || x.order.is_some() || x.turned || !x.sorted() {
            return false;
        }
        let from = self.table.rows;
        let shared = matches!((x.kind, x.source), (XKind::Number, XSource::Column(_)));
        let new: Vec<f64> = match (x.kind, x.source) {
            (_, XSource::Row) => (from..from + more.rows).map(|i| i as f64).collect(),
            (XKind::Number, XSource::Column(i)) => match &more.columns[i].data {
                Data::Number(v) => v.to_vec(),
                _ => return false,
            },
            (XKind::Time { base_ns, .. }, source) => {
                let Ok(Some(t)) = times(&more, &self.stats, source) else { return false };
                if t.ns.contains(&i64::MIN) {
                    return false;
                }
                let shift = self.time.shift.filter(|_| t.dated).map_or(0, |s| s.0);
                let at = |ns: &i64| ns.saturating_add(shift).saturating_sub(base_ns) as f64 / SEC as f64;
                t.ns.iter().map(at).collect()
            }
            _ => return false,
        };
        let last = x.values.last().unwrap_or(f64::NEG_INFINITY);
        if !new.iter().all(|v| v.is_finite()) || !new.is_sorted() || new.first().is_some_and(|v| *v < last) {
            return false;
        }
        let was = self.full_view();

        // The table shares its values with the channels. It can only go on with them, instead of making a copy, once it
        // is the only one that has them.
        let take = |c: &mut Channel| {
            let cache = c.cache.take().filter(|_| c.visible && matches!(c.source, Source::Column(_)));
            let mut cache = Arc::into_inner(cache?.ok()?)?;
            (cache.series.values, cache.exact) = (Arc::default(), None);
            Some(cache)
        };
        let caches: Vec<Option<Cache>> = self.channels.iter_mut().map(take).collect();
        if shared {
            self.x.as_mut().unwrap().values = Arc::default();
        }
        self.table.extend(more);
        extend_statistics(&mut self.stats, &self.table, from);
        let values = match self.x.as_ref().unwrap().source {
            XSource::Column(i) if shared => Some(self.column(i)),
            _ => None,
        };
        let x = self.x.as_mut().unwrap();
        match values {
            Some(v) => x.values = v,
            None => Arc::make_mut(&mut x.values).extend(new),
        }
        // A hundredth more can hardly change it.
        let part = |rows: usize| rows >> rows.max(1).ilog2().saturating_sub(6);
        if part(from) != part(x.values.len()) {
            x.step = median_step(&x.values);
        }
        if let (XKind::Number, XSource::Column(i)) = (x.kind, x.source) {
            x.decimals = self.table.columns[i].decimals;
        }
        for (i, cache) in caches.into_iter().enumerate() {
            let (Some(mut cache), Some(column)) = (cache, self.channels[i].column()) else { continue };
            let exact = self.exact(column).filter(|_| self.channels[i].style == Style::Bits);
            if cache.grow(&self.channels[i], self.column(column), exact, from) {
                self.channels[i].cache = Some(Ok(Arc::new(cache)));
            }
        }
        self.refresh();
        let full = self.full_view();
        if self.view == was {
            self.view = full;
        } else if self.view.1 >= was.1 {
            // Rounding must not leave the end just out of view.
            let by = full.1 - was.1;
            self.view = (self.view.0 + by, (self.view.1 + by).max(full.1));
        }
        true
    }

    /// Whether the view goes along with new rows.
    pub fn follows(&self) -> bool {
        self.view.1 >= self.full_view().1
    }

    /// What to restore when the file is read again. Columns go by their names, since they may move.
    pub fn arrangement(&self) -> Arrangement {
        let (channels, plots) = &self.untouched;
        let same = (self.channels.len(), self.plots.len()) == (channels.len(), plots.len())
            && self.channels.iter().zip(channels).all(|(a, b)| a.same(b))
            && self.plots.iter().zip(plots).all(|(a, b)| a.same(b));
        let column = |c: &Channel| match c.source {
            Source::Column(i) => Some(self.columns[i].clone()),
            Source::Formula(_) => None,
        };
        let channels = || self.channels.iter().map(|c| (column(c), c.without_values())).collect();
        Arrangement {
            config: self.config.clone(),
            // Other files of a folder must not look different.
            edited: (!same || self.folder.is_some()).then(|| (channels(), self.plots.clone())),
            x: self.x_names(),
            time: self.time.clone(),
        }
    }

    /// The columns of the x axis; none for the row number.
    fn x_names(&self) -> Option<Vec<String>> {
        let columns = match self.x.as_ref()?.source {
            XSource::Row => vec![],
            XSource::Column(i) => vec![i],
            XSource::DateClock(d, c) => vec![d, c],
        };
        Some(columns.into_iter().map(|i| self.columns[i].clone()).collect())
    }

    /// The same with another arrangement, which may have another config.
    pub fn arranged(mut self, a: &Arrangement) -> Self {
        if self.config != a.config {
            self.apply(a.config.clone());
        }
        self.restore(a);
        self
    }

    fn restore(&mut self, a: &Arrangement) {
        if a.time != self.time {
            self.set_time(a.time.clone());
        }
        let find = |name: &String| self.columns.iter().position(|c| c == name);
        let x = a.x.as_ref().filter(|names| Some(*names) != self.x_names().as_ref());
        let source = x.and_then(|names| match names.as_slice() {
            [] => Some(XSource::Row),
            [i] => Some(XSource::Column(find(i)?)),
            [d, c, ..] => Some(XSource::DateClock(find(d)?, find(c)?)),
        });
        if let Some(s) = source {
            self.set_x(s);
        }
        let Some((channels, plots)) = &a.edited else { return };
        let find = |name: &String| self.columns.iter().position(|c| c == name);
        let mut kept = Vec::new();
        for (column, c) in channels {
            let source = match column {
                Some(name) => find(name).map(Source::Column),
                None => Some(c.source.clone()),
            };
            kept.extend(source.map(|source| Channel { source, ..c.clone() }));
        }
        // Columns that are new in the file wait to be switched on.
        let fresh = self.channels.iter().filter(|c| matches!(c.source, Source::Column(_)));
        let fresh: Vec<_> = fresh.filter(|c| kept.iter().all(|k: &Channel| k.source != c.source)).collect();
        let fresh: Vec<_> =
            fresh.iter().map(|c| Channel { plot: None, visible: false, ..c.without_values() }).collect();
        kept.extend(fresh);
        (self.channels, self.plots) = (kept, plots.clone());
        self.prune();
        self.refresh();
    }

    /// Whether the rows of both could stand below each other on one time axis.
    pub fn joins_with(&self, o: &Doc) -> bool {
        let dated = |d: &Doc| d.x.as_ref().is_some_and(|x| matches!(x.kind, XKind::Time { dated: true, .. }));
        let sorted = |d: &Doc| {
            let mut names = d.columns.clone();
            names.sort();
            names
        };
        dated(self) && dated(o) && sorted(self) == sorted(o)
    }

    /// Takes over the zoom from before the file was read again. A view that reached the end follows it.
    pub fn resume(&mut self, old: &Doc) {
        // Cached drawings of the old data must not be used for this one.
        self.revision = old.revision + 1;
        let (Some(x), Some(before)) = (&self.x, &old.x) else { return };
        if x.sorted() != before.sorted() || self.x_names() != old.x_names() {
            return;
        }
        let shift = match (x.kind, before.kind) {
            (XKind::Time { base_ns: new, .. }, XKind::Time { base_ns: old, .. }) => (old / SEC - new / SEC) as f64,
            _ => 0.0,
        };
        let (full, was) = (self.full_view(), old.full_view());
        // If the times of the other files were not known before, that was not all of the folder.
        let known = old.folder.is_none() || old.goes_by_folder() || old.moments(old.view).is_none();
        if old.view != was || !known {
            // A server is asked for what is in view, which then should not run away.
            let follows = x.sorted() && known && old.view.1 >= was.1 && self.feed.is_none();
            let follow = if follows { full.1 - (was.1 + shift) } else { 0.0 };
            self.view = (old.view.0 + shift + follow, old.view.1 + shift + follow);
        } else {
            self.view = full;
        }
        if self.plots.len() == old.plots.len() {
            for (new, old) in self.plots.iter_mut().zip(&old.plots) {
                for (a, b) in new.axes.iter_mut().zip(&old.axes).filter(|(_, b)| b.manual) {
                    (a.view, a.manual) = (b.view, true);
                }
            }
        }
    }

    /// Chooses the x axis by hand and lays out the plots again.
    pub fn set_x(&mut self, source: XSource) {
        match self.build_x(source) {
            Ok(x) => {
                let automatic = self.x.is_none();
                self.chose_x |= self.x.as_ref().is_none_or(|x| x.source != source);
                self.x = Some(x);
                if automatic {
                    self.layout();
                }
                self.channels.iter_mut().for_each(|c| c.cache = None);
                self.plots.iter_mut().flat_map(|p| &mut p.axes).for_each(|a| a.manual = false);
                self.refresh();
                self.view = self.loaded_view();
            }
            Err(e) => self.messages.push(e),
        }
    }

    /// Reads the times differently, and keeps what is in view if the rows stay in order.
    pub fn set_time(&mut self, time: TimeConfig) {
        let before = std::mem::replace(&mut self.time, time);
        let Some(source) = self.x.as_ref().map(|x| x.source) else { return };
        let view = self.view;
        let axes = |d: &mut Self| -> Vec<bool> { d.plots.iter().flat_map(|p| &p.axes).map(|a| a.manual).collect() };
        let manual = axes(self);
        self.set_x(source);
        if before.backwards == self.time.backwards {
            // The rows are the same, only their times have other names.
            self.view = view;
            self.plots.iter_mut().flat_map(|p| &mut p.axes).zip(manual).for_each(|(a, m)| a.manual = m);
        }
    }

    fn is_x(&self, column: usize) -> bool {
        match self.x.as_ref().map(|x| x.source) {
            Some(XSource::Column(c)) => c == column,
            Some(XSource::DateClock(d, c)) => d == column || c == column,
            _ => false,
        }
    }

    fn auto_style(&self, column: usize) -> Style {
        const REGISTERS: [&str; 5] = ["flags", "bits", "bitmask", "bitfield", "register"];
        const CODES: [&str; 10] =
            ["status", "state", "mode", "error", "fault", "alarm", "warning", "code", "fehler", "zustand"];
        let name = self.columns[column].to_lowercase();
        let has = |words: &[&str]| words.iter().any(|w| name.contains(w));
        let s = &self.stats[column];
        match &self.table.columns[column].data {
            Data::Text { labels, .. } if labels.len() > 40 || s.filled * 4 < self.rows_with(column) => Style::Events,
            Data::Text { .. } => Style::State,
            _ if s.two_state() => Style::State,
            _ if s.integer && s.min >= 0.0 && s.distinct > 2 && (self.table.columns[column].hex || has(&REGISTERS)) => {
                Style::Bits
            }
            _ if s.integer && s.distinct <= 32 && has(&CODES) => Style::State,
            _ if s.integer && s.changes * 10 < s.filled => Style::Step,
            _ => Style::Line,
        }
    }

    fn channel(&self, column: usize, name: &str) -> Channel {
        Channel {
            source: Source::Column(column),
            name: name.to_owned(),
            names: None,
            unit: self.table.columns[column].unit.clone().unwrap_or_default(),
            style: self.auto_style(column),
            plot: None,
            side: Side::Left,
            ink: Ink::series(column),
            decimals: None,
            lookup: None,
            bits: BTreeMap::new(),
            visible: false,
            set_aside: false,
            cache: None,
        }
    }

    fn plottable(&self, column: usize) -> bool {
        plain_values(&self.table.columns[column].data).is_some() && !self.is_x(column)
    }

    fn layout(&mut self) {
        self.arrange_plots();
        self.untouched = (self.channels.iter().map(Channel::without_values).collect(), self.plots.clone());
        self.laid_out = (self.table.rows, self.looks());
    }

    fn arrange_plots(&mut self) {
        let shorts = short_names(&self.columns);
        self.channels.clear();
        self.plots.clear();
        if self.config.channels.is_empty() {
            self.auto_layout(&shorts);
            self.set_up_plots();
        } else {
            self.config_layout(&shorts);
            // They go by the numbers from the config, so this comes before plots without channels are gone.
            self.set_up_plots();
            self.prune();
        }
    }

    /// Takes over what the config says about the plots themselves.
    fn set_up_plots(&mut self) {
        for (plot, c) in self.plots.iter_mut().zip(&self.config.plots) {
            plot.height = c.height.unwrap_or(1.0).clamp(0.1, 10.0);
            plot.hidden = c.visible == Some(false);
            for (axis, c) in plot.axes.iter_mut().zip([&c.left, &c.right]) {
                if let Some(c) = c {
                    axis.label = c.label.clone();
                    axis.fixed = (c.min, c.max);
                    axis.ignore_outliers = c.ignore_outliers;
                }
            }
        }
        self.show_some_plot();
    }

    fn config_layout(&mut self, shorts: &[String]) {
        let mut used = vec![false; self.columns.len()];
        // A config for many devices names more than one of them has.
        let (mut missing, mut inherited) = (Vec::new(), Vec::new());
        let absent = self.absent();
        for (n, c) in self.config.channels.clone().into_iter().enumerate() {
            let found: Vec<Source> = match (&c.column, &c.formula) {
                // It would only report what is missing once more.
                (_, Some(_)) if absent[n] => continue,
                (_, Some(f)) => vec![Source::Formula(f.clone())],
                (Some(names), _) => {
                    let any = match names {
                        Names::One(n) => std::slice::from_ref(n),
                        Names::Any(v) => v,
                    };
                    let hit = any.iter().map(|p| find_columns(p, &self.columns)).find(|h| !h.is_empty());
                    if hit.is_none() {
                        let list = if c.inherited { &mut inherited } else { &mut missing };
                        list.push(any.first().cloned().unwrap_or_default());
                    }
                    hit.into_iter().flatten().filter(|i| self.plottable(*i)).map(Source::Column).collect()
                }
                _ => continue,
            };
            let single = found.len() == 1;
            for source in found {
                let mut ch = match source {
                    Source::Column(i) => {
                        used[i] = true;
                        self.channel(i, &shorts[i])
                    }
                    Source::Formula(_) => Channel { style: Style::Line, ..self.computed(source) },
                };
                if let Some(name) = c.name.as_ref().filter(|_| single) {
                    ch.name = name.get().to_owned();
                    ch.names = Some(name.clone());
                }
                ch.ink = Ink::series(self.channels.len());
                if let Some(color) = &c.color {
                    match Ink::parse(color) {
                        Some(ink) if single => ch.ink = ink,
                        Some(_) => {}
                        None => self.messages.push(format!("Channel {}: unknown colour “{color}”", n + 1)),
                    }
                }
                ch.unit = c.unit.clone().unwrap_or(ch.unit);
                ch.plot = Some(c.plot.unwrap_or(1) - 1);
                ch.side = c.axis.unwrap_or_default();
                ch.decimals = c.decimals;
                ch.lookup = c.lookup.clone();
                ch.bits = c.bits.iter().filter_map(|(k, v)| Some((config::code(k)? as u8, v.details()))).collect();
                for color in ch.bits.values().filter_map(|b| b.color.as_ref()).filter(|c| Ink::parse(c).is_none()) {
                    self.messages.push(format!("Channel {}: unknown colour “{color}”", n + 1));
                }
                ch.style = c.style.unwrap_or(if !ch.bits.is_empty() {
                    Style::Bits
                } else if ch.lookup.is_some() {
                    Style::State
                } else {
                    ch.style
                });
                ch.visible = c.visible.unwrap_or(true);
                self.channels.push(ch);
            }
        }
        let tell = |all: &[String], what: &str| {
            let list = all[..all.len().min(4)].join(", ");
            let more = if all.len() > 4 { ", …" } else { "" };
            let columns = if all.len() == 1 { "column is" } else { "columns are" };
            (!all.is_empty()).then(|| format!("{} {what} {columns} not in this file: {list}{more}", all.len()))
        };
        self.messages.extend(tell(&missing, "configured"));
        self.remarks.extend(tell(&inherited, "included"));
        for i in (0..self.columns.len()).filter(|i| !used[*i]) {
            if self.plottable(i) {
                self.channels.push(self.channel(i, &shorts[i]));
            }
        }
        let highest = self.channels.iter().filter_map(|c| c.plot).max().map_or(1, |p| p + 1);
        self.plots = vec![Plot::default(); highest.min(32)];
        for c in &mut self.channels {
            c.plot = c.plot.map(|p| p.min(31));
        }
    }

    /// Which channels of the config cannot be there: none of their columns is, or a formula needs one of those.
    fn absent(&self) -> Vec<bool> {
        let channels = &self.config.channels;
        let has = |name: &str| !find_columns(name, &self.columns).is_empty();
        let mut absent: Vec<bool> = channels
            .iter()
            .map(|c| match &c.column {
                Some(Names::One(n)) => !has(n),
                Some(Names::Any(v)) => !v.iter().any(|n| has(n)),
                None => false,
            })
            .collect();
        loop {
            // A name may stand for several channels, of which one is enough.
            let gone = |name: &str| {
                let named = |c: &ChannelConfig| c.name.as_ref().is_some_and(|t| t.all().contains(&name));
                let mut same = channels.iter().zip(&absent).filter(|(c, _)| named(c)).map(|(_, a)| *a).peekable();
                same.peek().is_some() && same.all(|a| a) && !self.columns.iter().any(|c| c == name)
            };
            let needs =
                |c: &ChannelConfig| c.formula.as_ref().is_some_and(|f| expr::names(f).iter().any(|n| gone(&n.1)));
            let next: Vec<bool> = channels.iter().zip(&absent).map(|(c, a)| *a || needs(c)).collect();
            if next == absent {
                return absent;
            }
            absent = next;
        }
    }

    /// Channels whose values can be compared have the same key: those with the same unit, or without one,
    /// those with the same name apart from numbers and punctuation, such as `Cell 1` and `Cell 2`.
    fn comparable(&self, c: &Channel) -> String {
        if !c.unit.is_empty() {
            return format!("[{}]", c.unit.to_lowercase());
        }
        let name = c.column().map_or(&c.name, |i| &self.columns[i]);
        let letters: String = name.to_lowercase().chars().filter(|c| c.is_alphabetic()).collect();
        // `Column 1` stands for a missing name.
        if letters == "column" { name.clone() } else { letters }
    }

    /// The range of a column together with zero, which shows how large its values are.
    fn extent(&self, column: usize) -> Range {
        let s = &self.stats[column];
        (s.min.min(0.0), s.max.max(0.0))
    }

    /// Groups channels that are readable on a common axis, onto up to three plots with two axes each.
    /// Where there is no room for all, those that hardly change are hidden first.
    fn auto_layout(&mut self, shorts: &[String]) {
        const SLOTS: usize = 6;
        // The part of its axis that every channel should fill.
        const READABLE: f64 = 1.0 / 8.0;
        let mut groups = Vec::new();
        let mut lanes = Vec::new();
        for i in 0..self.columns.len() {
            if !self.plottable(i) {
                continue;
            }
            let ch = self.channel(i, &shorts[i]);
            let s = self.stats[i];
            // In a stream, what is constant may still change, and a few numbers in a row are no index yet.
            let counts = s.counter && s.integer && (s.changes > 8 || !self.live);
            let varies = !counts && (s.changes > 0 || self.live);
            let index = self.channels.len();
            if ch.style == Style::Events {
                // A single text is news, the same one again and again is not.
                lanes.push((index, s.filled > 0 && s.changes <= 500, s.changes > 0 || s.filled == 1));
            } else if varies && !ch.style.on_axis() {
                lanes.push((index, true, true));
            } else if varies {
                // Comparable channels may be flat next to each other, but not tiny.
                groups.push(Group::new(self.comparable(&ch), index, self.extent(i)));
            }
            self.channels.push(ch);
        }
        merge(&mut groups, 0, READABLE);
        // The others only need to be readable, so what counts is their own range.
        for g in &mut groups {
            let members = || g.members.iter().map(|i| &self.channels[*i]);
            if members().any(|c| !c.unit.is_empty()) {
                continue;
            }
            let stats = || members().filter_map(|c| c.column()).map(|i| &self.stats[i]);
            let steps = members().all(|c| c.style == Style::Step) && stats().all(|s| s.distinct <= 32);
            g.kind = if steps { "steps" } else { "" }.into();
            let range = stats().fold((f64::INFINITY, f64::NEG_INFINITY), |r, s| (r.0.min(s.min), r.1.max(s.max)));
            if range.0 == range.1 {
                // Without changes, only the size of the values tells what they go with.
                continue;
            }
            g.range = range;
            g.least = g.range.1 - g.range.0;
        }
        merge(&mut groups, 0, READABLE);
        merge(&mut groups, SLOTS, ENOUGH);
        // Big groups first. Sorting is stable, so that equal ones keep the file order.
        groups.sort_by_key(|g| Reverse(g.members.len()));
        let column = |i: usize| self.channels[i].column().unwrap_or_default();
        let span = |i: &usize| self.stats[column(*i)].max - self.stats[column(*i)].min;
        if groups.len() > SLOTS {
            // Different units have no common scale, so the size of the values has to serve.
            let steady = |i: &usize| {
                let (lo, hi) = self.extent(column(*i));
                span(i) < (hi - lo) * ENOUGH
            };
            groups.sort_by_key(|g| g.members.iter().all(steady));
        }
        for g in &mut groups {
            let widest = g.members.iter().map(span).fold(0.0, f64::max);
            g.members.sort_by_key(|i| span(i) < widest * ENOUGH);
        }
        lanes.sort_by_key(|(_, wanted, changes)| Reverse((*wanted, *changes)));
        let slots = groups.len().min(SLOTS);
        let plots = slots.div_ceil(2).max(1);
        let limit = if slots > 4 { 4 } else { 6 };
        let mut colours = vec![0; plots];
        for (g, Group { members, .. }) in groups.into_iter().take(SLOTS).enumerate() {
            for (n, i) in members.into_iter().enumerate() {
                let c = &mut self.channels[i];
                c.plot = Some(g % plots);
                c.side = if g < plots { Side::Left } else { Side::Right };
                c.visible = n < limit;
            }
        }
        for (n, (i, wanted, _)) in lanes.into_iter().enumerate() {
            self.channels[i].plot = Some(plots - 1);
            self.channels[i].visible = wanted && n < 10;
        }
        for pass in [true, false] {
            for c in self.channels.iter_mut().filter(|c| c.visible == pass) {
                if let Some(p) = c.plot {
                    c.ink = Ink::series(colours[p]);
                    colours[p] += 1;
                }
            }
        }
        self.plots = vec![Plot::default(); plots];
    }

    /// How little a channel changes, from 0 to 2: one point if it is flat next to the others on its axis, and
    /// one if none of them moves much for the size of its values.
    pub fn steadiness(&self, i: usize) -> u8 {
        let c = &self.channels[i];
        let Some(own) = c.shown() else { return 0 };
        let others = self.channels.iter().filter(|o| o.plot == c.plot && o.side == c.side && o.style.on_axis());
        let ranges: Vec<Range> = others.filter_map(Channel::shown).map(|s| s.series.range).collect();
        let span = |r: &Range| r.1 - r.0;
        let widest = ranges.iter().map(span).fold(0.0, f64::max);
        let small = |r: &Range| span(r) <= (r.1.max(0.0) - r.0.min(0.0)) * ENOUGH;
        (span(&own.series.range) <= widest * ENOUGH) as u8 + ranges.iter().all(small) as u8
    }

    fn computed(&self, source: Source) -> Channel {
        Channel {
            source,
            name: "Computed".into(),
            names: None,
            unit: String::new(),
            style: Style::Line,
            plot: Some(0),
            side: Side::Left,
            ink: Ink::series(self.channels.iter().filter(|c| c.visible).count()),
            decimals: None,
            lookup: None,
            bits: BTreeMap::new(),
            visible: true,
            set_aside: false,
            cache: None,
        }
    }

    pub fn add_computed(&mut self) -> usize {
        let mut c = self.computed(Source::Formula(String::new()));
        let taken = |n: &str| self.channels.iter().any(|c| c.name == n);
        c.name = (1..).map(|i| format!("Computed {i}")).find(|n| !taken(n)).unwrap();
        self.channels.push(c);
        self.channels.len() - 1
    }

    /// Finds the plot and axis for a column that is switched on for the first time.
    pub fn place(&mut self, i: usize) {
        if self.channels[i].plot.is_some() {
            return;
        }
        let group = |c: &Channel| {
            Group::new(self.comparable(c), 0, c.column().map_or((0.0, 0.0), |column| self.extent(column)))
        };
        let new = group(&self.channels[i]);
        let placed = self.channels.iter().filter(|c| c.plot.is_some() && c.style.on_axis());
        let similar = placed.map(|c| (group(c), c)).filter(|(g, _)| g.kind == new.kind);
        // The first one of those that fit equally well.
        let similar = similar.rev().max_by(|a, b| new.fit(&a.0).total_cmp(&new.fit(&b.0))).map(|(_, c)| c);
        let (plot, side) = similar.map_or((self.plots.len() - 1, Side::Left), |c| (c.plot.unwrap(), c.side));
        let shown = self.channels.iter().filter(|c| c.on(plot)).count();
        let c = &mut self.channels[i];
        (c.plot, c.side, c.ink) = (Some(plot), side, Ink::series(shown));
    }

    /// Moves a channel; `plot == plots.len()` adds a plot.
    pub fn move_to(&mut self, i: usize, plot: usize) {
        if plot >= self.plots.len() {
            self.plots.push(Plot::default());
        }
        self.channels[i].plot = Some(plot.min(self.plots.len() - 1));
        self.channels[i].visible = true;
        self.prune();
        self.refresh();
    }

    /// Adds a copy of a channel in a plot of its own. Returns its index.
    pub fn duplicate(&mut self, i: usize) -> usize {
        self.channels.push(self.channels[i].clone());
        let copy = self.channels.len() - 1;
        self.move_to(copy, self.plots.len());
        copy
    }

    /// Whether the plot of a channel is hidden.
    pub fn is_hidden(&self, c: &Channel) -> bool {
        c.plot.and_then(|p| self.plots.get(p)).is_some_and(|p| p.hidden)
    }

    /// Shows or hides a channel. One in a hidden plot brings the plot back.
    pub fn toggle(&mut self, i: usize) {
        self.place(i);
        if self.is_hidden(&self.channels[i]) {
            self.plots[self.channels[i].plot.unwrap()].hidden = false;
            self.channels[i].visible = true;
        } else {
            self.channels[i].visible ^= true;
        }
        self.refresh();
    }

    /// Hides all channels, also those in hidden plots, which come back with the first one that is switched on.
    pub fn hide_all(&mut self) {
        self.channels.iter_mut().for_each(|c| (c.visible, c.set_aside) = (false, false));
        self.refresh();
    }

    /// Hides all channels but one. If it is the only one already, the others come back.
    pub fn show_only(&mut self, i: usize) {
        let visible = self.channels.iter().filter(|c| c.visible).count();
        if visible == 1 && self.channels[i].visible && !self.is_hidden(&self.channels[i]) {
            self.channels.iter_mut().for_each(|c| c.visible |= std::mem::take(&mut c.set_aside));
            self.refresh();
            return;
        }
        // From one channel alone to the next, the others stay those from before the first.
        let again = visible < 2 && self.channels.iter().any(|c| c.set_aside);
        for c in &mut self.channels {
            c.set_aside = if again { c.set_aside } else { c.visible };
            c.visible = false;
        }
        self.toggle(i);
    }

    /// An empty window would look broken.
    fn show_some_plot(&mut self) {
        if self.plots.iter().all(|p| p.hidden) {
            self.plots.iter_mut().for_each(|p| p.hidden = false);
        }
    }

    /// Removes plots without channels, except for the last one standing.
    pub fn prune(&mut self) {
        for p in (0..self.plots.len()).rev() {
            if self.plots.len() > 1 && !self.channels.iter().any(|c| c.on(p)) {
                self.plots.remove(p);
                for c in &mut self.channels {
                    c.plot = c.plot.map(|q| if q > p { q - 1 } else { q });
                }
            }
        }
        self.show_some_plot();
        self.revision += 1;
    }

    // ------------------------------------------------------------ values

    /// Column values in x order.
    fn column(&self, i: usize) -> Arc<Numbers> {
        let rows = || self.x.as_ref().map_or(0, |x| x.values.len());
        let values = match &self.table.columns[i].data {
            Data::Number(v) | Data::Text { codes: v, .. } => v.clone(),
            Data::Time { ns, .. } => Arc::new(Numbers::seconds(ns)),
            _ => {
                let mut none = Builder::default();
                none.fill(f64::NAN, rows());
                return Arc::new(none.finish());
            }
        };
        match self.order() {
            Some(order) => Arc::new(values.pick(order)),
            None => values,
        }
    }

    /// Every bit of a column's values in x order, if they are too large for `column`.
    fn exact(&self, i: usize) -> Option<Arc<Vec<u64>>> {
        let values = self.table.columns[i].exact.as_ref()?;
        Some(match self.order() {
            Some(order) => Arc::new(order.iter().map(|i| values[*i as usize]).collect()),
            None => values.clone(),
        })
    }

    fn order(&self) -> Option<&Vec<u32>> {
        self.x.as_ref()?.order.as_ref()
    }

    /// The rows of the files that have a column.
    fn rows_with(&self, column: usize) -> usize {
        self.shares.get(column).map_or(self.table.rows, |s| s.rows)
    }

    fn is_patchy(&self, column: usize) -> bool {
        self.shares.get(column).is_some_and(|s| s.patchy)
    }

    /// The states that a column has in other files of a folder, so that each keeps its colour.
    fn known_states(&self, s: &Source) -> Vec<f64> {
        let (Some(_), Source::Column(i)) = (&self.folder, s) else { return Vec::new() };
        match &self.table.columns[*i].data {
            Data::Text { labels, .. } => (0..labels.len()).map(|i| i as f64).collect(),
            Data::Number(_) => self.stats[*i].values().to_vec(),
            _ => Vec::new(),
        }
    }

    fn compute(&self, i: usize) -> Result<Cache, String> {
        let c = &self.channels[i];
        let values = match &c.source {
            Source::Column(col) => self.column(*col),
            Source::Formula(f) => Expr::parse(f)?.eval(&mut Formula { doc: self, stack: vec![i] })?,
        };
        let exact = match c.source {
            Source::Column(col) if c.style == Style::Bits => self.exact(col),
            _ => None,
        };
        let mut series = Series::new(values);
        series.sparse |= matches!(c.source, Source::Column(c) if self.is_patchy(c));
        let states = self.known_states(&c.source);
        let mut cache = Cache { series, lanes: Vec::new(), states, exact };
        let series = &cache.series;
        match c.style {
            Style::Bits => {
                let exact = cache.exact.as_ref().map(|e| &e[..]);
                let used = series::used(&series.values, exact, 0);
                // Bits that are never set would only take room.
                let wanted = |b: &u8| match c.bits.get(b) {
                    Some(d) => d.always || used >> b & 1 == 1,
                    None => c.bits.is_empty() && used >> b & 1 == 1,
                };
                let bits: Vec<Option<u8>> = (0..64u8).filter(wanted).map(Some).collect();
                let bits = if bits.is_empty() { vec![None] } else { bits };
                let mut lanes: Vec<Lane> = bits.into_iter().map(|bit| Lane { bit, runs: Runs::default() }).collect();
                let mut runs: Vec<_> = lanes.iter_mut().map(|l| (l.bit, &mut l.runs)).collect();
                series::grow_bits(&mut runs, &series.values, exact, 0, series.sparse);
                cache.lanes = lanes;
            }
            Style::State | Style::Events => {
                // Between single events the cells are empty in their own file, too.
                let held = match c.source {
                    Source::Column(i) if self.is_patchy(i) => self.stats[i].filled * 2 > self.rows_with(i),
                    _ => false,
                };
                let bridge = if c.style == Style::State { series.sparse } else { held };
                let runs = Runs::new(&series.values, bridge);
                if c.style == Style::State {
                    cache.states.extend(runs.value.iter().copied().filter(|v| !v.is_nan()));
                    cache.states.sort_by(f64::total_cmp);
                    cache.states.dedup();
                }
                cache.lanes.push(Lane { bit: None, runs });
            }
            _ => {}
        }
        Ok(cache)
    }

    /// Computes what visible channels lack. Call after changing channels.
    pub fn refresh(&mut self) {
        self.revision += 1;
        if self.x.is_none() || self.waiting {
            return;
        }
        let todo: Vec<usize> = self.missing().collect();
        let this = &*self;
        let done = par::map(todo.len(), |k| this.compute(todo[k]).map(Arc::new));
        for (i, cache) in todo.into_iter().zip(done) {
            self.channels[i].cache = Some(cache);
        }
    }

    /// Recomputes a channel, and all formulas since they may depend on it.
    pub fn invalidate(&mut self, i: usize) {
        self.channels[i].cache = None;
        self.forget_formulas();
        self.refresh();
    }

    /// Deletes a channel. Formulas that use it then report that it is missing.
    pub fn delete(&mut self, i: usize) {
        self.channels.remove(i);
        self.forget_formulas();
        self.prune();
        self.refresh();
    }

    /// The formulas that use a channel, to pass to `rename`.
    pub fn uses(&self, i: usize) -> Vec<Use> {
        let formulas = self.channels.iter().enumerate().filter_map(|(k, c)| match &c.source {
            Source::Formula(f) => Some((k, f)),
            Source::Column(_) => None,
        });
        formulas
            .map(|(k, f)| {
                let hits = expr::names(f).into_iter().filter(|(_, n)| self.resolve(n, Some(k)) == Some(Ok(i)));
                Use { formula: k, source: f.clone(), at: hits.map(|(at, _)| at).collect() }
            })
            .filter(|u| !u.at.is_empty())
            .collect()
    }

    /// Renames a channel, also in the formulas that use it. While a name is being typed it may match other
    /// channels for a moment, so `uses` has to be from before the first change.
    pub fn rename(&mut self, i: usize, name: String, uses: &[Use]) {
        let before = self.references();
        if let Some(r) = expr::reference(&name) {
            for u in uses {
                let mut f = u.source.clone();
                u.at.iter().rev().for_each(|at| f.replace_range(at.clone(), &r));
                self.channels[u.formula].source = Source::Formula(f);
            }
        }
        self.channels[i].name = name;
        // Usually the values stay the same, and computing them for every letter would be slow. An error may
        // have the name in its text or be about one that was missing.
        let broken = |c: &Channel| matches!(c.source, Source::Formula(_)) && c.error().is_some();
        if self.references() != before || self.channels.iter().any(broken) {
            self.forget_formulas();
        }
        self.refresh();
    }

    /// The channels and columns that each formula refers to.
    fn references(&self) -> Vec<Vec<Option<Result<usize, usize>>>> {
        let of = |(k, c): (usize, &Channel)| match &c.source {
            Source::Formula(f) => expr::names(f).iter().map(|(_, n)| self.resolve(n, Some(k))).collect(),
            Source::Column(_) => Vec::new(),
        };
        self.channels.iter().enumerate().map(of).collect()
    }

    /// Finds the channel, or else the column, that a formula means. A formula does not see itself.
    fn resolve(&self, name: &str, own: Option<usize>) -> Option<Result<usize, usize>> {
        let find = |same: &dyn Fn(&str) -> bool| {
            let mut channels = self.channels.iter().enumerate();
            let channel = channels.find(|(i, c)| Some(*i) != own && same(&c.name)).map(|(i, _)| Ok(i));
            channel.or_else(|| self.columns.iter().position(|c| same(c)).map(Err))
        };
        let translated = || {
            let named = |c: &Channel| c.names.as_ref().is_some_and(|t| t.all().contains(&name));
            self.channels.iter().enumerate().position(|(i, c)| Some(i) != own && named(c)).map(Ok)
        };
        find(&|n| n == name).or_else(translated).or_else(|| find(&|n| n.eq_ignore_ascii_case(name)))
    }

    fn forget_formulas(&mut self) {
        for c in self.channels.iter_mut().filter(|c| matches!(c.source, Source::Formula(_))) {
            c.cache = None;
        }
    }

    /// Whether the x axis has the times by which the files of the folder are told apart.
    fn goes_by_folder(&self) -> bool {
        self.folder.as_ref().is_some_and(|f| self.x_names().is_some_and(|x| f.goes_by(&x)))
    }

    /// Whether files of the folder are still to be loaded for what is in view.
    pub fn lacks_files(&self) -> bool {
        let (Some(f), Some(view)) = (&self.folder, self.moments(self.view)) else { return false };
        self.x_names().is_some_and(|x| f.is_missing(view, &x))
    }

    /// Everything there is, even if only a part of it is loaded.
    pub fn full_view(&self) -> Range {
        let loaded = self.loaded_view();
        let all = self.folder.as_ref().filter(|_| self.goes_by_folder()).and_then(|f| self.position(f.span()));
        all.map_or(loaded, |all| (all.0.min(loaded.0), all.1.max(loaded.1)))
    }

    /// The parts of the x axis whose files are not loaded.
    pub fn not_loaded(&self) -> Vec<Range> {
        let missing = self.folder.iter().filter(|_| self.goes_by_folder()).flat_map(|f| f.missing());
        missing.filter_map(|s| self.position(s)).collect()
    }

    /// Where points in time are on the x axis: the opposite of `moments`.
    fn position(&self, (from, to): (i64, i64)) -> Option<Range> {
        let x = self.x.as_ref().filter(|x| x.sorted())?;
        let XKind::Time { base_ns, dated: true, .. } = x.kind else { return None };
        let shift = self.time.shift.map_or(0, |s| s.0);
        let at = |ns: i64| ns.saturating_add(shift).saturating_sub(base_ns) as f64 / SEC as f64;
        Some((at(from), at(to)))
    }

    /// From the first row to the last one.
    pub fn loaded_view(&self) -> Range {
        let Some(x) = &self.x else { return (0.0, 1.0) };
        let ends = || (x.values.first().unwrap_or(0.0), x.values.last().unwrap_or(1.0));
        let (lo, hi) = x.curve.as_ref().map_or_else(ends, |c| c.range);
        match hi - lo {
            d if d > 0.0 && x.sorted() => (lo, hi),
            d if d > 0.0 => (lo - d * 0.04, hi + d * 0.04),
            _ if lo.is_finite() => (lo - 0.5, lo + 0.5),
            _ => (0.0, 1.0),
        }
    }

    /// The y range that shows all visible channels of an axis, within the rows given.
    pub fn fitted(&self, plot: usize, side: Side, rows: Option<(usize, usize)>) -> Range {
        let mut r = (f64::INFINITY, f64::NEG_INFINITY);
        let usual = self.plots[plot].axes[side as usize].ignore_outliers;
        for c in self.channels.iter().filter(|c| c.on(plot) && c.side == side && c.style.on_axis()) {
            if let Some(cache) = c.shown() {
                let (lo, hi) = match rows {
                    _ if usual => {
                        let (a, b) = rows.unwrap_or((0, cache.series.values.len()));
                        cache.series.usual(a, b)
                    }
                    Some((a, b)) => cache.series.min_max(a, b),
                    None => cache.series.range,
                };
                r = (r.0.min(lo), r.1.max(hi));
            }
        }
        let (lo, hi) = if r.0 <= r.1 && r.0.is_finite() && r.1.is_finite() { r } else { (0.0, 1.0) };
        let pad = if hi > lo { (hi - lo) * 0.06 } else { (lo.abs() * 0.05).max(0.5) };
        let fixed = self.plots[plot].axes[side as usize].fixed;
        let (lo, hi) = (fixed.0.unwrap_or(lo - pad), fixed.1.unwrap_or(hi + pad));
        if lo < hi { (lo, hi) } else { (lo, lo + 1.0) }
    }

    /// The text for a value: from the lookup table or the text column itself.
    pub fn label(&self, c: &Channel, v: f64) -> Option<&str> {
        if v.is_nan() {
            return None;
        }
        if c.lookup.as_ref().is_some_and(|l| self.lookups.contains_key(l)) {
            return self.entry(c, v).map(|e| e.text().get());
        }
        match c.source {
            Source::Column(i) => match &self.table.columns[i].data {
                Data::Text { labels, .. } => labels.get(v as usize).map(String::as_str),
                _ => None,
            },
            _ => None,
        }
    }

    /// What else the lookup table says about a value.
    pub fn detail(&self, c: &Channel, v: f64) -> Option<&str> {
        self.entry(c, v)?.detail().map(Text::get)
    }

    fn entry(&self, c: &Channel, v: f64) -> Option<&Entry> {
        let table = self.lookups.get(c.lookup.as_ref()?)?;
        table.get(&(v as i64)).filter(|_| v.fract() == 0.0)
    }

    /// Zero is the resting state of codes and switches.
    pub fn is_resting(&self, c: &Channel, switch: bool, v: f64) -> bool {
        v == 0.0 && (switch || !self.is_text(c))
    }

    pub fn is_text(&self, c: &Channel) -> bool {
        matches!(c.source, Source::Column(i) if matches!(self.table.columns[i].data, Data::Text { .. }))
    }

    pub fn file_decimals(&self, c: &Channel) -> u8 {
        match c.source {
            Source::Column(i) => self.table.columns[i].decimals,
            Source::Formula(_) => 6,
        }
    }

    pub fn lookup_names(&self) -> impl Iterator<Item = &String> {
        self.lookups.keys()
    }

    /// Columns that could serve as x axis, with a short description.
    pub fn x_candidates(&self) -> Vec<(XSource, String, String)> {
        let mut out = vec![(XSource::Row, "Row number".to_owned(), format!("0 … {}", self.table.rows.max(1) - 1))];
        for (i, c) in self.table.columns.iter().enumerate() {
            let s = &self.stats[i];
            let note = match &c.data {
                Data::Time { .. } => "time".into(),
                Data::Number(_) => {
                    let show = |v: f64| axis::value(v, None, c.decimals, s.max - s.min);
                    let unit = c.unit.as_deref().unwrap_or("");
                    let rising = if s.increasing && s.changes > 0 { ", increasing" } else { "" };
                    format!("{} … {} {unit}{rising}", show(s.min), show(s.max)).trim_end().to_owned()
                }
                _ => continue,
            };
            out.push((XSource::Column(i), c.name.clone(), note));
        }
        out
    }

    // ------------------------------------------------------------ saving

    /// The current view as a config that matches files with the same columns.
    pub fn to_config(&self, name: &str) -> Config {
        let shorts = short_names(&self.columns);
        let mut rule = self.config.rule.clone();
        let mut channels = Vec::new();
        let mut used = Vec::new();
        for c in self.channels.iter().filter(|c| c.plot.is_some()) {
            let mut out = ChannelConfig {
                plot: c.plot.map(|p| p + 1),
                axis: (c.side == Side::Right).then_some(Side::Right),
                color: Some(c.ink.name()),
                style: Some(c.style),
                decimals: c.decimals,
                lookup: c.lookup.clone(),
                visible: (!c.visible).then_some(false),
                bits: c.bits.iter().map(|(k, v)| (k.to_string(), v.clone().into())).collect(),
                ..Default::default()
            };
            // Keep the other languages, too.
            let name = || c.names.clone().filter(|t| t.get() == c.name).unwrap_or(Text::One(c.name.clone()));
            match &c.source {
                Source::Column(i) => {
                    // Keep alternatives and patterns that led to this column.
                    let origin = self.config.channels.iter().filter_map(|o| o.column.clone()).find(|n| match n {
                        Names::Any(v) => v.contains(&self.columns[*i]),
                        Names::One(_) => false,
                    });
                    out.column = Some(origin.unwrap_or_else(|| Names::One(self.columns[*i].clone())));
                    out.name = (c.name != shorts[*i]).then(name);
                    let unit = self.table.columns[*i].unit.clone().unwrap_or_default();
                    out.unit = (c.unit != unit).then(|| c.unit.clone());
                    used.push(self.columns[*i].clone());
                }
                Source::Formula(f) => {
                    out.formula = Some(f.clone());
                    out.name = Some(name());
                    out.unit = (!c.unit.is_empty()).then(|| c.unit.clone());
                }
            }
            channels.push(out);
        }
        if rule == Match::default() {
            rule.columns = used;
        }
        let x = self.x.as_ref().and_then(|x| match x.source {
            XSource::Column(i) if self.detect_x() != Some(x.source) => Some(self.columns[i].clone()),
            _ => None,
        });
        let axis = |a: &Axis| {
            let c = AxisConfig {
                label: a.label.clone(),
                min: a.fixed.0,
                max: a.fixed.1,
                ignore_outliers: a.ignore_outliers,
            };
            (c != AxisConfig::default()).then_some(c)
        };
        let plots = self.plots.iter().map(|p| PlotConfig {
            height: Some((p.height * 100.0).round() / 100.0).filter(|h| *h != 1.0),
            visible: p.hidden.then_some(false),
            left: axis(&p.axes[0]),
            right: axis(&p.axes[1]),
        });
        Config {
            name: name.to_owned(),
            include: Vec::new(),
            x: x.or_else(|| self.config.x.clone()),
            rule,
            csv: self.config.csv.clone(),
            time: self.time.clone(),
            source: self.config.source.clone(),
            plots: plots.collect(),
            channels,
            lookups: self.config.lookups.clone(),
            path: None,
            included: Vec::new(),
        }
    }
}

/// A formula that uses a certain channel.
pub struct Use {
    formula: usize,
    source: String,
    /// Where it names the channel.
    at: Vec<std::ops::Range<usize>>,
}

struct Formula<'a> {
    doc: &'a Doc,
    /// Channels being evaluated, to stop at circular references.
    stack: Vec<usize>,
}

impl Scope for Formula<'_> {
    fn x(&self) -> Arc<Numbers> {
        self.doc.x.as_ref().map(|x| x.values.clone()).unwrap_or_default()
    }

    fn channel(&mut self, name: &str) -> Result<Arc<Numbers>, String> {
        let d = self.doc;
        // Channels of different files have no rows in common, so the last value counts.
        let column = |c: usize| if d.is_patchy(c) { Arc::new(d.column(c).hold()) } else { d.column(c) };
        match d.resolve(name, self.stack.last().copied()) {
            Some(Err(c)) => Ok(column(c)),
            Some(Ok(i)) => match &d.channels[i].source {
                Source::Column(c) => Ok(column(*c)),
                Source::Formula(_) if self.stack.contains(&i) => Err(format!("“{name}” refers back to this formula")),
                Source::Formula(f) => {
                    self.stack.push(i);
                    let v = Expr::parse(f).and_then(|e| e.eval(self)).map_err(|e| format!("In “{name}”: {e}"));
                    self.stack.pop();
                    v
                }
            },
            None => Err(format!("No channel “{name}”")),
        }
    }

    fn exact(&mut self, name: &str) -> Option<Arc<Vec<u64>>> {
        let d = self.doc;
        let exact = |c: usize| if d.is_patchy(c) { None } else { d.exact(c) };
        match d.resolve(name, self.stack.last().copied())? {
            Err(c) => exact(c),
            Ok(i) => match d.channels[i].source {
                Source::Column(c) => exact(c),
                Source::Formula(_) => None,
            },
        }
    }
}

#[cfg(test)]
impl Doc {
    pub fn for_tests(table: Table, config: Config) -> Self {
        Self::new("test.csv".into(), "test.csv".into(), table, config, Vec::new(), (1, Vec::new()), false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::csv;

    fn doc(src: &str, config: &str) -> Doc {
        let table = csv::load(src.as_bytes(), &Default::default()).unwrap();
        let config = if config.is_empty() { Config::default() } else { Config::parse(config).unwrap() };
        Doc::new("x.csv".into(), "x.csv".into(), table, config, Vec::new(), (1, Vec::new()), false)
    }

    #[test]
    fn samples_open() {
        let open = |f: &str| {
            let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("samples").join(f);
            Doc::open(&path.into(), &Open::Matching).unwrap().remove(0)
        };
        let ride = open("e-bike/ride_2025-06-14.csv");
        assert_eq!((ride.config.name.as_str(), ride.plots.len(), ride.table.rows), ("E-bike", 3, 3600));
        assert!(ride.messages.is_empty(), "{:?}", ride.messages);
        assert!(ride.channels.iter().all(|c| c.error().is_none()));
        assert_eq!(ride.label(find(&ride, "Error"), 21.0), Some("Motor overload"));
        let greenhouse = open("greenhouse.csv");
        assert_eq!(greenhouse.x.as_ref().unwrap().name, "Datum Uhrzeit");
        assert_eq!(find(&greenhouse, "Licht").unit, "klx");
        assert!(open("spring.tsv").x.is_none());
    }

    #[test]
    fn readme_config_is_valid() {
        let readme = include_str!("../README.md");
        let mut examples =
            readme.split("```toml\n").skip(1).map(|e| Config::parse(e.split("```").next().unwrap()).unwrap());
        let c = examples.next().unwrap();
        assert_eq!((c.plots.len(), c.channels.len(), c.lookups.len()), (1, 4, 1));
        assert_eq!(examples.next().unwrap().source.unwrap().choices.len(), 1);
        let live = crate::source::stream(&examples.next().unwrap().source.unwrap());
        assert_eq!(live, Some(Ok(crate::stream::Address::Udp(9000))));
    }

    fn find<'a>(d: &'a Doc, name: &str) -> &'a Channel {
        d.channels.iter().find(|c| c.name == name).unwrap_or_else(|| panic!("no channel {name}"))
    }

    fn x(d: &Doc) -> &XAxis {
        d.x.as_ref().unwrap()
    }

    /// Feeds lines in portions, and returns the document and how often it was made anew.
    fn streamed(lines: &[String], portion: usize, how: &Open, mut each: impl FnMut(&mut Doc)) -> (Doc, Lines, usize) {
        let (mut l, mut doc, mut whole) = (Lines::default(), None::<Doc>, 0);
        for (i, part) in lines.chunks(portion).enumerate() {
            l.push(1_766_000_000 * SEC + i as i64 * 1_003_700_001, part.concat().as_bytes());
            if let Some(d) = &mut doc
                && let Some(more) = l.more(&d.table)
                && !d.grow(more)
            {
                l.start_over();
            }
            if l.is_stale()
                && let Some(new) = Doc::stream(&mut l, Path::new("UDP port 9000"), how, doc.as_ref()).unwrap()
            {
                (doc, whole) = (Some(new), whole + 1);
            }
            doc.iter_mut().for_each(&mut each);
        }
        (doc.unwrap(), l, whole)
    }

    #[test]
    fn a_stream_looks_like_a_file() {
        let line = |i: usize| {
            let status = [1, 3, 3, 9, 8][i / 700 % 5] | if i > 6000 { 32 } else { 0 };
            let mode = ["off", "heat", "cool"][i / 500 % 3];
            let rare = if i.is_multiple_of(10) { (i % 77).to_string() } else { String::new() };
            format!("{:.1},{status},{mode},{rare}\n", (i as f64 / 50.0).sin() * 20.0)
        };
        let lines: Vec<String> = std::iter::once("temp,flags,mode,rare\n".into()).chain((0..8000).map(line)).collect();
        let config = |d: &mut Doc| {
            if d.table.rows > 5000 && !d.channels.iter().any(|c| matches!(c.source, Source::Formula(_))) {
                let i = d.add_computed();
                d.channels[i].source = Source::Formula("integral(temp) + rare".into());
                d.refresh();
            }
        };
        for portion in [7, 250] {
            let (doc, mut l, whole) = streamed(&lines, portion, &Open::Automatic, config);
            assert!(whole < 16, "{whole}");
            l.start_over();
            let new = Doc::stream(&mut l, Path::new("x"), &Open::Automatic, Some(&doc)).unwrap().unwrap();
            assert_eq!((x(&doc).name.as_str(), &x(&doc).values), ("Received", &x(&new).values));
            assert_eq!((doc.table.rows, doc.channels.len(), doc.view), (8000, 5, new.full_view()));
            for (a, b) in doc.channels.iter().zip(&new.channels) {
                let (Some(ca), Some(cb)) = (a.shown(), b.shown()) else { panic!("{} is hidden", a.name) };
                let same = ca.series.values.iter().zip(cb.series.values.iter()).all(|(a, b)| a == b || a.is_nan());
                assert!(same && ca.series.range == cb.series.range && ca.series.sparse == cb.series.sparse);
                assert_eq!((a.style, &ca.states, ca.lanes.len()), (b.style, &cb.states, cb.lanes.len()), "{}", a.name);
                for (a, b) in ca.lanes.iter().zip(&cb.lanes) {
                    assert_eq!(
                        (a.bit, &a.runs.start, &a.runs.value.len()),
                        (b.bit, &b.runs.start, &b.runs.value.len())
                    );
                }
            }
            let bits: Vec<_> = find(&doc, "flags").shown().unwrap().lanes.iter().map(|l| l.bit.unwrap()).collect();
            assert_eq!(bits, [0, 1, 3, 5]);
        }
    }

    #[test]
    fn the_view_goes_along_with_new_rows() {
        let lines: Vec<String> = (0..9000).map(|i| format!("v:{}\n", i % 50)).collect();
        // One of the last ten seconds follows, one from before stays, and one of everything grows.
        for (back, want) in [(0.0, 10.0), (5.0, 0.0), (f64::NAN, f64::NAN)] {
            let mut set = None;
            let (doc, ..) = streamed(&lines, 100, &Open::Automatic, |d| {
                if set.is_none() && d.full_view().1 > 60.0 && !back.is_nan() {
                    d.view = (d.full_view().1 - back - 10.0, d.full_view().1 - back);
                    set = Some(d.view);
                }
            });
            let end = doc.full_view().1;
            match set {
                None => assert!(doc.view == doc.full_view() && doc.follows()),
                Some(_) if want > 0.0 => assert!(doc.follows() && (doc.view.0 - (end - want)).abs() < 1e-9),
                Some(view) => assert!(doc.view == view && !doc.follows()),
            }
        }
    }

    #[test]
    fn a_late_header_keeps_the_changes() {
        let row = |i: usize| format!("{},{}\n", 21 + i % 3, 40 + i % 5);
        let lines: Vec<String> = (0..20).map(row).chain(["temp,hum\n".into()]).chain((0..20).map(row)).collect();
        let mut n = 0;
        let (doc, ..) = streamed(&lines, 1, &Open::Automatic, |d| {
            n += 1;
            if n == 10 {
                d.channels[0].unit = "°C".into();
                d.channels[1].name = "Humidity".into();
                let i = d.add_computed();
                d.channels[i].source = Source::Formula("\"Column 1\" * 2".into());
                d.refresh();
            }
        });
        let shown: Vec<_> = doc.channels.iter().filter(|c| c.shown().is_some()).collect();
        let names: Vec<_> = shown.iter().map(|c| (c.name.as_str(), c.unit.as_str())).collect();
        assert_eq!((names[0], names[1].0, shown.len()), (("temp", "°C"), "Humidity", 3));
        assert_eq!(shown[2].at(39), 2.0 * shown[0].at(39));
    }

    #[test]
    fn choices_outlast_a_new_layout() {
        let dir = std::env::temp_dir().join(format!("graph-dracula-choices-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let config = dir.join("c.toml");
        std::fs::write(&config, "name = \"C\"\n[[channel]]\ncolumn = \"a\"\nname = \"A\"").unwrap();
        let line = |i: usize| format!("{{\"a\":{i}{}}}\n", if i < 5 { "" } else { ",\"b\":1" });
        let lines: Vec<String> = (0..10).map(line).collect();
        let mut n = 0;
        let (doc, ..) = streamed(&lines, 1, &Open::Config(config), |d| {
            n += 1;
            if n == 3 {
                assert_eq!(d.config.name, "C");
                d.choose(Config::default());
            }
        });
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(doc.config == Config::default() && doc.columns.len() == 3);

        let lines: Vec<String> = (0..20).map(|i| format!("millis:{},temp:{}\n", i % 12 * 100, i % 5)).collect();
        let mut n = 0;
        let (doc, ..) = streamed(&lines, 1, &Open::Automatic, |d| {
            n += 1;
            if n == 1 {
                d.set_x(XSource::Column(0));
            }
        });
        assert_eq!(x(&doc).name, "millis");
    }

    #[test]
    fn a_file_that_grows_looks_like_a_whole_one() {
        let row = |i: usize| {
            let late = if i < 6000 { 0 } else { i % 90 };
            format!("{}.{},{},{},{late}\n", i / 4, i % 4 * 25, if i < 5 { 0 } else { i * 37 % 500 }, i / 300)
        };
        let text = |rows: usize| "s,power,soc,fan\n".to_owned() + &(0..rows).map(row).collect::<String>();
        let (mut grown, mut whole) = (doc(&text(5), ""), 0);
        for at in (5..9000).step_by(5) {
            let lines: String = (at..at + 5).map(row).collect();
            let end = End::of(&lines.as_bytes()).unwrap();
            if !grown.append(lines.as_bytes(), end) {
                (grown, whole) = (doc(&text(at + 5), ""), whole + 1);
            }
        }
        let new = doc(&text(9000), "");
        let look = |d: &Doc| -> Vec<_> {
            d.channels.iter().map(|c| (c.name.clone(), c.style, c.visible, d.file_decimals(c))).collect()
        };
        assert_eq!((look(&grown), x(&grown).decimals), (look(&new), x(&new).decimals));
        assert!(whole < 16, "{whole}");
    }

    #[test]
    fn scaled_columns_keep_their_decimals() {
        let mut d = doc("n,temp_FP10\n1,215\n2,216\n3,214\n4,219\n", "csv = { scale = { \"*_FP10\" = 0.1 } }");
        let was = d.table.columns[1].decimals;
        for i in 5..12 {
            let more = d.table.more(format!("{i},21{}\n", i % 7).as_bytes(), 2, &d.config.csv.clone()).unwrap();
            assert!(d.grow(more));
        }
        assert_eq!((d.table.columns[1].decimals, d.table.rows), (was, 11));
    }

    #[test]
    fn a_stream_shows_what_does_not_change_yet() {
        let lines: Vec<String> = (0..30).map(|i| format!("temp:21.5,error:0,door:open,n:{i}\n")).collect();
        for (rows, want) in [(1, vec!["temp", "error", "door", "n"]), (30, vec!["temp", "error", "door"])] {
            let (doc, ..) = streamed(&lines[..rows], 1, &Open::Automatic, |_| {});
            let shown: Vec<_> = doc.channels.iter().filter(|c| c.shown().is_some()).map(|c| c.name.as_str()).collect();
            assert_eq!(shown, want);
        }
    }

    #[test]
    fn the_time_of_a_stream() {
        let of = |line: &dyn Fn(usize) -> String| {
            let lines: Vec<String> = (0..40).map(line).collect();
            streamed(&lines, 1, &Open::Automatic, |_| {}).0
        };
        // Its own time, unless that starts over or has no date. A value that happens to rise is no time.
        let own = of(&|i| format!("millis:{},temp:{i}\n", i * 100));
        assert_eq!((x(&own).name.as_str(), x(&own).values.len()), ("millis", 40));
        assert_eq!(x(&of(&|i| format!("millis:{},temp:5\n", i % 30 * 100))).name, "Received");
        assert_eq!(x(&of(&|i| format!("12:00:{:02},{i}\n", i % 60))).name, "Received");
        let received = of(&|i| format!("{i}\n"));
        assert_eq!(x(&received).name, "Received");
        assert!(matches!(x(&received).kind, XKind::Time { zone: Zone::Local, dated: true, .. }));
    }

    #[test]
    fn a_stream_keeps_what_the_user_changed() {
        let dir = std::env::temp_dir().join(format!("graph-dracula-stream-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let config = dir.join("scaled.toml");
        std::fs::write(&config, "csv = { scale = { a = 0.1 } }\n[[channel]]\ncolumn = \"a\"\nname = \"A\"").unwrap();
        let lines: Vec<String> =
            (0..50).map(|i| format!("{{\"a\":{i}{}}}\n", if i > 20 { ",\"b\":1" } else { "" })).collect();
        let (doc, ..) = streamed(&lines, 1, &Open::Config(config), |d| d.channels[0].unit = "V".into());
        std::fs::remove_dir_all(&dir).unwrap();
        let a = find(&doc, "A");
        assert_eq!((a.unit.as_str(), a.at(49), doc.columns.len()), ("V", 4.9, 3));
    }

    #[test]
    fn finds_the_time_axis() {
        let d = doc("id,when,v\n1,2025-01-01 00:00:00,5\n2,2025-01-01 00:00:02,6\n", "");
        assert_eq!((x(&d).name.as_str(), x(&d).values.to_vec()), ("when", vec![0.0, 2.0]));
        let d = doc("Datum;Zeit;v\n1.2.2025;23:59:59;1\n2.2.2025;00:00:01;2\n", "");
        assert_eq!((x(&d).source, x(&d).values.to_vec()), (XSource::DateClock(0, 1), vec![0.0, 2.0]));
        let d = doc("Zeit;v\n23:59:59;1\n00:00:01;2\n", "");
        assert_eq!(x(&d).values.at(1) - x(&d).values.at(0), 2.0);
        let d = doc("timestamp,v\n1735689600000,1\n1735689600500,2\n", "");
        assert!(matches!(x(&d).kind, XKind::Time { base_ns: 1_735_689_600_000_000_000, dated: true, .. }));
        assert_eq!(x(&d).values.at(1), 0.5);
        let d = doc("Time (ms),v\n0,1\n10,2\n", "");
        assert_eq!((x(&d).kind, x(&d).unit.as_str()), (XKind::Number, "ms"));
        // No time: the user has to choose.
        let mut d = doc("speed,torque\n5,1\n3,2\n4,9\n", "");
        assert!(d.x.is_none());
        d.set_x(XSource::Column(0));
        assert!(!x(&d).sorted());
        d.set_x(XSource::Row);
        assert_eq!(d.view, (0.0, 2.0));
    }

    fn file(name: &str, src: &str) -> File {
        (PathBuf::from(name).into(), Ok(Box::new(src.as_bytes().to_vec())))
    }

    #[test]
    fn files_are_joined() {
        let files = |of: &[(&str, &str)]| of.iter().map(|(name, src)| file(name, src)).collect::<Vec<_>>();
        let join = |of| Doc::read(of, true, &Open::Matching, Instant::now()).map(|mut d| d.remove(0));
        // Two devices with their own rates.
        let a: String = (0..100).map(|i| format!("2025-01-01 00:00:{:02}.{},{}\n", i / 10, i % 10, i * 2)).collect();
        let b: String = (0..10).map(|i| format!("2025-01-01 00:00:{i:02}.05,{}\n", i * 10)).collect();
        let mut of = files(&[("a.csv", &format!("time,u\n{a}")), ("b.csv", &format!("time,i\n{b}")), ("c.csv", "")]);
        of.push((PathBuf::from("d.csv").into(), Err("gone".into())));
        let mut d = join(of).unwrap();
        assert_eq!((d.table.rows, d.joined, d.messages.len()), (110, 2, 2));
        assert_eq!(d.messages[1], "d.csv is left out: gone");
        assert!(find(&d, "u").shown().unwrap().series.sparse);
        let i = d.add_computed();
        d.channels[i].source = Source::Formula("u + i".into());
        d.refresh();
        let sum = d.channels[i].shown().unwrap().series.values.clone();
        assert_eq!((sum.at(0).is_nan(), sum.at(1), sum.at(2), sum.at(109)), (true, 0.0, 2.0, 198.0 + 90.0));
        assert!(join(files(&[("c.csv", "")])).is_err());
    }

    #[test]
    fn dates_may_be_centuries_apart() {
        let d = doc("when,v\n1680-01-01 00:00:00,1\n1980-01-01 00:00:00,2\n2260-12-31 00:00:00,3\n", "");
        let days = |y, m, d| crate::time::days_from_civil(y, m, d) as f64 * 86_400.0;
        let first = days(1680, 1, 1);
        assert_eq!(x(&d).values.to_vec(), [0.0, days(1980, 1, 1) - first, days(2260, 12, 31) - first]);
        // A sum that cannot be stored is not a valid time.
        let d = doc("Datum;Zeit;v\n2260-12-30;00:00:01;1\n2260-12-31;99999:00:00;2\n", "");
        assert_eq!(x(&d).values.len(), 1);
        // Neither is one without a date or a time.
        let d = doc("Datum;Zeit;v\n1.2.2025;10:00:00;1\n;10:00:01;2\n1.2.2025;;3\n1.2.2025;10:00:03;4\n", "");
        assert_eq!((x(&d).source, x(&d).values.to_vec()), (XSource::DateClock(0, 1), vec![0.0, 3.0]));
        // The base may move as far when the file is read again.
        let mut old = doc("time,v\n2260-12-31 00:00:00,1\n2260-12-31 00:00:10,1\n", "");
        let mut new = doc("time,v\n1680-01-01 00:00:00,1\n2260-12-31 00:00:00,1\n2260-12-31 00:00:10,1\n", "");
        old.view = (2.0, 5.0);
        new.resume(&old);
        let shift = days(2260, 12, 31) - first;
        assert_eq!(new.view, (2.0 + shift, 5.0 + shift));
    }

    #[test]
    fn infinite_values_do_not_hide_the_others() {
        let mut d = doc("t,v\n0,1\n1,2\n2,1e999\n3,4\n", "");
        let y = d.fitted(0, Side::Left, None);
        assert!(y.0 < 1.0 && y.1 > 4.0 && y.1 < 5.0, "{y:?}");
        assert_eq!(find(&d, "v").at(2), f64::INFINITY);
        let i = d.add_computed();
        d.channels[i].source = Source::Formula("1 / (v - 1)".into());
        d.invalidate(i);
        assert!(d.channels[i].shown().unwrap().series.range == (0.0, 1.0));
        // As x, they have no place.
        let mut d = doc("a,v\n0,5\n1,9\n1e999,7\n", "x = \"a\"");
        assert!(x(&d).sorted() && x(&d).values.to_vec() == [0.0, 1.0] && d.view == (0.0, 1.0));
        assert_eq!(find(&d, "v").shown().unwrap().series.values.len(), 2);
        d.set_x(XSource::Row);
        assert_eq!(d.view, (0.0, 2.0));
    }

    #[test]
    fn registers_show_all_64_bits() {
        // Out of order, so that the bits have to follow the rows.
        let src = "t,flags\n3,0x8000000000000001\n0,0x8000000000000001\n1,\n2,0x3\n";
        let mut d = doc(src, "x = \"t\"\n[[channel]]\ncolumn = \"flags\"\nstyle = \"bits\"");
        assert!(d.table.columns[0].exact.is_none());
        let i = d.add_computed();
        d.channels[i].source = Source::Formula("bit(flags, 0) + 2 * bit(flags, 63) + 4 * bit(flags, 62)".into());
        d.invalidate(i);
        d.set_x(XSource::Column(0));
        let c = find(&d, "flags");
        let lanes = &c.shown().unwrap().lanes;
        assert_eq!(lanes.iter().map(|l| l.bit.unwrap()).collect::<Vec<_>>(), [0, 1, 63]);
        let row = |t: f64| d.x.as_ref().unwrap().values.iter().position(|v| v == t).unwrap();
        assert_eq!(
            [0.0, 1.0, 2.0, 3.0].map(|t| c.register(row(t))),
            [Some(1 << 63 | 1), None, Some(3), Some(1 << 63 | 1)]
        );
        let sum = [0.0, 2.0, 3.0].map(|t| d.channels[i].at(row(t)));
        assert_eq!(sum, [3.0, 1.0, 3.0]);
        assert!(d.channels[i].at(row(1.0)).is_nan());
    }

    #[test]
    fn finds_columns_that_look_like_an_x_axis() {
        let axis = |header: &str, row: &dyn Fn(i32) -> String| {
            let rows: String = (0..50).map(|i| row(i) + "\n").collect();
            doc(&format!("{header}\n{rows}"), "").x.map(|x| x.name)
        };
        let noise = |i: i32| i * 7 % 11;
        // Even steps, with jitter and a gap.
        assert_eq!(axis("y,wavelength", &|i| format!("{},{}", noise(i), 400 + 2 * i)).unwrap(), "wavelength");
        let jitter = |i: i32| 100 * i + noise(i) + if i > 30 { 5000 } else { 0 };
        assert_eq!(axis("pos,y", &|i| format!("{},{}", jitter(i), noise(i))).unwrap(), "pos");
        // The row index only if there is nothing better.
        assert_eq!(axis("n,pos,y", &|i| format!("{i},{}.5,{}", i * 3, noise(i))).unwrap(), "pos");
        assert_eq!(axis("n,y", &|i| format!("{},{}", i + 1, noise(i))).unwrap(), "n");
        // A time or date still wins.
        assert_eq!(axis("pos,t,y", &|i| format!("{},{},{}", i * 3, i * i, noise(i))).unwrap(), "t");
        // Totals, slow counters, falling values, gaps in the column and curves leave the choice to the user.
        assert_eq!(axis("total,y", &|i| format!("{},{}", i * i, noise(i))), None);
        assert_eq!(axis("parts,y", &|i| format!("{},{}", i / 3, noise(i))), None);
        assert_eq!(axis("left,y", &|i| format!("{},{}", 90 - i, noise(i))), None);
        let gaps = |i: i32| if i % 10 == 5 { ",1".into() } else { format!("{},{}", i * 2, noise(i)) };
        assert_eq!(axis("pos,y", &gaps), None);
        assert!(doc("a,b\n1,5\n2,3\n3,4\n", "").x.is_none(), "too few rows to tell");
    }

    #[test]
    fn sorts_rows_and_skips_invalid_times() {
        let d =
            doc("t,time,v\n0,2025-01-01 00:00:05,50\n1,,99\n2,2025-01-01 00:00:01,10\n3,2025-01-01 00:00:03,30\n", "");
        assert_eq!(x(&d).values.to_vec(), [0.0, 2.0, 4.0]);
        assert_eq!(d.column(2).to_vec(), [10.0, 30.0, 50.0]);
        assert!(x(&d).note.as_ref().unwrap().contains("sorted"));
    }

    #[test]
    fn time_goes_on_where_the_clock_was_set_back() {
        let time = |i: i32| format!("2025-01-01 {:02}:{:02}:{:02}", i / 3600, i / 60 % 60, i % 60);
        let at = |i: i32| time(if i < 600 { 600 + i } else { i });
        let src = "time,v\n".to_owned() + &(0..1200).map(|i| format!("{},{i}\n", at(i))).collect::<String>();
        let mut d = doc(&src, "");
        assert_eq!((x(&d).jumps.as_slice(), x(&d).turned), (&[(600.0, 600.0)][..], true));
        assert_eq!((d.view, d.column(1).at(600)), ((0.0, 1199.0), 600.0));
        assert!(x(&d).note.as_ref().unwrap().contains("set back by 10 min"));
        d.set_time(TimeConfig { backwards: Some(Backwards::Sort), ..Default::default() });
        assert_eq!((x(&d).jumps.len(), d.column(1).at(1)), (0, 600.0));
        // It is saved, too.
        assert!(toml::to_string(&d.to_config("x")).unwrap().contains("backwards = \"sort\""));
    }

    #[test]
    fn times_are_corrected_and_moved_to_a_zone() {
        let src = "time,v\n2025-07-01 10:00:00,1\n2025-07-01 10:00:10,2\n";
        let d = doc(src, "[time]\nzone = \"local\"\nshift = \"-30min\"");
        assert_eq!(axis::write_x(x(&d).kind, 10.0, 1.0, 0), "2025-07-01 11:30:10");
        assert!(Config::parse("[time]\nzone = \"Berlin\"").unwrap_err().contains("no time zone"));
    }

    #[test]
    fn automatic_layout_separates_units_and_states() {
        let mut s = String::from("time,A [V],B [V],C [A],mode,on,const,note,ErrorCode,reg\n");
        for i in 0..100 {
            let mode = if i < 50 { "RUN" } else { "IDLE" };
            let note = if i == 7 { "hello" } else { "" };
            let (on, code, reg) = (i / 20 % 2, i / 30 * 1000, i / 25);
            s += &format!("{i},{}.5,{}.25,{}.1,{mode},{on},3,{note},{code},0x{reg:X}\n", i % 7, i % 5, i % 3);
        }
        let d = doc(&s, "");
        let (a, c) = (find(&d, "A"), find(&d, "C"));
        assert_eq!((a.plot, a.side, a.style), (find(&d, "B").plot, Side::Left, Style::Line));
        assert_ne!((a.plot, a.side), (c.plot, c.side));
        assert_eq!(find(&d, "mode").style, Style::State);
        assert_eq!(find(&d, "on").style, Style::State);
        assert_eq!(find(&d, "note").style, Style::Events);
        assert_eq!(find(&d, "ErrorCode").style, Style::State);
        assert_eq!(find(&d, "reg").style, Style::Bits);
        assert_eq!((find(&d, "note").at(7), find(&d, "note").at(8).is_nan()), (0.0, true));
        assert_eq!((find(&d, "const").visible, find(&d, "const").plot), (false, None));
        assert_eq!(d.label(find(&d, "mode"), 1.0), Some("IDLE"));
    }

    /// Columns that swing between the given values, and the names that share each axis.
    fn axes(columns: &[(&str, f64, f64)]) -> (Doc, Vec<Vec<String>>) {
        let mut s = String::from("time");
        columns.iter().for_each(|(name, ..)| s += &format!(",{name}"));
        for i in 0..200 {
            s += &format!("\n{i}");
            for (n, (_, lo, hi)) in columns.iter().enumerate() {
                s += &format!(",{:.4}", lo + (hi - lo) * (i * (n + 3) % 101) as f64 / 100.0);
            }
        }
        let d = doc(&s, "");
        let mut axes = BTreeMap::<_, Vec<String>>::new();
        for c in d.channels.iter().filter(|c| c.plot.is_some()) {
            axes.entry((c.plot, c.side as u8)).or_default().push(c.name.clone());
        }
        let mut axes: Vec<_> = axes.into_values().collect();
        axes.sort();
        (d, axes)
    }

    #[test]
    fn channels_share_an_axis_if_all_stay_readable() {
        let names = |columns: &[(&str, f64, f64)]| axes(columns).1.iter().map(|a| a.join(" ")).collect::<Vec<_>>();
        // The same unit is not enough, but a steady value stays with the others.
        let volts = [("Cell [V]", 3.2, 4.1), ("Pack [V]", 380.0, 410.0), ("Aux [V]", 3.30, 3.31)];
        assert_eq!(names(&volts), ["Cell Aux", "Pack"]);
        // Without units, the range counts and not the peak.
        assert_eq!(names(&[("pressure", 1000.0, 1010.0), ("rpm", 0.0, 1400.0)]), ["pressure", "rpm"]);
        assert_eq!(names(&[("a", 0.0, 14.0), ("b", 0.0, 16.0)]), ["a b"]);
        // The closest ones come together first.
        assert_eq!(names(&[("a", 0.0, 100.0), ("b", 0.0, 13.0), ("c", 0.0, 12.0)]), ["a", "b c"]);
        // Units are never mixed.
        assert_eq!(names(&[("a [V]", 0.0, 10.0), ("b [A]", 0.0, 10.0), ("c", 0.0, 10.0)]), ["a", "b", "c"]);
    }

    #[test]
    fn numbered_channels_stay_together() {
        let names = |columns: &[(&str, f64, f64)]| axes(columns).1.iter().map(|a| a.join(" ")).collect::<Vec<_>>();
        let cells = [("Cell1", 3.2, 4.1), ("Cell2", 3.70, 3.71), ("cell_10", 3.9, 3.95), ("Aux", 3.70, 3.71)];
        assert_eq!(names(&cells), ["Aux", "Cell1 Cell2 cell_10"]);
        // Numbers alone do not make very different channels comparable, nor do missing names.
        assert_eq!(names(&[("ch1", 0.0, 5.0), ("ch2", 0.0, 1000.0)]), ["ch1", "ch2"]);
        assert_eq!(names(&[("", 3.2, 4.1), ("", 3.70, 3.71)]), ["Column 2", "Column 3"]);
    }

    #[test]
    fn channels_are_not_hidden_to_keep_others_large() {
        // Seven ranges, each a tenth of the next one, for six axes.
        let sizes = ["a", "b", "c", "d", "e", "f", "g"].into_iter().zip(0..);
        let columns: Vec<_> = sizes.map(|(name, n)| (name, 0.0, 10f64.powi(n))).collect();
        let (d, axes) = axes(&columns);
        assert_eq!((axes.len(), d.plots.len()), (6, 3));
        assert!(d.channels.iter().all(|c| c.visible));
    }

    #[test]
    fn channels_that_hardly_change_are_hidden_first() {
        let hidden = |columns: &[(&str, f64, f64)]| {
            let (d, _) = axes(columns);
            let hidden = d.channels.iter().filter(|c| !c.visible && c.name != "time");
            hidden.map(|c| c.name.clone()).collect::<Vec<_>>().join(" ")
        };
        // Eight on one axis, which shows six. The others keep the order of the file.
        let cells = |quiet: &[usize]| {
            let names = ["C1 [V]", "C2 [V]", "C3 [V]", "C4 [V]", "C5 [V]", "C6 [V]", "C7 [V]", "C8 [V]"];
            let cell =
                |(n, name)| if quiet.contains(&n) { (name, 3.7, 3.71) } else { (name, 3.2, 4.0 + n as f64 / 50.0) };
            names.into_iter().enumerate().map(cell).collect::<Vec<_>>()
        };
        assert_eq!(hidden(&cells(&[])), "C7 C8");
        assert_eq!(hidden(&cells(&[0, 3])), "C1 C4");
        assert_eq!(hidden(&cells(&[1])), "C2 C8");
        // Also if all values are far from zero.
        let far: Vec<_> = cells(&[0, 3]).iter().map(|(name, lo, hi)| (*name, lo + 1000.0, hi + 1000.0)).collect();
        assert_eq!(hidden(&far), "C1 C4");
        // Seven units for six axes. The mains have two channels, but both are steady.
        let units = [("u1 [V]", 229.0, 231.0), ("u2 [V]", 229.0, 231.0), ("i [A]", 0.0, 9.0), ("p [W]", 0.0, 9.0)];
        let more = [("n [rpm]", 0.0, 9.0), ("m [Nm]", 0.0, 9.0), ("t [K]", 0.0, 9.0), ("q [l]", 0.0, 9.0)];
        assert_eq!(hidden(&[&units[..], &more[..]].concat()), "u1 u2");
    }

    #[test]
    fn steady_channels_are_found_on_each_axis() {
        let config = "[[channel]]\ncolumn = \"*\"\n[[channel]]\nformula = \"v * 0 + 5\"\nname = \"five\"\n\
                      [[channel]]\nformula = \"missing\"\nname = \"broken\"\n\
                      [[channel]]\nformula = \"mains * 1\"\nname = \"other\"\naxis = \"right\"";
        let rows: String = (0..50).map(|i| format!("{i},{},{},3,\n", i % 10, 230.0 + (i % 3) as f64 / 10.0)).collect();
        let mut d = doc(&format!("time,v,mains,const,empty\n{rows}"), config);
        let steady = |d: &Doc, names: [&str; 6]| {
            names.map(|name| d.steadiness(d.channels.iter().position(|c| c.name == name).unwrap()))
        };
        let names = ["v", "mains", "const", "five", "other", "broken"];
        // An error must stay in sight.
        assert_eq!(steady(&d, names), [0, 0, 1, 1, 1, 0]);
        // Without the lively channel, the mains still change more than a constant.
        let v = d.channels.iter().position(|c| c.name == "v").unwrap();
        d.channels[v].visible = false;
        assert_eq!(steady(&d, names), [0, 1, 2, 2, 1, 0]);
    }

    #[test]
    fn lanes_that_never_change_are_hidden_first() {
        // Twelve columns for ten places: one repeats its text, one has too much of it, one has a single comment.
        let mut s = String::from("time,same,long,once");
        (0..9).for_each(|n| s += &format!(",on{n}"));
        for i in 0..3000 {
            let sometimes = |text: String| if i % 5 == 0 { text } else { String::new() };
            let once = if i == 7 { "hello" } else { "" };
            s += &format!("\n{i},{},{},{once}", sometimes("RUN".into()), sometimes(format!("text {i}")));
            (0..9).for_each(|n| s += &format!(",{}", i / (20 + n) % 2));
        }
        let d = doc(&s, "");
        assert_eq!((find(&d, "same").style, find(&d, "long").style), (Style::Events, Style::Events));
        let hidden: Vec<_> = d.channels.iter().filter(|c| !c.visible).map(|c| c.name.as_str()).collect();
        assert_eq!(hidden, ["same", "long"]);
    }

    #[test]
    fn a_column_switched_on_goes_to_the_axis_that_fits() {
        let columns = [("Pack [V]", 380.0, 410.0), ("Cell [V]", 3.2, 4.1), ("Limit [V]", 4.2, 4.2), ("T1", 20.0, 25.0)];
        let (mut d, _) = axes(&[&columns[..], &[("T2", 21.0, 21.0)]].concat());
        for (new, old) in [("Limit", "Cell"), ("T2", "T1")] {
            assert_eq!(find(&d, new).plot, None);
            d.place(d.channels.iter().position(|c| c.name == new).unwrap());
            assert_eq!((find(&d, new).plot, find(&d, new).side), (find(&d, old).plot, find(&d, old).side));
        }
    }

    const CONFIG: &str = r#"
        [[channel]]
        column = ["volts", "u"]
        name = "Voltage"
        [[channel]]
        formula = "Voltage * i"
        name = "Power"
        plot = 3
        [[channel]]
        formula = "Power / 2"
        name = "Half"
        [[channel]]
        column = "err"
        lookup = "errors"
        [[channel]]
        column = "flags"
        bits = { 0 = "ready", 2 = "fault" }
        [lookup.errors]
        7 = "Overheat"
    "#;
    const SOURCE: &str = "time,u,i,err,flags\n0,2,3,0,1\n1,4,5,7,5\n2,4,5,7,4\n";

    #[test]
    fn configured_channels_and_formulas() {
        let d = doc(SOURCE, CONFIG);
        let half = find(&d, "Half").shown().unwrap();
        assert_eq!(half.series.values.to_vec(), [3.0, 10.0, 10.0]);
        assert_eq!(d.plots.len(), 2, "the unused plot 2 is dropped");
        assert_eq!(d.label(find(&d, "err"), 7.0), Some("Overheat"));
        let bits = find(&d, "flags").shown().unwrap();
        assert_eq!(bits.lanes.iter().map(|l| l.bit.unwrap()).collect::<Vec<_>>(), [0, 2]);
        assert_eq!(bits.lanes[1].runs.start, [0, 1]);
        assert_eq!(find(&d, "i").plot, None);
        assert!(d.messages.is_empty(), "{:?}", d.messages);
    }

    #[test]
    fn bits_without_a_lane_were_never_set() {
        let config = r#"
            [[channel]]
            column = "flags"
            name = "Flags"
            [channel.bits]
            0 = "ready"
            1 = "door"
            2 = { name = "valve", on = "heat", off = "cool", color = "red" }
            3 = { name = "alarm", always = true }
        "#;
        let d = doc(SOURCE, config);
        let c = find(&d, "Flags");
        let lanes = |c: &Channel| c.shown().unwrap().lanes.iter().map(|l| l.bit).collect::<Vec<_>>();
        assert_eq!(lanes(c), [Some(0), Some(2), Some(3)]);
        assert_eq!(c.unset_bits(), ["door"]);
        assert_eq!(
            (c.bit_state(2, true), c.bit_state(2, false), c.bit_state(0, true)),
            (Some("heat"), Some("cool"), None)
        );
        assert_eq!((c.lane_ink(Some(2)), c.lane_ink(Some(0))), (Ink::parse("red").unwrap(), c.ink));
        // One lane has to stay, or there would be nothing to click.
        let d = doc(SOURCE, "[[channel]]\ncolumn = \"flags\"\nbits = { 1 = \"door\" }");
        assert_eq!(lanes(find(&d, "flags")), [None]);
    }

    #[test]
    fn names_in_other_languages() {
        let config = r#"
            [[channel]]
            column = "u"
            name = { en = "Voltage", de = "Spannung" }
            [[channel]]
            formula = "Spannung * 2 + Voltage"
            name = "Sum"
        "#;
        let mut d = doc(SOURCE, config);
        assert_eq!(find(&d, "Sum").shown().unwrap().series.values.to_vec(), [6.0, 12.0, 12.0]);
        assert!(toml::to_string(&d.to_config("x")).unwrap().contains("Spannung"));
        let uses = d.uses(0);
        d.rename(0, "U".into(), &uses);
        assert_eq!(d.channels[1].source, Source::Formula("U * 2 + U".into()));
        assert_eq!(d.to_config("x").channels[0].name, Some("U".into()));
    }

    #[test]
    fn formulas_without_their_columns_are_left_out() {
        let config = r#"
            [[channel]]
            column = "p"
            name = "Pressure"
            [[channel]]
            formula = "Pressure * 2"
            name = "Twice"
            [[channel]]
            formula = "Twice * 2"
            name = "Four times"
            [[channel]]
            formula = "u * 2"
            name = "Other"
            [[channel]]
            formula = "typo * 2"
            name = "Wrong"
        "#;
        let d = doc(SOURCE, config);
        let shown: Vec<_> = d.channels.iter().filter(|c| c.visible).map(|c| c.name.as_str()).collect();
        assert_eq!(shown, ["Other", "Wrong"]);
        assert!(find(&d, "Wrong").error().is_some());
        assert_eq!(d.messages, ["1 configured column is not in this file: p"]);
        // What a shared config has for other devices is nothing to warn about.
        let mut config = Config::parse(config).unwrap();
        config.channels[0].inherited = true;
        let d = Doc::for_tests(csv::load(SOURCE.as_bytes(), &Default::default()).unwrap(), config);
        assert!(d.messages.is_empty());
        assert_eq!(d.remarks, ["1 included column is not in this file: p"]);
    }

    #[test]
    fn settings_of_plots_stay_with_their_numbers() {
        let config = Config::parse(
            "[[plot]]\nvisible = false\n[[plot]]\nleft = { max = 9 }\n[[channel]]\ncolumn = 'gone'\n\
             [[channel]]\ncolumn = 'v'\nplot = 2",
        );
        let table = csv::load(b"time,v\n0,1\n1,2\n", &Default::default()).unwrap();
        let mut d = Doc::for_tests(table, config.unwrap());
        assert_eq!((d.plots.len(), d.plots[0].hidden, d.plots[0].axes[0].fixed.1), (1, false, Some(9.0)));
        // Another zone changes nothing about the values.
        d.plots[0].axes[0].manual = true;
        d.set_time(TimeConfig { zone: Some(Zone::Local), ..d.time.clone() });
        assert!(d.plots[0].axes[0].manual);
    }

    #[test]
    fn states_stay_states_next_to_a_faster_file() {
        let at = |s: usize| format!("2025-01-01 00:{:02}:{:02}", s / 60, s % 60);
        let slow: String = (0..60).map(|n| format!("{},{}\n", at(n * 10), ["ON", "OFF"][n / 30])).collect();
        let fast: String = (0..600).map(|n| format!("{},{}\n", at(n), n * n)).collect();
        let files = [format!("time,mode\n{slow}"), format!("time,v\n{fast}")];
        let files = files.map(|f| file("x.csv", &f)).into_iter().collect();
        let mut d = Doc::read(files, true, &Open::Matching, Instant::now()).unwrap().remove(0);
        let mode = d.channels.iter().position(|c| c.name == "mode").unwrap();
        assert_eq!(d.channels[mode].style, Style::State);
        d.channels[mode].style = Style::Events;
        d.invalidate(mode);
        assert_eq!(d.channels[mode].shown().unwrap().lanes[0].runs.start.len(), 2);
    }

    #[test]
    fn saved_configs_restore_the_view() {
        let d = doc(SOURCE, CONFIG);
        let saved = d.to_config("Saved");
        assert_eq!(saved.rule.columns, ["u", "err", "flags"]);
        let text = toml::to_string_pretty(&saved).unwrap();
        let again = doc(SOURCE, &text);
        assert_eq!(again.to_config("Saved"), saved);
        assert_eq!(find(&again, "Voltage").ink, find(&d, "Voltage").ink);
    }

    #[test]
    fn tables_within_files_are_joined() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/files");
        let input = |file: &str, parts: &[&str]| Input {
            path: dir.join(file),
            parts: parts.iter().map(|p| p.to_string()).collect(),
        };
        let join = |of: &[Input]| Doc::open_files(of, true, &Open::Matching).map(|mut d| d.remove(0));
        // Both sheets have the same times, so their rows become one.
        let d = join(&[input("several.xlsx", &[])]).unwrap();
        assert_eq!((d.table.rows, d.joined, d.several), (120, 2, true));
        assert!(find(&d, "gear").shown().is_some() && d.messages.is_empty(), "{:?}", d.messages);
        assert_eq!(d.columns.iter().filter(|c| *c == "time").count(), 1);
        // One of them, and a file of another format.
        let d = join(&[input("several.xlsx", &["Gears"]), input("snappy.parquet", &[])]).unwrap();
        assert_eq!((d.joined, d.several), (2, false));
        assert!(d.columns.contains(&"gear".to_owned()));
        // What is gone does not keep the others from opening.
        let d = join(&[input("several.xlsx", &["Gears", "Ride", "Gone"])]).unwrap();
        assert_eq!((d.joined, d.messages.len()), (2, 1));
        assert!(d.messages[0].contains("“Gone”"), "{:?}", d.messages);
    }

    #[test]
    fn folders_prefer_tables_to_notes() {
        let dir = std::env::temp_dir().join(format!("graph-dracula-kinds-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let list = |names: &[&str]| {
            names.iter().for_each(|n| std::fs::write(dir.join(n), "").unwrap());
            tables_in(&dir).unwrap().iter().map(|p| name_of(p)).collect::<Vec<_>>()
        };
        assert_eq!(list(&["readme.txt", "~$a.xlsx", ".b.csv"]), ["readme.txt"]);
        assert_eq!(list(&["a.xlsx", "info.json"]), ["a.xlsx"]);
        assert_eq!(list(&["log.csv", "log.1.CSV.gz", "log.2.csv.zst"]), ["log.1.CSV.gz", "log.2.csv.zst", "log.csv"]);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn sheets_are_documents() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/files/several.xlsx");
        let open = |part: Option<&str>| {
            let parts = part.iter().map(|p| p.to_string()).collect();
            Doc::open(&Input { path: path.clone(), parts }, &Open::Matching)
        };
        let docs = open(None).unwrap();
        let names: Vec<_> = docs.iter().map(|d| d.part.as_deref().unwrap()).collect();
        assert_eq!(names, ["Ride", "Gears"], "no empty sheets and no notes");
        assert!(docs.iter().all(|d| d.several && d.x.as_ref().unwrap().name == "time"));
        assert_eq!((docs[0].channels.len(), docs[1].channels.len()), (4, 1));
        // Only this one is read again.
        let gears = open(Some("Gears")).unwrap();
        assert_eq!((gears.len(), gears[0].part.as_deref()), (1, Some("Gears")));
        assert!(open(Some("Gone")).err().unwrap().text.contains("“Gone”"));
    }

    /// A file that is written again while it is open.
    struct Live(PathBuf);

    impl Live {
        fn new(name: &str) -> Self {
            Self(std::env::temp_dir().join(format!("graph-dracula-{}-{name}.csv", std::process::id())))
        }

        fn write(&self, header: &str, rows: std::ops::Range<i32>, row: impl Fn(i32) -> String) {
            let rows: String = rows.map(|i| row(i) + "\n").collect();
            std::fs::write(&self.0, format!("{header}\n{rows}")).unwrap();
        }

        fn open(&self) -> Doc {
            Doc::open(&self.0.clone().into(), &Open::Matching).unwrap().remove(0)
        }

        fn again(&self, d: &Doc) -> Doc {
            let mut new = Doc::open(&self.0.clone().into(), &Open::Again(Box::new(d.arrangement()))).unwrap().remove(0);
            new.resume(d);
            new
        }
    }

    impl Drop for Live {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    fn settings(d: &Doc) -> Vec<(String, Option<usize>, bool)> {
        d.channels.iter().map(|c| (c.name.clone(), c.plot, c.visible)).collect()
    }

    fn timed(i: i32) -> String {
        format!("2025-01-01 00:00:{i:02},{},{}", i * i, i * 2)
    }

    #[test]
    fn a_reload_keeps_the_view() {
        let f = Live::new("view");
        f.write("time,a,b", 0..11, timed);
        let mut d = f.open();
        assert!(d.arrangement().edited.is_none());
        f.write("time,a,b", 0..21, timed);
        d = f.again(&d);
        assert_eq!(d.view, (0.0, 20.0), "everything stays in view");
        d.view = (2.0, 5.0);
        let b = d.channels.iter().position(|c| c.name == "b").unwrap();
        d.rename(b, "double".into(), &[]);
        d.move_to(b, 1);
        // The first rows are gone, and the times count from a later one.
        f.write("time,a,b", 1..31, timed);
        for _ in 0..2 {
            let before = settings(&d);
            d = f.again(&d);
            assert_eq!(d.view, (1.0, 4.0), "the same times");
            assert_eq!((settings(&d), d.plots.len()), (before, 2));
            assert_eq!(d.config, Config::default());
        }
        d.view = (19.0, 29.0);
        f.write("time,a,b", 1..41, timed);
        assert_eq!(f.again(&d).view, (29.0, 39.0), "follows the end");
    }

    #[test]
    fn plots_keep_how_they_were_set_up() {
        let f = Live::new("plots");
        let row = |i: i32| format!("2025-01-01 00:00:{i:02},{},{}", i % 7, i % 5 * 100);
        f.write("time,a (V),b (W)", 0..50, row);
        let mut d = f.open();
        d.move_to(1, 9);
        let copy = d.duplicate(0);
        assert_eq!((d.plots.len(), d.channels[copy].plot, d.channels[copy].name.as_str()), (3, Some(2), "a"));
        d.plots[0].height = 2.0;
        d.plots[1].hidden = true;
        d.plots[2].axes[0].fixed = (Some(-1.0), None);
        d.plots[2].axes[0].ignore_outliers = true;
        let set = |d: &Doc| {
            let axis = |p: &Plot| (p.height, p.hidden, p.axes[0].fixed.0, p.axes[0].ignore_outliers);
            d.plots.iter().map(axis).collect::<Vec<_>>()
        };
        f.write("time,a (V),b (W)", 0..60, row);
        let again = f.again(&d);
        assert_eq!(set(&again), set(&d));
        let saved =
            Doc::for_tests(csv::load(&std::fs::read(&f.0).unwrap(), &Default::default()).unwrap(), d.to_config("x"));
        assert_eq!(set(&saved), set(&d));
        // Switching a channel on brings its plot back, and one plot always stays.
        let b = d.channels.iter().position(|c| c.plot == Some(1)).unwrap();
        d.toggle(b);
        assert!(!d.plots[1].hidden && d.channels[b].visible);
        d.plots.iter_mut().for_each(|p| p.hidden = true);
        d.prune();
        assert!(d.plots.iter().all(|p| !p.hidden));
    }

    #[test]
    fn all_channels_or_all_but_one_are_hidden() {
        let f = Live::new("alone");
        f.write("time,a,b,c,d", 0..20, |i| format!("2025-01-01 00:00:{i:02},{},{},{},{}", i % 7, i % 4, i % 3, i % 5));
        let mut d = f.open();
        let [a, b, c, e] = ["a", "b", "c", "d"].map(|n| d.channels.iter().position(|c| c.name == n).unwrap());
        d.move_to(b, 9);
        d.toggle(e);
        let shown = |d: &Doc| (0..d.channels.len()).filter(|i| d.channels[*i].visible).collect::<Vec<_>>();
        assert_eq!(shown(&d), [a, b, c]);
        d.show_only(a);
        assert_eq!(shown(&d), [a]);
        d.show_only(b);
        assert_eq!(shown(&d), [b]);
        d.show_only(b);
        assert_eq!(shown(&d), [a, b, c], "those from before the first");
        // Others that are switched on meanwhile count as well.
        d.show_only(a);
        d.toggle(e);
        d.show_only(a);
        d.show_only(a);
        assert_eq!(shown(&d), [a, e]);
        // One in a hidden plot brings the plot back, but nothing else in it.
        let plot = d.channels[b].plot.unwrap();
        d.move_to(c, plot);
        d.plots[plot].hidden = true;
        d.show_only(b);
        assert!(shown(&d) == [b] && !d.plots[plot].hidden);
        d.show_only(b);
        d.hide_all();
        assert!(shown(&d).is_empty() && d.plots.len() == 2);
        // After that, nothing comes back by itself.
        d.toggle(c);
        d.show_only(c);
        assert_eq!(shown(&d), [c]);
        assert!(shown(&f.again(&d)) == [c]);
    }

    #[test]
    fn a_reload_finds_columns_by_name() {
        let f = Live::new("names");
        f.write("a,b,time", 0..20, |i| format!("{},{},2025-01-01 00:00:{i:02}", i * 3 % 7, i * i));
        let mut d = f.open();
        f.write("time,b", 0..20, |i| format!("2025-01-01 00:00:{i:02},{}", i * i));
        assert_eq!(f.again(&d).x.unwrap().name, "time");
        let b = d.channels.iter().position(|c| c.name == "b").unwrap();
        d.rename(b, "square".into(), &[]);
        f.write("id,b,time,new", 0..20, |i| format!("{},{},2025-01-01 00:00:{i:02},{i}", 100 - i, i * i));
        let e = f.again(&d);
        assert_eq!(e.x.as_ref().unwrap().name, "time");
        assert_eq!(find(&e, "square").at(3), 9.0);
        assert_eq!((find(&e, "new").plot, find(&e, "id").visible), (None, false));
    }

    #[test]
    fn a_reload_keeps_all_edits() {
        // Without a time column, the x axis is chosen by hand.
        let f = Live::new("edits");
        let row = |i: i32| format!("{},{}", i * 7 % 5, i * 3 % 11);
        f.write("a,b", 0..20, row);
        let mut d = f.open();
        assert!(d.x.is_none());
        d.set_x(XSource::Row);
        assert!(d.arrangement().edited.is_none());
        let a = d.channels.iter().position(|c| c.name == "a").unwrap();
        d.rename(a, "Voltage".into(), &[]);
        let twice = d.add_computed();
        d.channels[twice].source = Source::Formula("Voltage * 2".into());
        d.invalidate(twice);
        (d.channels[a].plot, d.channels[a].visible) = (None, false);
        d.prune();
        f.write("a,b", 0..30, row);
        let mut e = f.again(&d);
        assert_eq!(settings(&e), settings(&d));
        assert!(e.channels.iter().all(|c| c.error().is_none()));
        assert_eq!(e.x.as_ref().unwrap().values.len(), 30);
        // A column that serves as x axis for a while comes back.
        let b = e.columns.iter().position(|c| c == "b").unwrap();
        e.set_x(XSource::Column(b));
        let mut e = f.again(&e);
        e.set_x(XSource::Row);
        assert_eq!(settings(&e), settings(&d));
    }

    #[test]
    fn files_without_data_are_errors() {
        let f = Live::new("empty");
        let fails = || Doc::open(&f.0.clone().into(), &Open::Matching).err().unwrap();
        assert!(fails().unreadable && fails().text.contains("does not exist"));
        f.write("time,a,b", 0..0, timed);
        assert!(!fails().unreadable && fails().text.contains("no rows"));
    }

    #[test]
    fn deleting_a_channel_updates_formulas() {
        let config = "[[channel]]\nformula = \"a * 2\"\nname = \"twice\"\n\
                      [[channel]]\nformula = \"twice + 1\"\nname = \"sum\"\n\
                      [[channel]]\nformula = \"a + 1\"\nname = \"other\"";
        let mut d = doc("time,a\n0,1\n1,2\n2,3\n", config);
        assert!(d.channels.iter().all(|c| c.error().is_none()));
        let i = d.channels.iter().position(|c| c.name == "twice").unwrap();
        d.delete(i);
        assert!(find(&d, "sum").error().is_some_and(|e| e.contains("twice")));
        assert_eq!(find(&d, "other").at(2), 4.0);
    }

    #[test]
    fn renaming_a_channel_updates_formulas() {
        let config = "[[channel]]\nformula = \"a * 2\"\nname = \"twice\"\n\
                      [[channel]]\nformula = \"Twice + b + twice\"\nname = \"sum\"\n\
                      [[channel]]\nformula = \"b * 10\"\nname = \"tens\"\n\
                      [[channel]]\nformula = \"double + 1\"\nname = \"broken\"";
        let mut d = doc("time,a,b\n0,1,5\n1,2,6\n2,3,7\n", config);
        let at = |d: &Doc, name: &str| d.channels.iter().position(|c| c.name == name).unwrap();
        let formula = |d: &Doc, name: &str| match &find(d, name).source {
            Source::Formula(f) => f.clone(),
            Source::Column(_) => panic!("{name} is a column"),
        };
        assert_eq!(find(&d, "sum").at(2), 19.0);
        assert!(find(&d, "broken").error().is_some());
        // On the way, the name is empty and the same as that of a column that formulas use.
        let i = at(&d, "twice");
        let uses = d.uses(i);
        for name in ["", "b", "b x", "double"] {
            d.rename(i, name.into(), &uses);
        }
        assert_eq!(formula(&d, "sum"), "double + b + double");
        assert_eq!((formula(&d, "tens"), formula(&d, "double")), ("b * 10".into(), "a * 2".into()));
        assert_eq!((find(&d, "sum").at(2), find(&d, "tens").at(2)), (19.0, 70.0));
        assert_eq!(find(&d, "broken").at(2), 7.0, "the name it was missing");
        d.rename(i, "2 x a".into(), &d.uses(i));
        assert_eq!(formula(&d, "sum"), "\"2 x a\" + b + \"2 x a\"");
        assert_eq!(find(&d, "sum").at(2), 19.0);
    }

    #[test]
    fn circular_formulas_are_errors() {
        let src = "[[channel]]\nname=\"a\"\nformula=\"b+1\"\n[[channel]]\nname=\"b\"\nformula=\"a+1\"";
        let d = doc("time,v\n0,1\n1,2\n", src);
        assert!(find(&d, "a").error().unwrap().contains("refers back"));
    }

    #[test]
    fn short_names_stay_unique() {
        let n = |v: &[&str]| short_names(&v.iter().map(|s| s.to_string()).collect::<Vec<_>>());
        assert_eq!(n(&["A.B.Temp", "A.C.Temp", "A.C.Speed"]), ["B.Temp", "C.Temp", "Speed"]);
        assert_eq!(n(&["Flow l/min", "x.y"]), ["Flow l/min", "x.y"]);
    }

    #[test]
    fn a_folder_may_have_more_files_than_can_be_open() {
        let dir = std::env::temp_dir().join(format!("graph-dracula-many-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        for i in 0..400 {
            std::fs::write(dir.join(format!("{i}.csv")), format!("time,v\n{},1\n{},2\n", i * 2, i * 2 + 1)).unwrap();
        }
        let docs = Doc::open_files(&[dir.clone().into()], false, &Open::Matching).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!((docs[0].joined, docs[0].table.rows, docs[0].messages.len()), (400, 800, 0));
    }
}
