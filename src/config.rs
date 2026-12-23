//! Config files (TOML) that are matched against CSV files, and app settings.

use crate::csv::Overrides;
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs, io,
    path::{Path, PathBuf},
};

/// Name of a config that applies to the CSV files in its folder.
pub const LOCAL_FILE: &str = "graph-dracula.toml";

#[derive(Clone, Default, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub name: String,
    /// Column for the x axis; detected if absent.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub x: Option<String>,
    #[serde(rename = "match", skip_serializing_if = "Match::is_empty")]
    pub rule: Match,
    #[serde(skip_serializing_if = "Overrides::is_empty")]
    pub csv: Overrides,
    #[serde(rename = "plot", skip_serializing_if = "Vec::is_empty")]
    pub plots: Vec<PlotConfig>,
    #[serde(rename = "channel", skip_serializing_if = "Vec::is_empty")]
    pub channels: Vec<ChannelConfig>,
    /// Tables of integer code → text.
    #[serde(rename = "lookup", skip_serializing_if = "BTreeMap::is_empty")]
    pub lookups: BTreeMap<String, BTreeMap<String, String>>,
    #[serde(skip)]
    pub path: Option<PathBuf>,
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
    #[serde(skip_serializing_if = "Option::is_none")]
    pub left: Option<AxisConfig>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub right: Option<AxisConfig>,
}

#[derive(Clone, Default, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct AxisConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub min: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max: Option<f64>,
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
    #[serde(skip_serializing_if = "Option::is_none")]
    pub column: Option<Names>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub formula: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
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
    pub bits: BTreeMap<String, String>,
}

/// Case-insensitive match where `*` stands for any text and `?` for one character.
pub fn glob(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.to_lowercase().chars().collect();
    let t: Vec<char> = text.to_lowercase().chars().collect();
    let (mut i, mut j, mut star) = (0, 0, None);
    while j < t.len() {
        if i < p.len() && p[i] == '*' {
            star = Some((i, j));
            i += 1;
        } else if i < p.len() && (p[i] == '?' || p[i] == t[j]) {
            (i, j) = (i + 1, j + 1);
        } else if let Some((si, sj)) = star {
            star = Some((si, sj + 1));
            (i, j) = (si + 1, sj + 1);
        } else {
            return false;
        }
    }
    p[i..].iter().all(|c| *c == '*')
}

/// Columns that `pattern` refers to: an exact name wins over reading it as a pattern.
pub fn find_columns(pattern: &str, columns: &[String]) -> Vec<usize> {
    if let Some(i) = columns.iter().position(|c| c == pattern) {
        return vec![i];
    }
    (0..columns.len()).filter(|i| glob(pattern, &columns[*i])).collect()
}

/// The text of a config. In the browser, only the samples have one.
fn read(path: &Path) -> io::Result<String> {
    #[cfg(target_arch = "wasm32")]
    return crate::web::sample_config(path).ok_or(io::ErrorKind::NotFound.into());
    #[cfg(not(target_arch = "wasm32"))]
    fs::read_to_string(path)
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
    pub fn parse(src: &str) -> Result<Self, String> {
        let c: Self = toml::from_str(src).map_err(|e| e.to_string().trim_end().to_owned())?;
        for (i, ch) in c.channels.iter().enumerate() {
            let at = format!("channel {} ({})", i + 1, ch.name.as_deref().unwrap_or("unnamed"));
            if ch.column.is_some() == ch.formula.is_some() {
                return Err(format!("{at} needs either `column` or `formula`"));
            }
            if ch.plot == Some(0) {
                return Err(format!("{at}: plots are numbered from 1"));
            }
            if let Some(l) = &ch.lookup
                && !c.lookups.contains_key(l)
            {
                return Err(format!("{at} uses the missing table [lookup.{l}]"));
            }
            if let Some(k) = ch.bits.keys().find(|k| !matches!(code(k), Some(0..=63))) {
                return Err(format!("{at}: “{k}” is not a bit number from 0 to 63"));
            }
        }
        for (name, table) in &c.lookups {
            if let Some(k) = table.keys().find(|k| code(k).is_none()) {
                return Err(format!("[lookup.{name}]: “{k}” is not an integer"));
            }
        }
        Ok(c)
    }

    pub fn load(path: &Path) -> Result<Self, String> {
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        let src = read(path).map_err(|e| format!("{name}: {e}"))?;
        let mut c = Self::parse(&src).map_err(|e| format!("{name}: {e}"))?;
        if c.name.is_empty() {
            c.name = path.file_stem().unwrap_or_default().to_string_lossy().into_owned();
        }
        c.path = Some(path.to_owned());
        Ok(c)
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

/// All readable configs for a CSV file, and messages about unreadable ones.
pub fn available(csv: Option<&Path>) -> (Vec<Config>, Vec<String>) {
    let mut paths: Vec<PathBuf> = fs::read_dir(config_dir())
        .into_iter()
        .flatten()
        .filter_map(|e| Some(e.ok()?.path()))
        .filter(|p| p.extension().is_some_and(|e| e == "toml"))
        .collect();
    paths.sort();
    let exists = |p: &PathBuf| if cfg!(target_arch = "wasm32") { read(p).is_ok() } else { p.is_file() };
    if let Some(local) = csv.and_then(|p| p.parent()).map(|d| d.join(LOCAL_FILE)).filter(exists) {
        paths.insert(0, local);
    }
    let (mut configs, mut errors) = (Vec::new(), Vec::new());
    for p in paths {
        match Config::load(&p) {
            Ok(c) => configs.push(c),
            Err(e) => errors.push(e),
        }
    }
    (configs, errors)
}

/// The most specific matching config; the first one wins ties.
pub fn choose<'a>(configs: &'a [Config], file: &str, columns: &[String]) -> Option<&'a Config> {
    let scored = configs.iter().filter_map(|c| Some((c.score(file, columns)?, c)));
    scored.rev().max_by_key(|(s, _)| *s).map(|(_, c)| c)
}

#[derive(Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub theme: crate::theme::Choice,
    /// Keep the y axes fitted to the visible x range.
    pub fit_y: bool,
    pub layout: crate::layout::Layout,
    /// Width of the names in the layout with a column.
    pub names_width: Option<f32>,
    /// Width and height of the window when it was closed.
    pub window: Option<[f32; 2]>,
    pub recent: Vec<PathBuf>,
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
    fn globs() {
        assert!(glob("*.csv", "Log.CSV") && glob("a*b?d", "aXXbcd") && glob("*", ""));
        assert!(!glob("a*b", "abc") && !glob("", "x") && glob("temp*", "Temp °C"));
    }

    #[test]
    fn settings_of_older_versions_load() {
        let s: Settings = toml::from_str("theme = \"mocha\"\nlayout = \"paper\"").unwrap();
        assert!(s.theme == crate::theme::Choice::Mocha && s.layout == crate::layout::Layout::Tracks);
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
            bits = { 0 = "ready", 3 = "fault" }
            [[channel]]
            column = "err"
            lookup = "errors"
            [lookup.errors]
            0x10 = "Overheat"
            7 = "Low"
        "#;
        let c = Config::parse(src).unwrap();
        assert_eq!(Config::parse(&toml::to_string_pretty(&c).unwrap()).unwrap(), c);
        let cols = |c: &[&str]| c.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let generic = Config { rule: Match { file: Some("*.csv".into()), columns: vec![] }, ..Default::default() };
        let all = [generic.clone(), c.clone()];
        assert_eq!(choose(&all, "x.csv", &cols(&["time", "cell_1"])).unwrap().name, "Battery");
        assert_eq!(choose(&all, "x.csv", &cols(&["time"])).unwrap(), &generic);
        assert!(choose(&all, "x.txt", &cols(&["time"])).is_none());
    }

    #[test]
    fn mistakes_are_reported() {
        for (src, want) in [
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
