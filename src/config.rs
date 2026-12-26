//! Config files (TOML) that are matched against files, and app settings.

use crate::{
    csv::{Overrides, find_columns, glob},
    time::{Backwards, Length},
    zone::Zone,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs, io,
    path::{Path, PathBuf},
    sync::OnceLock,
};

/// Name of a config that applies to the files in its folder.
pub const LOCAL_FILE: &str = "graph-dracula.toml";

/// A text, or one for each language.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(untagged, expecting = "expected a text, or one for each language such as { en = \"…\", de = \"…\" }")]
pub enum Text {
    One(String),
    Each(BTreeMap<String, String>),
}

impl Text {
    pub fn get(&self) -> &str {
        self.pick(language())
    }

    /// The text in `language`, such as `de` or `de-AT`, or else in English, or else the first one.
    fn pick(&self, language: &str) -> &str {
        match self {
            Self::One(s) => s,
            Self::Each(all) => {
                let general = language.split(['-', '_', '.']).next().unwrap_or_default();
                let found = [language, general, "en"].into_iter().find_map(|l| all.get(l));
                found.or(all.values().next()).map_or("", String::as_str)
            }
        }
    }

    /// The text in every language.
    pub fn all(&self) -> Vec<&str> {
        match self {
            Self::One(s) => vec![s],
            Self::Each(all) => all.values().map(String::as_str).collect(),
        }
    }
}

impl From<&str> for Text {
    fn from(s: &str) -> Self {
        Self::One(s.to_owned())
    }
}

static LANGUAGE: OnceLock<String> = OnceLock::new();

/// Sets the language of names from configs, if it should differ from that of the system. Call before loading any.
pub fn set_language(language: &str) {
    let _ = LANGUAGE.set(language.to_owned());
}

fn language() -> &'static str {
    LANGUAGE.get_or_init(|| {
        #[cfg(test)]
        return "en".into();
        #[cfg(all(target_arch = "wasm32", not(test)))]
        return crate::web::language();
        #[cfg(not(any(target_arch = "wasm32", test)))]
        sys_locale::get_locale().unwrap_or_default()
    })
}

#[derive(Clone, Default, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub name: String,
    /// Configs to build upon, next to this one or in the config folder. One that ends in `?` may be missing.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub include: Vec<String>,
    /// Column for the x axis; detected if absent.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub x: Option<String>,
    #[serde(rename = "match", skip_serializing_if = "Match::is_empty")]
    pub rule: Match,
    #[serde(skip_serializing_if = "Overrides::is_empty")]
    pub csv: Overrides,
    #[serde(skip_serializing_if = "TimeConfig::is_empty")]
    pub time: TimeConfig,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<SourceConfig>,
    #[serde(rename = "plot", skip_serializing_if = "Vec::is_empty")]
    pub plots: Vec<PlotConfig>,
    #[serde(rename = "channel", skip_serializing_if = "Vec::is_empty")]
    pub channels: Vec<ChannelConfig>,
    /// Tables of integer code → text.
    #[serde(rename = "lookup", skip_serializing_if = "BTreeMap::is_empty")]
    pub lookups: BTreeMap<String, BTreeMap<String, Entry>>,
    #[serde(skip)]
    pub path: Option<PathBuf>,
    /// What `include` was in the file. All of it is part of this by now.
    #[serde(skip)]
    pub included: Vec<String>,
}

/// How to read and show the times of the x axis.
#[derive(Clone, Default, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct TimeConfig {
    /// `local`, `utc` or an offset such as `+02:00`; as in the file if absent.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub zone: Option<Zone>,
    /// Corrects a clock that was wrong.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub shift: Option<Length>,
    /// For times that jump back; decided by the data if absent.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub backwards: Option<Backwards>,
}

impl TimeConfig {
    fn is_empty(&self) -> bool {
        *self == Self::default()
    }

    fn over(self, base: Self) -> Self {
        Self {
            zone: self.zone.or(base.zone),
            shift: self.shift.or(base.shift),
            backwards: self.backwards.or(base.backwards),
        }
    }
}

/// A server to load the rows from. Texts may have `{from}` and `{to}` in them, the name of a choice, or
/// `{secret:name}` for what the user is asked for once.
#[derive(Clone, Default, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SourceConfig {
    /// Addresses that answer with tables. The rows of several are joined.
    #[serde(deserialize_with = "one_or_several", skip_serializing_if = "Vec::is_empty")]
    pub url: Vec<String>,
    /// An address that answers with the last row there is.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub latest: Option<String>,
    /// Sent along to `url`, which makes the request a POST.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub body: Option<String>,
    /// How much time to load at once.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub span: Option<Length>,
    /// Accepts any certificate of the server.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub insecure: bool,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub headers: BTreeMap<String, String>,
    /// What the user picks before the data is loaded.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub choices: BTreeMap<String, Choices>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(untagged, expecting = "expected a list of texts, or a table with `url` and `column`")]
pub enum Choices {
    List(Vec<String>),
    /// The entries are in a column of a table; the last one if absent.
    Fetched {
        url: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        column: Option<String>,
    },
}

fn one_or_several<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Vec<String>, D::Error> {
    Ok(match Names::deserialize(d)? {
        Names::One(name) => vec![name],
        Names::Any(names) => names,
    })
}

impl SourceConfig {
    fn over(self, base: Self) -> Self {
        let (mut headers, mut choices) = (base.headers, base.choices);
        headers.extend(self.headers);
        choices.extend(self.choices);
        Self {
            url: if self.url.is_empty() { base.url } else { self.url },
            latest: self.latest.or(base.latest),
            body: self.body.or(base.body),
            span: self.span.or(base.span),
            insecure: self.insecure || base.insecure,
            headers,
            choices,
        }
    }
}

/// What a code stands for.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(untagged, expecting = "expected a text, or a table with `text` and `detail`")]
pub enum Entry {
    Full {
        text: Text,
        /// Shown on demand, such as the cause of an error.
        detail: Text,
    },
    Text(Text),
}

impl Entry {
    pub fn text(&self) -> &Text {
        match self {
            Self::Text(text) | Self::Full { text, .. } => text,
        }
    }

    pub fn detail(&self) -> Option<&Text> {
        match self {
            Self::Full { detail, .. } => Some(detail),
            Self::Text(_) => None,
        }
    }
}

/// How to show a bit of a register.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(untagged, expecting = "expected a name, or a table with `name`, `on`, `off`, `color` and `always`")]
pub enum Bit {
    Full(BitDetails),
    Name(Text),
}

#[derive(Clone, Default, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct BitDetails {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<Text>,
    /// What it means if the bit is set, such as `heating`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub on: Option<Text>,
    /// What it means if the bit is not set, such as `cooling`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub off: Option<Text>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub color: Option<String>,
    /// Shows the bit even if it is never set.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub always: bool,
}

impl Bit {
    pub fn details(&self) -> BitDetails {
        match self {
            Self::Full(d) => d.clone(),
            Self::Name(name) => BitDetails { name: Some(name.clone()), ..Default::default() },
        }
    }
}

impl From<BitDetails> for Bit {
    fn from(d: BitDetails) -> Self {
        match d {
            BitDetails { name: Some(name), on: None, off: None, color: None, always: false } => Self::Name(name),
            d => Self::Full(d),
        }
    }
}

/// All given conditions must hold.
#[derive(Clone, Default, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Match {
    /// Pattern for the file name, e.g. `"battery_*.csv"`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
    /// Column names (or patterns) that must exist.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub columns: Vec<String>,
}

impl Match {
    fn is_empty(&self) -> bool {
        self.file.is_none() && self.columns.is_empty()
    }
}

#[derive(Clone, Default, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PlotConfig {
    /// Share of the window height relative to the other plots.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub height: Option<f32>,
    /// Hides the plot with all its channels if false.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub visible: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub left: Option<AxisConfig>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub right: Option<AxisConfig>,
}

#[derive(Clone, Default, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct AxisConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub label: Option<Text>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub min: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max: Option<f64>,
    /// Keeps single values that are far off from flattening the lines.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub ignore_outliers: bool,
}

#[derive(Clone, Copy, Default, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Side {
    #[default]
    Left,
    Right,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Style {
    Line,
    /// Holds each value until the next sample.
    Step,
    /// One on/off lane per bit.
    Bits,
    /// One lane with a labelled block per value.
    State,
    /// Vertical markers where the value changes to something non-empty.
    Events,
}

impl Style {
    pub const ALL: [(Style, &'static str); 5] = [
        (Style::Line, "Line"),
        (Style::Step, "Step"),
        (Style::Bits, "Bits"),
        (Style::State, "States"),
        (Style::Events, "Events"),
    ];

    pub fn on_axis(self) -> bool {
        matches!(self, Style::Line | Style::Step)
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Names {
    One(String),
    /// Alternatives; the first one present in the file is used.
    Any(Vec<String>),
}

#[derive(Clone, Default, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ChannelConfig {
    /// From an included config, which may be meant for other files as well.
    #[serde(skip)]
    pub inherited: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub column: Option<Names>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub formula: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<Text>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unit: Option<String>,
    /// Number of the plot, from 1.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plot: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub axis: Option<Side>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub color: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub style: Option<Style>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub decimals: Option<u8>,
    /// Name of a `[lookup.*]` table.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lookup: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub visible: Option<bool>,
    /// Bit number → label.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub bits: BTreeMap<String, Bit>,
}

impl ChannelConfig {
    /// What this one leaves out is taken from `base`.
    fn over(self, base: Self) -> Self {
        let source = self.column.is_some() || self.formula.is_some();
        let (column, formula) = if source { (self.column, self.formula) } else { (base.column, base.formula) };
        let mut bits = base.bits;
        bits.extend(self.bits);
        // One name is enough to refer to a channel that has several.
        let name = match self.name {
            Some(Text::One(_)) if base.name.is_some() => base.name,
            name => name.or(base.name),
        };
        Self {
            inherited: !source && base.inherited,
            column,
            formula,
            name,
            unit: self.unit.or(base.unit),
            plot: self.plot.or(base.plot),
            axis: self.axis.or(base.axis),
            color: self.color.or(base.color),
            style: self.style.or(base.style),
            decimals: self.decimals.or(base.decimals),
            lookup: self.lookup.or(base.lookup),
            visible: self.visible.or(base.visible),
            bits,
        }
    }

    fn is_named_like(&self, o: &Self) -> bool {
        let names = |c: &Self| c.name.iter().flat_map(Text::all).map(str::to_owned).collect::<Vec<_>>();
        names(self).iter().any(|n| names(o).contains(n))
    }
}

/// The text of a config. In the browser, only the samples have one.
fn read(path: &Path) -> io::Result<String> {
    #[cfg(target_arch = "wasm32")]
    return crate::web::sample_config(path).ok_or(io::ErrorKind::NotFound.into());
    #[cfg(not(target_arch = "wasm32"))]
    fs::read_to_string(path)
}

fn file_name(path: &Path) -> String {
    path.file_name().unwrap_or_default().to_string_lossy().into_owned()
}

/// Lookup keys may be decimal or `0x` hex.
pub fn code(key: &str) -> Option<i64> {
    let k = key.trim();
    match k.strip_prefix("0x").or(k.strip_prefix("0X")) {
        Some(hex) => i64::from_str_radix(hex, 16).ok(),
        None => k.parse().ok(),
    }
}

impl Config {
    #[cfg(test)]
    pub fn parse(src: &str) -> Result<Self, String> {
        let c = Self::read(src)?;
        c.check()?;
        Ok(c)
    }

    fn read(src: &str) -> Result<Self, String> {
        toml::from_str(src).map_err(|e| e.to_string().trim_end().to_owned())
    }

    /// Finds mistakes that depend on more than one entry.
    fn check(&self) -> Result<(), String> {
        for (i, ch) in self.channels.iter().enumerate() {
            let at = format!("channel {} ({})", i + 1, ch.name.as_ref().map_or("unnamed", Text::get));
            if ch.column.is_some() == ch.formula.is_some() {
                return Err(format!("{at} needs either `column` or `formula`"));
            }
            if ch.plot == Some(0) {
                return Err(format!("{at}: plots are numbered from 1"));
            }
            if let Some(l) = &ch.lookup
                && !self.lookups.contains_key(l)
            {
                return Err(format!("{at} uses the missing table [lookup.{l}]"));
            }
            if let Some(k) = ch.bits.keys().find(|k| !matches!(code(k), Some(0..=63))) {
                return Err(format!("{at}: “{k}” is not a bit number from 0 to 63"));
            }
        }
        for (name, table) in &self.lookups {
            if let Some(k) = table.keys().find(|k| code(k).is_none()) {
                return Err(format!("[lookup.{name}]: “{k}” is not an integer"));
            }
        }
        if let Some((name, _)) = self.csv.scale.iter().find(|(_, f)| **f == 0.0 || !f.is_finite()) {
            return Err(format!("[csv.scale]: the factor for “{name}” has to be a number other than 0"));
        }
        if let Some(s) = &self.source {
            crate::source::check(s).map_err(|e| format!("[source]: {e}"))?;
        }
        Ok(())
    }

    pub fn load(path: &Path) -> Result<Self, String> {
        Self::load_with_includes(path, &mut Vec::new())?.checked(path)
    }

    fn checked(mut self, path: &Path) -> Result<Self, String> {
        self.check().map_err(|e| format!("{}: {e}", file_name(path)))?;
        if self.name.is_empty() {
            self.name = path.file_stem().unwrap_or_default().to_string_lossy().into_owned();
        }
        self.path = Some(path.to_owned());
        Ok(self)
    }

    /// `parents` are the configs that led to this one.
    fn load_with_includes(path: &Path, parents: &mut Vec<PathBuf>) -> Result<Self, String> {
        let name = file_name(path);
        if parents.iter().any(|p| p == path) {
            return Err(format!("{name} includes itself"));
        }
        let mut own = read(path).map_err(|e| e.to_string()).and_then(|src| Self::read(&src));
        let own = own.as_mut().map_err(|e| format!("{name}: {e}"))?;
        parents.push(path.to_owned());
        let mut all = Self::default();
        let included = std::mem::take(&mut own.include);
        for include in &included {
            let file = include.strip_suffix('?').unwrap_or(include);
            let places = [path.parent().unwrap_or(Path::new("")).join(file), config_dir().join(file)];
            match places.iter().find(|p| p.is_file()) {
                Some(p) => all = Self::load_with_includes(p, parents)?.over(all),
                None if include.ends_with('?') => {}
                None => return Err(format!("{name}: there is no {file} to include")),
            }
        }
        parents.pop();
        Ok(Self { included, ..std::mem::take(own).over(all) })
    }

    /// Builds upon `base`. A channel changes the one of `base` that has the same name, or else comes after them.
    fn over(self, base: Self) -> Self {
        let mut columns = base.rule.columns;
        columns.extend(self.rule.columns.into_iter().filter(|c| !columns.contains(c)).collect::<Vec<_>>());
        let mut channels = base.channels;
        channels.iter_mut().for_each(|c| c.inherited = true);
        let mut changed = vec![false; channels.len()];
        for c in self.channels {
            match (0..changed.len()).find(|i| !changed[*i] && c.is_named_like(&channels[*i])) {
                Some(i) => {
                    channels[i] = c.over(std::mem::take(&mut channels[i]));
                    changed[i] = true;
                }
                None => channels.push(c),
            }
        }
        let mut lookups = base.lookups;
        for (name, table) in self.lookups {
            lookups.entry(name).or_default().extend(table);
        }
        Self {
            name: self.name,
            include: Vec::new(),
            x: self.x.or(base.x),
            rule: Match { file: self.rule.file.or(base.rule.file), columns },
            csv: self.csv.over(base.csv),
            time: self.time.over(base.time),
            source: match (self.source, base.source) {
                (Some(own), Some(base)) => Some(own.over(base)),
                (own, base) => own.or(base),
            },
            plots: if self.plots.is_empty() { base.plots } else { self.plots },
            channels,
            lookups,
            path: None,
            included: Vec::new(),
        }
    }

    /// How specifically this config matches; `None` if it does not.
    pub fn score(&self, file: &str, columns: &[String]) -> Option<usize> {
        if self.rule.is_empty() {
            return None;
        }
        let file_ok = self.rule.file.as_ref().is_none_or(|p| glob(p, file));
        let columns_ok = self.rule.columns.iter().all(|c| !find_columns(c, columns).is_empty());
        (file_ok && columns_ok).then(|| self.rule.columns.len() + self.rule.file.is_some() as usize)
    }

    pub fn save(&self, path: &Path) -> io::Result<()> {
        let s = toml::to_string_pretty(self).map_err(io::Error::other)?;
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir)?;
        }
        // Write beside the target first, so a crash cannot leave half a file.
        let tmp = path.with_extension("toml.tmp");
        fs::write(&tmp, s)?;
        fs::rename(&tmp, path)
    }
}

pub fn dir() -> PathBuf {
    let env = |k: &str| std::env::var_os(k).filter(|v| !v.is_empty()).map(PathBuf::from);
    if let Some(d) = env("GRAPH_DRACULA_DIR") {
        return d;
    }
    let home = || env("HOME").unwrap_or_default();
    let base = if cfg!(target_os = "macos") {
        home().join("Library/Application Support")
    } else if cfg!(windows) {
        env("APPDATA").unwrap_or_default()
    } else {
        env("XDG_CONFIG_HOME").unwrap_or_else(|| home().join(".config"))
    };
    base.join("graph-dracula")
}

pub fn config_dir() -> PathBuf {
    dir().join("configs")
}

/// All readable configs for a file, and messages about unreadable ones.
pub fn available(file: Option<&Path>) -> (Vec<Config>, Vec<String>) {
    let mut paths: Vec<PathBuf> = fs::read_dir(config_dir())
        .into_iter()
        .flatten()
        .filter_map(|e| Some(e.ok()?.path()))
        .filter(|p| p.extension().is_some_and(|e| e == "toml"))
        .collect();
    paths.sort();
    let exists = |p: &PathBuf| if cfg!(target_arch = "wasm32") { read(p).is_ok() } else { p.is_file() };
    if let Some(local) = file.and_then(|p| p.parent()).map(|d| d.join(LOCAL_FILE)).filter(exists) {
        paths.insert(0, local);
    }
    let loaded: Vec<_> = paths.into_iter().map(|p| (Config::load_with_includes(&p, &mut Vec::new()), p)).collect();
    let included: Vec<String> =
        loaded.iter().filter_map(|(c, _)| c.as_ref().ok()).flat_map(|c| &c.included).cloned().collect();
    let is_included =
        |p: &Path| included.iter().any(|i| Path::new(i.trim_end_matches('?')).file_name() == p.file_name());
    let (mut configs, mut errors) = (Vec::new(), Vec::new());
    for (c, p) in loaded {
        match c.map(|c| c.checked(&p)) {
            Ok(Ok(c)) => configs.push(c),
            // A part of others needs not be complete by itself.
            Ok(Err(_)) if is_included(&p) => {}
            Ok(Err(e)) | Err(e) => errors.push(e),
        }
    }
    (configs, errors)
}

/// The most specific matching config; the first one wins ties.
pub fn choose(configs: &[Config], file: &str, columns: &[String]) -> Option<usize> {
    let scored = configs.iter().enumerate().filter_map(|(i, c)| Some((c.score(file, columns)?, i)));
    scored.rev().max_by_key(|(s, _)| *s).map(|(_, i)| i)
}

#[derive(Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub theme: crate::theme::Choice,
    /// Keep the y axes fitted to the visible x range.
    pub fit_y: bool,
    /// Show the list of events.
    pub events: bool,
    /// Width of the column with the names.
    pub names_width: Option<f32>,
    /// The names stand above the plots instead of in a column.
    pub names_folded: bool,
    /// The same on a narrow screen, where they do so from the start.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub names_folded_narrow: Option<bool>,
    /// If they are not in the column, they stand in the plots as a legend.
    pub names_inside: bool,
    /// Show the values next to the pointer.
    pub tooltip: bool,
    /// Width and height of the window when it was closed.
    pub window: Option<[f32; 2]>,
    pub recent: Vec<PathBuf>,
    /// Language of names in configs, such as `de`, instead of the one of the system.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub language: Option<String>,
    /// What was chosen last for the sources, by the name of their config.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub sources: BTreeMap<String, BTreeMap<String, String>>,
    /// The addresses of live streams that were opened last, one of each kind.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub streams: Vec<String>,
}

/// Where the names of the channels stand: in relation to the plots.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Place {
    Beside,
    Above,
    Inside,
}

impl Settings {
    pub fn load() -> Self {
        #[cfg(target_arch = "wasm32")]
        let src = crate::web::settings();
        #[cfg(not(target_arch = "wasm32"))]
        let src = fs::read_to_string(dir().join("settings.toml")).unwrap_or_default();
        toml::from_str(&src).unwrap_or_default()
    }

    pub fn save(&self) {
        let Ok(s) = toml::to_string(self) else { return };
        #[cfg(target_arch = "wasm32")]
        crate::web::save_settings(&s);
        #[cfg(not(target_arch = "wasm32"))]
        let _ = fs::create_dir_all(dir()).and_then(|()| fs::write(dir().join("settings.toml"), s));
    }

    pub fn remember_stream(&mut self, address: &str) {
        let kind = |a: &str| (a.split(':').next().map(str::to_owned), a.contains("://:"));
        self.streams.retain(|s| kind(s) != kind(address));
        self.streams.push(address.to_owned());
    }

    pub fn place(&self, narrow: bool) -> Place {
        match self.names_inside {
            _ if !self.folds_names(narrow) => Place::Beside,
            true => Place::Inside,
            false => Place::Above,
        }
    }

    pub fn place_names(&mut self, narrow: bool, place: Place) {
        if self.folds_names(narrow) != (place != Place::Beside) {
            self.toggle_names(narrow);
        }
        if place != Place::Beside {
            self.names_inside = place == Place::Inside;
        }
    }

    /// Whether the names stand above or in the plots.
    pub fn folds_names(&self, narrow: bool) -> bool {
        if narrow { self.names_folded_narrow.unwrap_or(true) } else { self.names_folded }
    }

    pub fn toggle_names(&mut self, narrow: bool) {
        if narrow {
            self.names_folded_narrow = Some(!self.folds_names(true));
        } else {
            self.names_folded ^= true;
        }
    }

    pub fn remember(&mut self, path: &Path) {
        // A page may not open a file again by itself.
        if cfg!(target_arch = "wasm32") {
            return;
        }
        self.recent.retain(|p| p != path);
        self.recent.insert(0, path.to_owned());
        self.recent.truncate(8);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_of_older_versions_load() {
        let s: Settings = toml::from_str("theme = \"mocha\"\nlayout = \"instrument\"").unwrap();
        assert!(s.theme == crate::theme::Choice::Mocha && !s.names_folded);
    }

    #[test]
    fn names_go_back_to_where_they_were() {
        let mut s = Settings::default();
        assert_eq!((s.place(false), s.place(true)), (Place::Beside, Place::Above));
        s.place_names(false, Place::Inside);
        assert_eq!(s.place(false), Place::Inside);
        s.toggle_names(false);
        assert_eq!(s.place(false), Place::Beside);
        s.toggle_names(false);
        assert_eq!(s.place(false), Place::Inside);
        s.place_names(false, Place::Above);
        s.place_names(false, Place::Beside);
        s.toggle_names(false);
        assert_eq!(s.place(false), Place::Above);
    }

    #[test]
    fn names_fold_on_narrow_screens_until_they_are_opened() {
        let mut s: Settings = toml::from_str("names_folded = false").unwrap();
        assert!(s.folds_names(true) && !s.folds_names(false));
        s.toggle_names(true);
        assert!(!s.folds_names(true) && !s.folds_names(false));
        let mut s: Settings = toml::from_str(&toml::to_string(&s).unwrap()).unwrap();
        s.toggle_names(false);
        assert!(!s.folds_names(true) && s.folds_names(false));
    }

    #[test]
    fn round_trip_and_choice() {
        let src = r#"
            name = "Battery"
            [match]
            columns = ["time", "cell_*"]
            [[plot]]
            height = 2.0
            left = { label = "V", min = 0.0 }
            [[channel]]
            column = ["u", "voltage"]
            color = "peach"
            [[channel]]
            formula = "u * i"
            name = "Power"
            axis = "right"
            [[channel]]
            column = "status"
            style = "bits"
            bits = { 0 = "ready", 3 = { en = "fault", de = "Fehler" }, 4 = { name = "valve", on = "heat", off = "cool" } }
            [[channel]]
            column = "err"
            name = { en = "Error", de = "Fehler" }
            lookup = "errors"
            [lookup.errors]
            0x10 = "Overheat"
            7 = { text = { en = "Low", de = "Niedrig" }, detail = "Charge the battery" }
        "#;
        let c = Config::parse(src).unwrap();
        assert_eq!(Config::parse(&toml::to_string_pretty(&c).unwrap()).unwrap(), c);
        let cols = |c: &[&str]| c.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let generic = Config { rule: Match { file: Some("*.csv".into()), columns: vec![] }, ..Default::default() };
        let all = [generic.clone(), c.clone()];
        assert_eq!(all[choose(&all, "x.csv", &cols(&["time", "cell_1"])).unwrap()].name, "Battery");
        assert_eq!(all[choose(&all, "x.csv", &cols(&["time"])).unwrap()], generic);
        assert!(choose(&all, "x.txt", &cols(&["time"])).is_none());
    }

    #[test]
    fn texts_follow_the_language() {
        let t: Text = Text::Each([("de", "Zuluft"), ("en", "Supply air")].map(|(k, v)| (k.into(), v.into())).into());
        let picked = ["de", "de-AT", "de_DE.UTF-8", "fr-FR", ""].map(|l| t.pick(l));
        assert_eq!(picked, ["Zuluft", "Zuluft", "Zuluft", "Supply air", "Supply air"]);
        assert_eq!(Text::One("x".into()).pick("de"), "x");
        let t = Text::Each([("nl".into(), "Lucht".into())].into());
        assert_eq!(t.pick("de"), "Lucht");
    }

    #[test]
    fn a_config_builds_upon_others() {
        let dir = std::env::temp_dir().join(format!("graph-dracula-include-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let write = |name: &str, src: &str| fs::write(dir.join(name), src).unwrap();
        write(
            "base.toml",
            r#"
            x = "TIME"
            match.columns = ["TIME"]
            csv = { delimiter = ";", scale = { "*_FP10" = 0.1 } }
            plot = [{ height = 2.0 }]
            [[channel]]
            column = ["a", "b"]
            name = { en = "Supply", de = "Zuluft" }
            unit = "°C"
            [[channel]]
            column = "status"
            bits = { 0 = "Pump" }
            name = "Status"
            [lookup.errors]
            1 = "One"
            2 = "Two"
            "#,
        );
        write(
            "own.toml",
            r#"
            include = ["base.toml", "private.toml?"]
            match.columns = ["TIME", "extra"]
            [[channel]]
            name = "Zuluft"
            plot = 2
            [[channel]]
            name = "Status"
            bits = { 1 = "Fan" }
            [[channel]]
            formula = "Supply * 2"
            name = "Double"
            [lookup.errors]
            2 = "Zwei"
            "#,
        );
        let c = Config::load(&dir.join("own.toml")).unwrap();
        assert_eq!((c.name.as_str(), c.x.as_deref(), c.plots.len()), ("own", Some("TIME"), 1));
        assert_eq!((c.rule.columns.len(), c.csv.delimiter, c.csv.scale.len()), (2, Some(';'), 1));
        assert_eq!(c.channels.len(), 3);
        let supply = &c.channels[0];
        assert_eq!((supply.plot, supply.unit.as_deref()), (Some(2), Some("°C")));
        assert!(matches!(&supply.column, Some(Names::Any(v)) if v.len() == 2));
        assert_eq!(supply.name.as_ref().unwrap().get(), "Supply");
        assert_eq!(c.channels[1].bits.len(), 2);
        assert_eq!(c.channels.iter().map(|c| c.inherited).collect::<Vec<_>>(), [true, true, false]);
        assert_eq!(c.lookups["errors"]["2"].text().get(), "Zwei");
        assert_eq!(c.lookups["errors"].len(), 2);

        write("private.toml", "include = [\"own.toml\"]");
        assert!(Config::load(&dir.join("own.toml")).unwrap_err().contains("includes itself"));
        write("lost.toml", "include = [\"nowhere.toml\"]");
        assert!(Config::load(&dir.join("lost.toml")).unwrap_err().contains("no nowhere.toml"));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn mistakes_are_reported() {
        for (src, want) in [
            ("[[channel]]\ncolumn = \"x\"\nname = 3", "one for each language"),
            ("[[channel]]\ncolumn = \"x\"\nbits = { 1 = { name = \"a\", an = \"b\", on = 3 } }", "a table with `name`"),
            ("[csv.scale]\nx = 0.0", "other than 0"),
            ("[[channel]]\nname = \"x\"", "either `column` or `formula`"),
            ("[[channel]]\ncolumn = \"x\"\nlookup = \"e\"", "[lookup.e]"),
            ("[[channel]]\ncolumn = \"x\"\nbits = { 64 = \"y\" }", "bit number"),
            ("[lookup.e]\nabc = \"y\"", "not an integer"),
            ("colour = 1", "colour"),
        ] {
            let e = Config::parse(src).unwrap_err();
            assert!(e.contains(want), "{e}");
        }
    }
}
