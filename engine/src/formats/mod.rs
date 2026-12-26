//! Finds out what a file is by its content, whatever its name says, and gets the tables out of it.

mod arrow;
mod excel;
mod grid;
pub(crate) mod inflate;
mod json;
mod ods;
mod parquet;
mod typed;
pub(crate) mod unpack;
mod xls;
mod xml;
pub(crate) mod zstd;

use crate::{
    csv::{self, Overrides, Table},
    source::{Bytes, Packing, Source},
};
use grid::Sheet;
use std::sync::{Arc, Mutex};
use unpack::Zip;

pub(crate) use {json::fields, typed::decimals};

/// The endings that are offered when choosing files. Those that more likely are tables come first.
pub const ENDINGS: [&str; 20] = [
    "csv", "tsv", "parquet", "pq", "arrow", "feather", "ipc", "xlsx", "xlsm", "xls", "ods", "jsonl", "ndjson", "dat",
    "log", "json", "txt", "zip", "gz", "zst",
];

/// More tables than this do not open at once.
pub const MOST: usize = 30;

enum Content<'a> {
    Text(Bytes<'a>),
    Json(Bytes<'a>, json::Shape),
    /// The cells of a sheet, and what it shares with others.
    Excel(Arc<excel::Book>, Bytes<'a>),
    /// The same with the place where it starts.
    OldExcel(Arc<xls::Book<'a>>, u64),
    /// All sheets, and the number of the one.
    OpenDocument(Bytes<'a>, usize),
    Parquet(Bytes<'a>),
    Arrow(Bytes<'a>),
}

/// One of the tables in a file.
pub struct Part<'a> {
    /// The name of a sheet, or of a file in an archive. Most files have only one table without a name.
    pub name: Option<String>,
    /// The name of the file it was in before it was packed.
    pub file: String,
    content: Content<'a>,
    /// The table with the default settings, if it was loaded on the way.
    ready: Mutex<Option<Result<Table, String>>>,
    notes: Vec<String>,
}

impl<'a> Part<'a> {
    fn new(name: Option<String>, file: &str, content: Content<'a>) -> Self {
        Self { name, file: file.to_owned(), content, ready: Mutex::default(), notes: Vec::new() }
    }

    /// Whether the file itself is the text of the table.
    pub fn is_plain(&self) -> bool {
        matches!(&self.content, Content::Text(b) if b.is_file())
    }

    pub fn load(&self, overrides: &Overrides) -> Result<Table, String> {
        const EXCEL: &str = "Excel workbook";
        let ready = self.ready.lock().unwrap().take().filter(|_| overrides.is_empty());
        let mut table = match &self.content {
            _ if ready.is_some() => ready.unwrap_or(Err(String::new())),
            Content::Text(b) => csv::load_file(b, overrides),
            Content::Json(b, shape) => json::table(b, shape, overrides),
            Content::Excel(book, xml) => {
                let open = || Ok(Box::new(excel::Cells::new(xml, book)?) as Box<dyn Sheet>);
                grid::table(&open, false, EXCEL, overrides)
            }
            Content::OldExcel(book, at) => {
                let open = || Ok(Box::new(xls::Cells::new(book, *at)?) as Box<dyn Sheet>);
                grid::table(&open, false, EXCEL, overrides)
            }
            Content::OpenDocument(b, number) => ods::table(b, *number, overrides),
            Content::Parquet(b) => parquet::load(b).map(|t| scaled(t, overrides)),
            Content::Arrow(b) => arrow::load(b).map(|t| scaled(t, overrides)),
        }?;
        table.notes.extend(self.notes.iter().cloned());
        Ok(table)
    }
}

fn scaled(mut table: Table, overrides: &Overrides) -> Table {
    overrides.scale(&mut table.columns);
    table
}

/// Whether a table is among those to read; without names, all are.
fn is_wanted(wanted: &[String], name: &str) -> bool {
    wanted.is_empty() || wanted.iter().any(|w| w == name)
}

/// Finds the tables in a file, or only the `wanted` ones. An archive is read until there are more than `most`.
fn open<'a>(
    file: &str,
    bytes: Bytes<'a>,
    wanted: &[String],
    most: usize,
    depth: usize,
) -> Result<Vec<Part<'a>>, String> {
    let one = |content| Ok(vec![Part::new(None, file, content)]);
    // Some kinds can only be read if every part of them is within reach.
    let anywhere = |bytes: Bytes<'a>, content: &dyn Fn(Bytes<'a>) -> Result<Vec<Part<'a>>, String>| {
        let mut notes = Vec::new();
        let mut parts = content(bytes.anywhere(&mut notes)?)?;
        parts.iter_mut().for_each(|p| p.notes.extend(notes.iter().cloned()));
        Ok(parts)
    };
    let head = bytes.head(4096)?;
    let packing = match head[..] {
        [0x1f, 0x8b, ..] => Some(Packing::Gzip),
        [0x28, 0xb5, 0x2f, 0xfd, ..] | [0x50..=0x5f, 0x2a, 0x4d, 0x18, ..] => Some(Packing::Zstd),
        _ => None,
    };
    if let Some(packing) = packing.filter(|_| depth < 4) {
        let inner = [".gz", ".gzip", ".zst", ".zstd"].iter().find_map(|e| {
            let start = file.len().checked_sub(e.len())?;
            file.get(start..)?.eq_ignore_ascii_case(e).then(|| &file[..start])
        });
        return open(inner.unwrap_or(file), bytes.unpacked(packing), wanted, most, depth + 1);
    }
    if head.starts_with(b"PK\x03\x04") || head.starts_with(b"PK\x05\x06") {
        return anywhere(bytes, &|bytes| zipped(file, &Zip::open(bytes)?, wanted, most, depth));
    }
    if head.starts_with(b"\xd0\xcf\x11\xe0\xa1\xb1\x1a\xe1") {
        return anywhere(bytes, &|bytes| {
            let (book, sheets) = xls::sheets(&bytes, wanted)?;
            let book = Arc::new(book);
            let part = |(name, at)| Part::new(Some(name), file, Content::OldExcel(book.clone(), at));
            Ok(sheets.into_iter().map(part).collect())
        });
    }
    if head.starts_with(b"PAR1") || head.starts_with(b"PARE") {
        return anywhere(bytes, &|bytes| one(Content::Parquet(bytes)));
    }
    if head.starts_with(b"ARROW1") || is_stream(&head) {
        return anywhere(bytes, &|bytes| one(Content::Arrow(bytes)));
    }
    if let Some(what) = foreign(&head) {
        return Err(format!("This is {what}, which Graph Dracula cannot read."));
    }
    let start = &head[..head.len().min(1000)];
    let first = csv::decode(start).0.iter().copied().find(|c| !c.is_ascii_whitespace() && *c != 0x1e);
    if matches!(first, Some(b'{' | b'[')) {
        match json::open(&bytes)? {
            Some(shape) => return one(Content::Json(bytes, shape)),
            None if file.to_lowercase().contains("json") => return Err("The JSON in this file is damaged.".into()),
            None => {}
        }
    }
    one(Content::Text(bytes))
}

/// The tables in an office file or an archive.
fn zipped<'a>(
    file: &str,
    zip: &Zip<'a>,
    wanted: &[String],
    most: usize,
    depth: usize,
) -> Result<Vec<Part<'a>>, String> {
    if let Some(main) = excel::main_part(zip) {
        if main.ends_with(".bin") {
            return Err("This is a binary Excel workbook. Save it as .xlsx to open it here.".into());
        } else if main.starts_with("word/") || main.starts_with("ppt/") {
            return Err("This is an office document without tables of data.".into());
        }
        let (book, sheets) = excel::sheets(zip, &main, wanted)?;
        let book = Arc::new(book);
        let part = |(name, xml)| Part::new(Some(name), file, Content::Excel(book.clone(), xml));
        return Ok(sheets.into_iter().map(part).collect());
    }
    if zip.has("content.xml") && zip.has("mimetype") {
        let (content, sheets) = ods::sheets(zip, wanted, most)?;
        let part = |s: ods::Found| Part {
            ready: Mutex::new(s.table),
            ..Part::new(Some(s.name), file, Content::OpenDocument(content.clone(), s.number))
        };
        return Ok(sheets.into_iter().map(part).collect());
    }
    if zip.has("Index/Document.iwa") || zip.has("Index.zip") {
        return Err("This is an Apple Numbers document. Export it as Excel or CSV to open it here.".into());
    }
    archive(zip, wanted, most, depth)
}

/// The files in an archive that have a table.
fn archive<'a>(zip: &Zip<'a>, wanted: &[String], most: usize, depth: usize) -> Result<Vec<Part<'a>>, String> {
    if depth >= 4 {
        return Err("There are too many archives in each other.".into());
    }
    let hidden = |n: &str| n.ends_with('/') || n.split('/').any(|p| p.starts_with('.') || p == "__MACOSX");
    let within =
        |n: &str| wanted.iter().filter_map(|w| Some(w.strip_prefix(n)?.strip_prefix('/')?.to_owned())).collect();
    let inside = |n: &str| is_wanted(wanted, n) || !Vec::is_empty(&within(n));
    let names: Vec<&str> = zip.names().filter(|n| !hidden(n) && inside(n)).collect();
    let (mut out, mut error) = (Vec::new(), None);
    for name in names {
        let file = name.rsplit('/').next().unwrap_or(name);
        match zip.bytes(name).and_then(|b| open(file, b, &within(name), most, depth + 1)) {
            Ok(parts) => out.extend(parts.into_iter().map(|p| {
                let name = p.name.as_ref().map_or(name.to_owned(), |sheet| format!("{name}/{sheet}"));
                Part { name: Some(name), ..p }
            })),
            Err(e) => error = error.or(Some(e)),
        }
        if out.len() > most {
            break;
        }
    }
    match error {
        Some(e) if out.is_empty() => Err(e),
        _ if out.is_empty() && wanted.is_empty() => Err("The archive is empty.".into()),
        _ => Ok(out),
    }
}

/// The tables of a file that are worth a look, loaded with the default settings. All of them have different names.
pub struct Tables<'a> {
    pub list: Vec<(Part<'a>, Table)>,
    /// The file has more than one.
    pub several: bool,
}

/// Loads all tables of a file up to `most`, or only the `wanted` ones.
pub fn tables<'a>(file: &str, source: &'a dyn Source, wanted: &[String], most: usize) -> Result<Tables<'a>, String> {
    let bytes = Bytes::new(source);
    let (mut list, mut poor, mut error) = (Vec::new(), Vec::new(), None);
    let mut found = open(file, bytes.clone(), wanted, most, 0)?;
    let mut notes = Vec::new();
    if found.is_empty() && !wanted.is_empty() {
        // A single sheet may have another name now.
        found = open(file, bytes, &[], most, 0)?;
        if found.len() != 1 {
            return Err(format!("The file no longer has “{}”.", wanted.join("”, “")));
        }
    } else {
        let gone = wanted.iter().filter(|w| !found.iter().any(|p| p.name.as_ref() == Some(w)));
        notes.extend(gone.map(|w| format!("The file no longer has “{w}”")));
    }
    let chosen = found.len() == 1 || !wanted.is_empty();
    let mut left = 0;
    for part in found {
        if list.len() >= most {
            left += 1;
            continue;
        }
        match part.load(&Overrides::default()) {
            Ok(t) if chosen || t.is_useful() => list.push((part, t)),
            Ok(t) => poor.push((part, t)),
            Err(e) => error = error.or(Some(e)),
        }
    }
    if list.is_empty() {
        poor.sort_by_key(|(_, t)| std::cmp::Reverse(t.rows));
        list.extend(poor.into_iter().next());
    }
    if left > 0 {
        notes.push(format!("The file has more tables than the first {most}, which are open"));
    }
    if let Some((part, t)) = list.first_mut() {
        t.notes.extend(notes.iter().cloned());
        part.notes.extend(notes);
    }
    let several = list.len() > 1;
    if list.is_empty() { Err(error.unwrap_or("The file has no table.".into())) } else { Ok(Tables { list, several }) }
}

/// The first lines of a text, and the last ones unless it is packed.
pub struct Sample {
    /// The name of the file before it was packed.
    pub file: String,
    pub text: Vec<u8>,
    pub is_packed: bool,
}

/// Reads about `n` bytes from the start and the end of a file, or more if its lines are long. None if its rows are not
/// lines of text.
pub fn sample(file: &str, source: &dyn Source, n: usize) -> Option<Sample> {
    if file.to_lowercase().contains(".json") && !file.to_lowercase().contains(".jsonl") {
        // It mostly is one large value, which would have to be read as a whole.
        return None;
    }
    let mut parts = open(file, Bytes::new(source).in_steps(n), &[], 1, 0).ok()?;
    let (1, Some(Part { name: None, file, content, .. })) = (parts.len(), parts.pop()) else { return None };
    let (Content::Text(bytes) | Content::Json(bytes, json::Shape::Lines(_))) = content else { return None };
    let (size, is_packed) = (bytes.size(), bytes.is_packed());
    for n in [n, n << 4, n << 8] {
        let is_all = !is_packed && size <= 2 * n as u64;
        let mut text = bytes.head(if is_all { 2 * n } else { n }).ok()?;
        // With two bytes for each character, a line cannot be cut like that.
        if text.contains(&0) {
            return None;
        }
        if is_all {
            return Some(Sample { file, text, is_packed });
        }
        let breaks = |text: &[u8]| text.iter().filter(|b| **b == b'\n').count();
        let is_short = is_packed && text.len() < n;
        let end = if is_packed { Vec::new() } else { bytes.read(size - n as u64, n).ok()?.to_vec() };
        if !is_short && breaks(&text) < 3 || !is_packed && breaks(&end) < 2 {
            continue;
        }
        let is_break = |b: &u8| *b == b'\n';
        if !is_short {
            text.truncate(text.iter().rposition(is_break)? + 1);
        }
        text.extend(end.iter().position(is_break).map_or(&[][..], |i| &end[i + 1..]));
        return Some(Sample { file, text, is_packed });
    }
    None
}

fn is_stream(bytes: &[u8]) -> bool {
    // The first message describes the columns, so it is not long.
    matches!(bytes, [0xff, 0xff, 0xff, 0xff, a, b, c, 0, ..] if u32::from_le_bytes([*a, *b, *c, 0]) > 0)
}

/// What a file is that has something else than a table, or one in an unknown format.
fn foreign(bytes: &[u8]) -> Option<&'static str> {
    const KNOWN: [(&[u8], &str); 24] = [
        (b"\x89HDF\r\n", "an HDF5 file"),
        (b"MATLAB 5.0", "a MATLAB file"),
        (b"MDF     ", "an MDF measurement file"),
        (b"TDSm", "a TDMS file from LabVIEW"),
        (b"SQLite format 3", "an SQLite database"),
        (b"FEA1", "a Feather file of the old version 1"),
        (b"ORC", "an ORC file"),
        (b"Obj\x01", "an Avro file"),
        (b"\x93NUMPY", "a NumPy file"),
        (b"RDX", "an R file"),
        (b"\xfd7zXZ\0", "a file packed with xz"),
        (b"BZh", "a file packed with bzip2"),
        (b"7z\xbc\xaf\x27\x1c", "a 7-Zip archive"),
        (b"Rar!", "a RAR archive"),
        (b"%PDF", "a PDF document"),
        (b"{\\rtf", "an RTF document"),
        (b"\x89PNG", "an image"),
        (b"\xff\xd8\xff", "an image"),
        (b"GIF8", "an image"),
        (b"<!DOCTYPE", "a web page"),
        (b"<!doctype", "a web page"),
        (b"<html", "a web page"),
        (b"<HTML", "a web page"),
        (b"<?xml", "an XML document"),
    ];
    let known = KNOWN.iter().find(|(start, _)| bytes.starts_with(start)).map(|k| k.1);
    known.or((bytes.get(257..262) == Some(b"ustar")).then_some("a tar archive"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::source::tests::with_blocks;
    use crate::{
        csv::{Column, Data},
        time::{SEC, days_from_civil},
    };

    fn read(file: &str) -> Vec<u8> {
        std::fs::read(format!("{}/../tests/files/{file}", env!("CARGO_MANIFEST_DIR"))).unwrap()
    }

    fn open(file: &str, bytes: &[u8]) -> Vec<(Option<String>, Table)> {
        let found = tables(file, &bytes, &[], MOST).unwrap_or_else(|e| panic!("{file}: {e}"));
        found.list.into_iter().map(|(p, t)| (p.name, t)).collect()
    }

    /// The table that tests/files/generate.py writes in every format.
    fn check(what: &str, t: &Table) {
        const ROWS: usize = 120;
        assert_eq!((t.rows, t.notes.as_slice()), (ROWS, &[][..]), "{what}");
        let column = |name: &str| -> &Column {
            t.columns.iter().find(|c| c.name == name).unwrap_or_else(|| panic!("{what} has no {name}"))
        };
        let start = (days_from_civil(2025, 6, 14) * 86_400 + 86_370) * SEC;
        let time: Vec<i64> = match &column("time").data {
            Data::Time { ns, .. } => ns.to_vec(),
            Data::Number(ms) => ms.iter().map(|v| v as i64 * 1_000_000).collect(),
            _ => panic!("{what} has no times"),
        };
        assert!(time.iter().enumerate().all(|(i, t)| *t == start + i as i64 * SEC / 2), "{what}: {:?}", &time[..5]);
        let Data::Number(speed) = &column("speed").data else { panic!("{what}") };
        for (i, v) in speed.iter().enumerate() {
            let want = 20.0 + (i * 37 % 100) as f64 / 8.0;
            assert!(if i % 10 == 3 { v.is_nan() } else { v == want }, "{what}: speed {i} is {v}");
        }
        assert_eq!((column("speed").unit.as_deref(), column("speed").decimals), (Some("km/h"), 3), "{what}");
        let Data::Number(gear) = &column("gear").data else { panic!("{what}") };
        assert!(gear.iter().enumerate().all(|(i, v)| v == (1 + i / 30) as f64), "{what}");
        let Data::Text { codes, labels } = &column("light").data else { panic!("{what}") };
        assert!(labels.iter().map(|l| l.to_lowercase()).eq(["false", "true"]), "{what}: {labels:?}");
        assert!(codes.iter().enumerate().all(|(i, v)| v == (i % 40 < 20) as i32 as f64), "{what}");
        let Data::Text { codes, labels } = &column("note").data else { panic!("{what}") };
        assert_eq!(**labels, ["start", "brücke, \"old\"", "end"], "{what}");
        assert!([(0, 0.0), (50, 1.0), (119, 2.0)].iter().all(|(i, v)| codes.at(*i) == *v), "{what}");
        assert_eq!(codes.iter().filter(|v| !v.is_nan()).count(), 3, "{what}");
    }

    #[test]
    fn all_programs_write_the_same() {
        let files = [
            "snappy.parquet",
            "zstd-v2.parquet",
            "gzip-plain.parquet",
            "lz4-int96.parquet",
            "delta.parquet",
            "lengths.parquet",
            "polars.parquet",
            "duckdb.parquet",
            "fastparquet.parquet",
            "pandas-index.parquet",
            "lz4.feather",
            "zstd.feather",
            "stream.arrow",
            "polars.arrow",
            "openpyxl.xlsx",
            "calc.ods",
            "old.xls",
            "records.json",
            "lines.jsonl",
            "split.json",
            "columns.json",
            "ride.csv.gz",
            "ride.csv.zst",
        ];
        for file in files {
            let found = open(file, &read(file));
            assert_eq!(found.len(), 1, "{file}");
            check(file, &found[0].1);
            // The name does not matter.
            check(file, &open("unknown", &read(file))[0].1);
            // Neither does how much of the file is in the memory.
            for size in [600, 2000] {
                let found = with_blocks(size, || open(file, &read(file)));
                check(&format!("{file} in blocks of {size}"), &found[0].1);
            }
        }
    }

    #[test]
    fn all_formats_are_scaled() {
        let how = Overrides { scale: [("speed*".to_owned(), 0.1)].into(), ..Default::default() };
        for file in ["ride.csv.gz", "snappy.parquet", "several.xlsx", "stream.arrow"] {
            let bytes = read(file);
            let (part, before) = tables(file, &bytes, &[], MOST).unwrap().list.remove(0);
            let after = with_blocks(700, || part.load(&how).unwrap());
            let values = |t: &Table| {
                let c = t.columns.iter().find(|c| c.name.starts_with("speed")).unwrap_or_else(|| panic!("{file}"));
                let Data::Number(v) = &c.data else { panic!("{file}") };
                v.clone()
            };
            let (a, b) = (values(&before), values(&after));
            assert!(a.iter().zip(b.iter()).all(|(a, b)| a.is_nan() && b.is_nan() || a / 10.0 == b), "{file}");
        }
    }

    #[test]
    fn files_with_several_tables() {
        let zip = open("rides.zip", &read("rides.zip"));
        assert_eq!(zip.iter().map(|z| z.0.as_deref().unwrap()).collect::<Vec<_>>(), ["a/ride.csv", "b/ride.parquet"]);
        zip.iter().for_each(|(name, t)| check(name.as_deref().unwrap(), t));
        let bytes = read("rides.zip");
        let one = tables("rides.zip", &bytes, &["b/ride.parquet".to_owned()], MOST).unwrap().list;
        assert_eq!((one.len(), one[0].0.file.as_str()), (1, "ride.parquet"));
        check("Ride", &open("several.xlsx", &read("several.xlsx"))[0].1);
        // Configs go by the name that a file had before it was packed.
        assert_eq!(tables("ride.csv.gz", &read("ride.csv.gz"), &[], MOST).unwrap().list[0].0.file, "ride.csv");
    }

    #[test]
    fn incomplete_files() {
        let mut csv = String::from("t,v\n");
        (0..50_000).for_each(|i| csv += &format!("{i},{}\n", i * 7 % 1000));
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        std::io::Write::write_all(&mut gz, csv.as_bytes()).unwrap();
        let gz = gz.finish().unwrap();
        let t = &open("log.csv.gz", &gz[..gz.len() / 2])[0].1;
        assert!(t.rows > 10_000 && t.rows < 40_000 && t.notes.len() == 1, "{} {:?}", t.rows, t.notes);
        let parts = with_blocks(5000, || open("log.csv.gz", &gz[..gz.len() / 2]).remove(0).1);
        assert_eq!((parts.rows, &parts.notes), (t.rows, &t.notes));
        let stream = read("stream.arrow");
        let t = &open("a", &stream[..stream.len() - 500])[0].1;
        assert_eq!((t.rows, t.notes.len()), (100, 1));
    }

    #[test]
    fn other_files_are_named() {
        let fails = |b: &[u8]| tables("x", &b, &[], MOST).err().unwrap();
        assert!(fails(b"\x89HDF\r\n\x1a\n\0\0").contains("HDF5"));
        assert!(fails(b"PK\x05\x06").contains("damaged"));
        assert!(fails(b"PAR1").contains("damaged"));
        assert!(tables("x.json", &&b"{\"a\":"[..], &[], MOST).err().unwrap().contains("JSON"));
    }

    /// Damaged files may give errors or odd values, but nothing worse.
    #[test]
    fn damage_does_no_harm() {
        let mut seed = 1u64;
        let mut random = move |n: usize| {
            seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
            (seed >> 33) as usize % n
        };
        for file in [
            "zstd-v2.parquet",
            "delta.parquet",
            "lengths.parquet",
            "lz4-int96.parquet",
            "lz4.feather",
            "stream.arrow",
            "polars.arrow",
            "openpyxl.xlsx",
            "calc.ods",
            "old.xls",
            "records.json",
            "rides.zip",
        ] {
            let good = read(file);
            for _ in 0..60 {
                let mut bad = good.clone();
                for _ in 0..=random(4) {
                    let at = random(bad.len());
                    bad[at] = [0, 0xff, 0x7f, random(256) as u8][random(4)];
                }
                if random(4) == 0 {
                    bad.truncate(random(good.len()));
                }
                let _ = tables(file, &bad, &[], MOST);
                let _ = with_blocks(300, || tables(file, &bad, &[], MOST).map(|t| t.list.len()));
            }
        }
    }
}
