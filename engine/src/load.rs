//! Reads files up to the point where they become documents. In the web version this happens in a worker.

use crate::{
    csv::{Overrides, Table, find_columns, glob},
    cut::Cut,
    formats,
    join::{self, Share},
    pack, par,
    parcel::Pack,
    source::Source,
    time::Backwards,
    timeline::{Stats, statistics},
};
use std::{
    borrow::Cow,
    fs::File as Disk,
    io::{self, Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering::Relaxed},
};

/// Tells apart the programs of the page and of its workers, which it fetches later. CI sets this to the commit.
pub const VERSION: &str = match option_env!("GITHUB_SHA") {
    Some(commit) => commit,
    None => "",
};

/// A file or folder to open.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub struct Input {
    pub path: PathBuf,
    /// The names of the sheets, or of the files in an archive, that are wanted; none for all.
    pub parts: Vec<String>,
}

impl From<PathBuf> for Input {
    fn from(path: PathBuf) -> Self {
        Self { path, parts: Vec::new() }
    }
}

/// The bytes at the start and the end of a file that are compared.
const COMPARED: usize = 4096;
/// Reading more than this at once is faster as a whole, which uses all cores.
const MOST: u64 = 8 << 20;

/// Where a text file ended when it was read, to tell whether it only got longer.
#[derive(Clone)]
pub struct End {
    size: u64,
    head: Vec<u8>,
    tail: Vec<u8>,
}

pack!(End { size, head, tail });

impl End {
    /// None if the last line may still be incomplete.
    pub fn of(content: &dyn Source) -> Option<Self> {
        let size = content.size();
        let read = |at| content.read(at, COMPARED).ok().map(Cow::into_owned);
        let (head, tail) = (read(0)?, read(size.saturating_sub(COMPARED as u64))?);
        // With two bytes for each character, a line break has a zero.
        (tail.last() == Some(&b'\n') && !head.contains(&0)).then_some(Self { size, head, tail })
    }

    /// The whole lines that were added since, and the new end. None if something else has changed.
    pub fn more(&self, path: &Path) -> Option<(Vec<u8>, Self)> {
        let mut file = Disk::open(path).ok()?;
        let size = file.metadata().ok()?.len();
        if size <= self.size || size - self.size > MOST {
            return None;
        }
        let mut read = |at: u64, size: usize| {
            let mut part = vec![0; size];
            file.seek(SeekFrom::Start(at)).and_then(|_| file.read_exact(&mut part)).ok().map(|()| part)
        };
        if read(0, self.head.len())? != self.head {
            return None;
        }
        let mut new = read(self.size - self.tail.len() as u64, self.tail.len() + (size - self.size) as usize)?;
        if !new.starts_with(&self.tail) {
            return None;
        }
        new.truncate(new.iter().rposition(|b| *b == b'\n')? + 1);
        let tail = new[new.len().saturating_sub(COMPARED)..].to_vec();
        let lines = new.split_off(self.tail.len());
        Some((lines.clone(), Self { size: self.size + lines.len() as u64, head: self.head.clone(), tail }))
    }
}

/// Why a file did not open.
#[derive(Debug)]
pub struct Failure {
    pub text: String,
    /// It could not be read, which may be different in a moment.
    pub unreadable: bool,
}

impl From<String> for Failure {
    fn from(text: String) -> Self {
        Self { text, unreadable: false }
    }
}

/// A file with its content, or why there is none.
pub type File = (Input, Result<Box<dyn Source + Send>, String>);

/// What matters of a config for loading.
#[derive(Clone, Default, Debug, PartialEq)]
pub struct Rule {
    /// Pattern for the names of the files that it is for.
    pub file: Option<String>,
    /// Column names (or patterns) that must exist.
    pub columns: Vec<String>,
    pub csv: Overrides,
    /// Column for the x axis; detected if absent.
    pub x: Option<String>,
    pub backwards: Option<Backwards>,
}

impl Rule {
    /// How specifically this matches; `None` if it does not.
    pub fn score(&self, file: &str, columns: &[String]) -> Option<usize> {
        if self.file.is_none() && self.columns.is_empty() {
            return None;
        }
        let file_ok = self.file.as_ref().is_none_or(|p| glob(p, file));
        let columns_ok = self.columns.iter().all(|c| !find_columns(c, columns).is_empty());
        (file_ok && columns_ok).then(|| self.columns.len() + self.file.is_some() as usize)
    }
}

/// The configs that a file may get: the one that matches best, or the first one in any case.
#[derive(Default)]
pub struct Choice {
    pub rules: Vec<Rule>,
    pub always: bool,
}

impl Choice {
    /// The number of the config for a file.
    pub fn pick(&self, file: &str, columns: &[String]) -> Option<usize> {
        if self.always {
            return Some(0);
        }
        let scored = self.rules.iter().enumerate().filter_map(|(i, r)| Some((r.score(file, columns)?, i)));
        scored.rev().max_by_key(|(s, _)| *s).map(|(_, i)| i)
    }
}

/// What a document is made of.
pub struct Loaded {
    /// The name of the file, and the one of the sheet or the file in an archive.
    pub file: String,
    pub part: Option<String>,
    /// The file has other tables than this one.
    pub several: bool,
    /// Where the file ended, if rows that are added to it can be read on their own.
    pub end: Option<End>,
    pub table: Table,
    pub stats: Vec<Stats>,
    /// Which one of the configs it has got.
    pub config: Option<usize>,
    /// How many files the rows are from, and what each column has of them.
    pub joined: usize,
    pub shares: Vec<Share>,
}

pack!(Failure { text, unreadable });
pack!(Rule { file, columns, csv, x, backwards });
pack!(Choice { rules, always });
pack!(Loaded { file, part, several, end, table, stats, config, joined, shares });

impl Pack for Input {
    fn put(&self, out: &mut Vec<u8>) {
        self.path.to_string_lossy().into_owned().put(out);
        self.parts.put(out);
    }

    fn get(from: &mut Cut) -> Option<Self> {
        Some(Self { path: String::get(from)?.into(), parts: Pack::get(from)? })
    }
}

pub fn name_of(path: &Path) -> String {
    path.file_name().unwrap_or_default().to_string_lossy().into_owned()
}

/// Loads the tables of a file, or joins those of all files into one.
pub fn load(files: Vec<File>, join: bool, choice: &Choice) -> Result<Vec<Loaded>, Failure> {
    match files.as_slice() {
        [(input, content)] if !join => {
            let content = content.as_ref().map_err(|e| Failure { text: e.clone(), unreadable: true })?;
            single(input, &**content, choice)
        }
        _ => Ok(vec![joined(files, choice)?]),
    }
}

/// Remembers whether a file could not be read, unlike one that has something wrong in it.
struct Watched<'a> {
    content: &'a dyn Source,
    failed: AtomicBool,
}

impl Source for Watched<'_> {
    fn size(&self) -> u64 {
        self.content.size()
    }

    fn read(&self, at: u64, n: usize) -> io::Result<Cow<'_, [u8]>> {
        self.content.read(at, n).inspect_err(|_| self.failed.store(true, Relaxed))
    }
}

fn single(input: &Input, content: &dyn Source, choice: &Choice) -> Result<Vec<Loaded>, Failure> {
    let content = Watched { content, failed: AtomicBool::new(false) };
    tables(input, &content, choice).map_err(|text| Failure { text, unreadable: content.failed.load(Relaxed) })
}

fn tables(input: &Input, content: &dyn Source, choice: &Choice) -> Result<Vec<Loaded>, String> {
    // From before reading: if the file gets longer meanwhile, that is still to come.
    let whole = End::of(content);
    let formats::Tables { list, several } =
        formats::tables(&name_of(&input.path), content, &input.parts, formats::MOST)?;
    let mut all = Vec::new();
    for (part, mut table) in list {
        let names: Vec<_> = table.columns.iter().map(|c| c.name.clone()).collect();
        let config = choice.pick(&part.file, &names);
        if let Some(c) = config.map(|i| &choice.rules[i]).filter(|c| !c.csv.is_empty()) {
            // Not both at once in the memory.
            table.columns.clear();
            table = part.load(&c.csv)?;
        }
        if table.rows == 0 {
            return Err("The file has a header, but no rows.".into());
        }
        let end = whole.clone().filter(|_| part.is_plain() && table.format.is_some());
        let (stats, joined, shares) = (statistics(&table), 1, Vec::new());
        all.push(Loaded { file: part.file, part: part.name, several, end, table, stats, config, joined, shares });
    }
    Ok(all)
}

/// The tables of one of several files, by the names that they go by among these.
pub struct Named {
    pub tables: Vec<(String, Table)>,
    /// What the user should know about them.
    pub notes: Vec<String>,
}

pub fn named(input: &Input, content: &dyn Source, csv: &Overrides) -> Result<Named, Failure> {
    let content = Watched { content, failed: AtomicBool::new(false) };
    let read = || {
        let file = name_of(&input.path);
        let formats::Tables { list, several } = formats::tables(&file, &content, &input.parts, usize::MAX)?;
        let mut out = Named { tables: Vec::new(), notes: Vec::new() };
        for (part, mut table) in list {
            if !csv.is_empty() {
                table.columns.clear();
                table = part.load(csv)?;
            }
            let sheet = part.name.as_ref().filter(|_| several).map(|p| format!("{file} · {p}"));
            let name = sheet.unwrap_or_else(|| file.clone());
            out.notes.extend(table.notes.drain(..).map(|n| format!("{name}: {n}")));
            if table.rows > 0 {
                out.tables.push((name, table));
            }
        }
        if out.tables.is_empty() { Err("it has no rows".to_owned()) } else { Ok(out) }
    };
    read().map_err(|text| Failure { text, unreadable: content.failed.load(Relaxed) })
}

fn joined(files: Vec<File>, choice: &Choice) -> Result<Loaded, Failure> {
    let Some(path) = files.first().map(|f| f.0.path.clone()) else {
        return Err("There is nothing to join.".to_owned().into());
    };
    let found = par::map(files.len(), |i| {
        let (input, content) = &files[i];
        let content = content.as_ref().map_err(String::clone)?;
        let found = formats::tables(&name_of(&input.path), &**content, &input.parts, usize::MAX);
        content.rest();
        found
    });
    let (mut tables, mut notes, mut reason) = (Vec::new(), Vec::new(), None);
    for ((input, content), found) in files.iter().zip(found) {
        let file = name_of(&input.path);
        match found {
            Ok(formats::Tables { list, several }) => tables.extend(list.into_iter().map(|(part, table)| {
                let name = part.name.as_ref().filter(|_| several).map(|p| format!("{file} · {p}"));
                (name.unwrap_or_else(|| file.clone()), (part, content), table)
            })),
            Err(e) => {
                notes.push(format!("{file} is left out: {e}"));
                reason.get_or_insert(e);
            }
        }
    }
    let mut names: Vec<String> = Vec::new();
    for c in tables.iter().flat_map(|(_, _, t)| &t.columns) {
        if !names.contains(&c.name) {
            names.push(c.name.clone());
        }
    }
    let file = tables.first().map_or_else(|| name_of(&path), |(_, (part, _), _)| part.file.clone());
    let picked = choice.pick(&file, &names);
    let config = picked.map(|i| &choice.rules[i]);
    let mut again = Vec::new();
    if let Some(c) = config.filter(|c| !c.csv.is_empty()) {
        tables.iter_mut().for_each(|t| t.2.columns.clear());
        again = par::map(tables.len(), |i| {
            let (part, content) = &tables[i].1;
            let table = part.load(&c.csv);
            content.iter().for_each(|c| c.rest());
            table
        });
    }
    let mut again = again.into_iter();
    let mut good = Vec::new();
    for (name, _, table) in tables {
        let table = again.next().unwrap_or(Ok(table));
        match table.and_then(|t| if t.rows > 0 { Ok(t) } else { Err("it has no rows".into()) }) {
            Ok(mut t) => {
                notes.extend(t.notes.drain(..).map(|n| format!("{name}: {n}")));
                good.push((name, t));
            }
            Err(e) => {
                notes.push(format!("{name} is left out: {e}"));
                reason.get_or_insert(e);
            }
        }
    }
    if let (true, Some(e)) = (good.is_empty(), reason) {
        return Err(Failure { text: e, unreadable: true });
    }
    let (all, several) = (good.len(), good.len() > files.len());
    drop(files);
    let mut j = join::join(good, config.and_then(|c| c.x.as_deref()), config.and_then(|c| c.backwards));
    notes.append(&mut j.notes);
    j.table.notes = notes;
    Ok(Loaded {
        file,
        part: None,
        several,
        end: None,
        stats: statistics(&j.table),
        table: j.table,
        config: picked,
        joined: all - j.without,
        shares: j.shares,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_worker_gets_the_same_choice() {
        let rule = Rule {
            file: Some("*.csv".into()),
            columns: vec!["a [V]".into(), "b".into()],
            csv: Overrides {
                decimal: Some(','),
                header: Some(false),
                scale: [("v*".into(), 0.1)].into(),
                lines: true,
                ..Default::default()
            },
            x: Some("t".into()),
            backwards: Some(Backwards::Sort),
        };
        let (mut out, sent) = (Vec::new(), Choice { rules: vec![Rule::default(), rule.clone()], always: false });
        let input = Input { path: "ä b.zip".into(), parts: vec!["1".into()] };
        (vec![input.clone()], (true, sent)).put(&mut out);
        let (inputs, (join, got)) = <(Vec<Input>, (bool, Choice))>::get(&mut Cut(&out)).unwrap();
        assert_eq!((inputs, join, got.always, got.rules), (vec![input], true, false, vec![Rule::default(), rule]));
    }

    #[test]
    fn a_failing_drive_is_no_damaged_file() {
        struct Failing(Vec<u8>);
        impl Source for Failing {
            fn size(&self) -> u64 {
                self.0.len() as u64
            }

            fn read(&self, at: u64, n: usize) -> io::Result<Cow<'_, [u8]>> {
                if at > 1 << 20 { Err(io::Error::other("The drive is gone.")) } else { self.0.read(at, n) }
            }
        }
        let load = |content: Box<dyn Source + Send>| {
            let failure =
                load(vec![(Input::from(PathBuf::from("a.csv")), Ok(content))], false, &Choice::default()).err();
            failure.map(|f| (f.text, f.unreadable))
        };
        let rows: String = "t,v\n".to_owned() + &(0..400_000).map(|i| format!("{i},1\n")).collect::<String>();
        assert_eq!(
            load(Box::new(Failing(rows.into_bytes()))),
            Some(("The file could not be read: The drive is gone.".into(), true))
        );
        assert_eq!(load(Box::new(b"PAR1".to_vec())).map(|f| f.1), Some(false));
    }
}
