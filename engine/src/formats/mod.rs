//! Finds out what a file is by its content, whatever its name says, and gets the tables out of it.

mod arrow;
mod cut;
mod excel;
mod grid;
mod json;
mod ods;
mod parquet;
mod typed;
mod unpack;
mod xls;
mod xml;

use crate::csv::{self, Overrides, Table};
use grid::Grid;
use std::borrow::Cow;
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
    Text(Cow<'a, [u8]>),
    /// Cells, and what kind of file they are from.
    Cells(Grid, &'static str),
    Parquet(Cow<'a, [u8]>),
    Arrow(Cow<'a, [u8]>),
}

/// One of the tables in a file.
pub struct Part<'a> {
    /// The name of a sheet, or of a file in an archive. Most files have only one table without a name.
    pub name: Option<String>,
    /// The name of the file it was in before it was packed.
    pub file: String,
    content: Content<'a>,
    notes: Vec<String>,
}

impl Part<'_> {
    /// Whether the file itself is the text of the table.
    pub fn is_plain(&self) -> bool {
        matches!(&self.content, Content::Text(Cow::Borrowed(_)))
    }

    pub fn load(&self, overrides: &Overrides) -> Result<Table, String> {
        let mut table = match &self.content {
            Content::Text(b) => csv::load(b, overrides),
            Content::Cells(g, source) => g.table(source, overrides),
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
    bytes: Cow<'a, [u8]>,
    wanted: &[String],
    most: usize,
    depth: usize,
) -> Result<Vec<Part<'a>>, String> {
    let one = |content| Ok(vec![Part { name: None, file: file.to_owned(), content, notes: Vec::new() }]);
    let sheets = |sheets: Vec<(String, Grid)>, source| {
        let part = |(name, grid)| {
            let content = Content::Cells(grid, source);
            Part { name: Some(name), file: file.to_owned(), content, notes: Vec::new() }
        };
        Ok(sheets.into_iter().map(part).collect())
    };
    let packed =
        matches!(&*bytes, [0x1f, 0x8b, ..] | [0x28, 0xb5, 0x2f, 0xfd, ..] | [0x50..=0x5f, 0x2a, 0x4d, 0x18, ..]);
    if packed && depth < 4 {
        let mut notes = Vec::new();
        let content =
            if bytes[0] == 0x1f { unpack::gzip(&bytes, &mut notes) } else { unpack::zstd(&bytes, &mut notes) }?;
        let inner = [".gz", ".gzip", ".zst", ".zstd"].iter().find_map(|e| {
            let start = file.len().checked_sub(e.len())?;
            file.get(start..)?.eq_ignore_ascii_case(e).then(|| &file[..start])
        });
        let mut parts = open(inner.unwrap_or(file), Cow::Owned(content), wanted, most, depth + 1)?;
        parts.iter_mut().for_each(|p| p.notes.extend(notes.iter().cloned()));
        return Ok(parts);
    }
    if bytes.starts_with(b"PK\x03\x04") || bytes.starts_with(b"PK\x05\x06") {
        let zip = Zip::open(&bytes)?;
        if let Some(main) = excel::main_part(&zip) {
            return if main.ends_with(".bin") {
                Err("This is a binary Excel workbook. Save it as .xlsx to open it here.".into())
            } else if main.starts_with("word/") || main.starts_with("ppt/") {
                Err("This is an office document without tables of data.".into())
            } else {
                sheets(excel::sheets(&zip, &main, wanted)?, "Excel workbook")
            };
        }
        if zip.has("content.xml") && zip.has("mimetype") {
            return sheets(ods::sheets(&zip, wanted)?, "OpenDocument sheet");
        }
        if zip.has("Index/Document.iwa") || zip.has("Index.zip") {
            return Err("This is an Apple Numbers document. Export it as Excel or CSV to open it here.".into());
        }
        return archive(&zip, wanted, most, depth);
    }
    if bytes.starts_with(b"\xd0\xcf\x11\xe0\xa1\xb1\x1a\xe1") {
        return sheets(xls::sheets(&bytes, wanted)?, "Excel workbook");
    }
    if bytes.starts_with(b"PAR1") || bytes.starts_with(b"PARE") {
        return one(Content::Parquet(bytes));
    }
    if bytes.starts_with(b"ARROW1") || is_stream(&bytes) {
        return one(Content::Arrow(bytes));
    }
    if let Some(what) = foreign(&bytes) {
        return Err(format!("This is {what}, which Graph Dracula cannot read."));
    }
    let head = &bytes[..bytes.len().min(1000)];
    let first = csv::decode(head).0.iter().copied().find(|c| !c.is_ascii_whitespace() && *c != 0x1e);
    if matches!(first, Some(b'{' | b'[')) {
        match json::load(&csv::decode(&bytes).0) {
            Some(grid) => return one(Content::Cells(grid, "JSON")),
            None if file.to_lowercase().contains("json") => return Err("The JSON in this file is damaged.".into()),
            None => {}
        }
    }
    one(Content::Text(bytes))
}

/// The files in an archive that have a table.
fn archive<'a>(zip: &Zip, wanted: &[String], most: usize, depth: usize) -> Result<Vec<Part<'a>>, String> {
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
        match zip.read(name).and_then(|b| open(file, Cow::Owned(b), &within(name), most, depth + 1)) {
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
pub fn tables<'a>(file: &str, bytes: &'a [u8], wanted: &[String], most: usize) -> Result<Tables<'a>, String> {
    let (mut list, mut poor, mut error) = (Vec::new(), Vec::new(), None);
    let mut found = open(file, Cow::Borrowed(bytes), wanted, most, 0)?;
    let mut notes = Vec::new();
    if found.is_empty() && !wanted.is_empty() {
        // A single sheet may have another name now.
        found = open(file, Cow::Borrowed(bytes), &[], most, 0)?;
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
    use crate::{
        csv::{Column, Data},
        time::{SEC, days_from_civil},
    };

    fn read(file: &str) -> Vec<u8> {
        std::fs::read(format!("{}/../tests/files/{file}", env!("CARGO_MANIFEST_DIR"))).unwrap()
    }

    fn open(file: &str, bytes: &[u8]) -> Vec<(Option<String>, Table)> {
        let found = tables(file, bytes, &[], MOST).unwrap_or_else(|e| panic!("{file}: {e}"));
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
            Data::Number(ms) => ms.iter().map(|v| *v as i64 * 1_000_000).collect(),
            _ => panic!("{what} has no times"),
        };
        assert!(time.iter().enumerate().all(|(i, t)| *t == start + i as i64 * SEC / 2), "{what}: {:?}", &time[..5]);
        let Data::Number(speed) = &column("speed").data else { panic!("{what}") };
        for (i, v) in speed.iter().enumerate() {
            let want = 20.0 + (i * 37 % 100) as f64 / 8.0;
            assert!(if i % 10 == 3 { v.is_nan() } else { *v == want }, "{what}: speed {i} is {v}");
        }
        assert_eq!((column("speed").unit.as_deref(), column("speed").decimals), (Some("km/h"), 3), "{what}");
        let Data::Number(gear) = &column("gear").data else { panic!("{what}") };
        assert!(gear.iter().enumerate().all(|(i, v)| *v == (1 + i / 30) as f64), "{what}");
        let Data::Text { codes, labels } = &column("light").data else { panic!("{what}") };
        assert!(labels.iter().map(|l| l.to_lowercase()).eq(["false", "true"]), "{what}: {labels:?}");
        assert!(codes.iter().enumerate().all(|(i, v)| *v == (i % 40 < 20) as i32 as f64), "{what}");
        let Data::Text { codes, labels } = &column("note").data else { panic!("{what}") };
        assert_eq!(**labels, ["start", "brücke, \"old\"", "end"], "{what}");
        assert!([(0, 0.0), (50, 1.0), (119, 2.0)].iter().all(|(i, v)| codes[*i] == *v), "{what}");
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
        }
    }

    #[test]
    fn all_formats_are_scaled() {
        let how = Overrides { scale: [("speed*".to_owned(), 0.1)].into(), ..Default::default() };
        for file in ["ride.csv.gz", "snappy.parquet", "several.xlsx", "stream.arrow"] {
            let bytes = read(file);
            let (part, before) = tables(file, &bytes, &[], MOST).unwrap().list.remove(0);
            let after = part.load(&how).unwrap();
            let values = |t: &Table| {
                let c = t.columns.iter().find(|c| c.name.starts_with("speed")).unwrap_or_else(|| panic!("{file}"));
                let Data::Number(v) = &c.data else { panic!("{file}") };
                v.clone()
            };
            let (a, b) = (values(&before), values(&after));
            assert!(a.iter().zip(b.iter()).all(|(a, b)| a.is_nan() && b.is_nan() || a / 10.0 == *b), "{file}");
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
        let stream = read("stream.arrow");
        let t = &open("a", &stream[..stream.len() - 500])[0].1;
        assert_eq!((t.rows, t.notes.len()), (100, 1));
    }

    #[test]
    fn other_files_are_named() {
        let fails = |b: &[u8]| tables("x", b, &[], MOST).err().unwrap();
        assert!(fails(b"\x89HDF\r\n\x1a\n\0\0").contains("HDF5"));
        assert!(fails(b"PK\x05\x06").contains("damaged"));
        assert!(fails(b"PAR1").contains("damaged"));
        assert!(tables("x.json", b"{\"a\":", &[], MOST).err().unwrap().contains("JSON"));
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
            }
        }
    }
}
