//! Measures the CPU time of what goes through all the rows, summed up over all threads:
//!
//! ```sh
//! cargo run --release -p engine --example bench -- DIR [FILTER [MILLISECONDS]]
//! ```
//!
//! `DIR` has the files to load. Each case runs several times, of which the fastest counts. Instructions and cycles, which
//! only macOS tells, depend less on what else the computer is doing.

use engine::{
    csv::{Column, Data, Overrides, Table},
    draw::{self, XMap},
    expr::{Expr, Scope},
    formats, join,
    live::Lines,
    numbers::Numbers,
    par,
    parcel::{Receiver, Sender},
    series::{Runs, Series},
    source,
    time::{Order, Stamp},
    timeline::{detect_x, go_on, statistics, times},
};
use std::{hint::black_box, path::Path, sync::Arc, time::Instant};

/// CPU time in nanoseconds, instructions and cycles so far.
#[cfg(target_os = "macos")]
fn used() -> [u64; 3] {
    unsafe extern "C" {
        fn proc_pid_rusage(pid: i32, flavor: i32, buffer: *mut u64) -> i32;
        fn clock_gettime_nsec_np(clock: i32) -> u64;
    }
    let mut info = [0u64; 64];
    // Version 4 begins with an identifier of 16 bytes, and 12 is the clock of the process.
    unsafe {
        proc_pid_rusage(std::process::id() as i32, 4, info.as_mut_ptr());
        [clock_gettime_nsec_np(12), info[2 + 29], info[2 + 30]]
    }
}

/// Elsewhere, only the time that passes.
#[cfg(not(target_os = "macos"))]
fn used() -> [u64; 3] {
    static START: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    [START.get_or_init(Instant::now).elapsed().as_nanos() as u64, 0, 0]
}

struct Bench {
    filter: String,
    /// How long each case runs.
    time: u128,
}

impl Bench {
    fn run<T>(&self, name: &str, mut f: impl FnMut() -> T) {
        if !name.contains(&self.filter) {
            return;
        }
        let (start, mut best, mut n) = (Instant::now(), [u64::MAX; 3], 0);
        while n < 5 || start.elapsed().as_millis() < self.time {
            let before = used();
            black_box(f());
            let after = used();
            for k in 0..3 {
                best[k] = best[k].min(after[k] - before[k]);
            }
            n += 1;
        }
        let [ns, instructions, cycles] = best.map(|v| v as f64 / 1e6);
        println!("{name:32} {ns:10.4} ms {instructions:10.4} Minstr {cycles:10.4} Mcycles  ({n} runs)");
    }
}

fn load(path: &Path) -> Table {
    let file = source::open(path).unwrap();
    let mut found = formats::tables(&path.to_string_lossy(), &*file, &[], 1).unwrap();
    found.list.remove(0).1
}

struct Columns {
    x: Arc<Numbers>,
    names: Vec<String>,
    values: Vec<Arc<Numbers>>,
}

impl Scope for Columns {
    fn x(&self) -> Arc<Numbers> {
        self.x.clone()
    }

    fn channel(&mut self, name: &str) -> Result<Arc<Numbers>, String> {
        let i = self.names.iter().position(|n| n == name).ok_or("no such column")?;
        Ok(self.values[i].clone())
    }

    fn exact(&mut self, _: &str) -> Option<Arc<Vec<u64>>> {
        None
    }
}

fn numbers(t: &Table) -> (Vec<String>, Vec<Arc<Numbers>>) {
    let of = |d: &Data| match d {
        Data::Number(v) | Data::Text { codes: v, .. } => Some(v.clone()),
        _ => None,
    };
    t.columns.iter().filter_map(|c| Some((c.name.clone(), of(&c.data)?))).unzip()
}

fn main() {
    let mut args = std::env::args().skip(1);
    let dir = args.next().expect("the folder with the files");
    let filter = args.next().unwrap_or_default();
    let b = Bench { filter, time: args.next().map_or(500, |t| t.parse().expect("a number of milliseconds")) };
    let dir = Path::new(&dir);

    let mut files: Vec<_> = std::fs::read_dir(dir).unwrap().map(|f| f.unwrap().path()).collect();
    files.sort();
    for path in files.iter().filter(|p| p.is_file()) {
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        b.run(&format!("load {name}"), || load(path));
    }

    let t = load(&dir.join("plain.csv"));
    let stats = statistics(&t);
    b.run("statistics", || statistics(&t));
    b.run("detect x", || detect_x(&t, &stats));
    let iso = load(&dir.join("iso.csv"));
    let iso_stats = statistics(&iso);
    b.run("times", || times(&iso, &iso_stats, detect_x(&iso, &iso_stats).unwrap()));
    let back: Vec<i64> = (0..1_000_000i64).map(|i| (i - i / 250_000 * 100_000) * 10_000_000).collect();
    b.run("clock set back", || go_on(&mut back.clone()));

    let folder: Vec<_> =
        std::fs::read_dir(dir.join("folder")).map_or(Vec::new(), |d| d.map(|f| f.unwrap().path()).collect());
    if !folder.is_empty() {
        let tables = || par::map(folder.len(), |i| (folder[i].to_string_lossy().into_owned(), load(&folder[i])));
        b.run("load folder", tables);
        b.run("load and join folder", || join::join(tables(), None, None).table.rows);
        // Four devices that logged at the same time, each with its own clock.
        let mut devices = tables();
        devices.truncate(4);
        for (k, (_, t)) in devices.iter_mut().enumerate() {
            for (i, c) in t.columns.iter_mut().enumerate() {
                match &mut c.data {
                    Data::Number(_) if i == 0 => {
                        let ns = (0..t.rows as i64).map(|r| (1_750_000_000_000 + r * 10 + k as i64 % 3) * 1_000_000);
                        let stamp = Stamp::DateTime(Order::Ymd);
                        c.data = Data::Time { ns: Arc::new(ns.collect()), stamp, offset: None };
                    }
                    _ => c.name = format!("{} {k}", c.name),
                }
            }
        }
        let some = |t: &Table| {
            let columns = t.columns.iter().map(|c| Column {
                name: c.name.clone(),
                unit: None,
                data: match &c.data {
                    Data::Number(v) => Data::Number(v.clone()),
                    Data::Text { codes, labels } => Data::Text { codes: codes.clone(), labels: labels.clone() },
                    Data::Time { ns, stamp, offset } => Data::Time { ns: ns.clone(), stamp: *stamp, offset: *offset },
                    _ => Data::Empty,
                },
                decimals: c.decimals,
                bad: c.bad,
                hex: c.hex,
                exact: None,
            });
            Table { format: None, source: "", columns: columns.collect(), rows: t.rows, notes: Vec::new() }
        };
        b.run("join side by side", || {
            let all = devices.iter().map(|(n, t)| (n.clone(), some(t))).collect();
            join::join(all, None, None).table.rows
        });
    }

    let (names, values) = numbers(&t);
    let x = values[0].clone();
    b.run("series", || values.iter().map(|v| Series::new(v.clone())).collect::<Vec<_>>());
    let of = |name: &str| values[names.iter().position(|n| n == name).unwrap()].clone();
    b.run("runs of states", || Runs::new(&of("state"), false));
    b.run("runs of a counter", || Runs::new(&of("count"), false));
    b.run("hold", || of("a").hold());

    let mut scope = Columns { x: x.clone(), names: names.clone(), values: values.clone() };
    for f in [
        "a",
        "a * b",
        "a + 1",
        "a / b - c",
        "a % 3",
        "a ^ 2",
        "d ^ 1.5",
        "a < b",
        "a > 0 && b > 0",
        "abs(a)",
        "sqrt(d)",
        "exp(f)",
        "ln(d)",
        "log10(d)",
        "sin(a)",
        "tan(a)",
        "floor(a)",
        "round(a)",
        "sign(a)",
        "min(a, b)",
        "max(a, b, 1)",
        "clamp(a, 0, 5)",
        "if(a > 0, b, c)",
        "bit(flags, 1)",
        "delta(a)",
        "deriv(a)",
        "integral(a)",
        "mean(a, 1)",
        "mean(a, 120)",
        "t * 2",
        "!a",
        "-a",
    ] {
        b.run(&format!("formula {f}"), || Expr::parse(f).unwrap().eval(&mut scope).unwrap());
    }

    let all: Vec<Series> = values.iter().map(|v| Series::new(v.clone())).collect();
    let (lo, hi) = (x.first().unwrap(), x.last().unwrap());
    for (what, view) in [
        ("all", (lo, hi)),
        ("a tenth", (lo + (hi - lo) * 0.45, lo + (hi - lo) * 0.55)),
        ("few rows", (lo + 50.0, lo + 60.0)),
    ] {
        b.run(&format!("draw map, {what}"), || XMap::new(&x, view, 1800, None).first);
        let map = XMap::new(&x, view, 1800, None);
        let mut out = Vec::new();
        b.run(&format!("draw lines, {what}"), || {
            out.clear();
            for s in &all[1..7] {
                let (from, mut fade) = (out.len(), draw::Fade::new(1800.0, 2.2, 2.0));
                draw::line(&mut out, &map, s, s.range, 400.0, false, Some(&mut fade));
                fade.finish(&mut out[from..]);
            }
            out.len()
        });
        b.run(&format!("draw range, {what}"), || all.iter().map(|s| s.min_max(map.first, map.last).0).sum::<f64>());
        b.run(&format!("draw usual range, {what}"), || all.iter().map(|s| s.usual(map.first, map.last).0).sum::<f64>());
        let runs = [Runs::new(&of("state"), false), Runs::new(&of("count"), false)];
        b.run(&format!("draw lanes, {what}"), || runs.iter().map(|r| draw::spans(&map, r).len()).sum::<usize>());
        b.run(&format!("draw events, {what}"), || runs.iter().map(|r| draw::events(&map, r).len()).sum::<usize>());
        b.run(&format!("nearest row, {what}"), || (0..1000).map(|p| map.nearest(p as f64).unwrap()).sum::<usize>());
    }
    let (all_x, mut out) = (x.at(x.len() - 1) - x.at(0), Vec::new());
    for zoom in [true, false] {
        b.run(if zoom { "draw 50 steps of a zoom" } else { "draw 50 steps of a pan" }, || {
            let mut points = 0;
            let mut grid = draw::Grid::default();
            for step in 0..50 {
                let part = if zoom { 0.95f64.powi(step) } else { 0.4 } * all_x;
                let from = x.at(0) + if zoom { 0.013 } else { 0.02 } * step as f64 * part;
                let map = XMap::on(&mut grid, &x, (from, from + part), 1800, None);
                out.clear();
                for s in &all[1..7] {
                    let (from, mut fade) = (out.len(), draw::Fade::new(1800.0, 2.2, 2.0));
                    draw::line(&mut out, &map, s, s.range, 400.0, false, Some(&mut fade));
                    fade.finish(&mut out[from..]);
                }
                points += out.len();
            }
            points
        });
    }
    let curve = Series::new(of("a"));
    let map = XMap::new(&curve.values, curve.range, 1800, Some(&curve));
    let mut out = Vec::new();
    b.run("draw curve", || {
        out.clear();
        draw::line(&mut out, &map, &all[2], all[2].range, 400.0, false, None);
        out.len()
    });
    b.run("nearest on a curve", || map.nearest(700.0));

    // What a file gets while it is written: 200 times 100 rows.
    let text = std::fs::read(dir.join("plain.csv")).unwrap();
    let lines: Vec<&[u8]> = text.split_inclusive(|c| *c == b'\n').skip(1).take(20_000).collect();
    let pieces: Vec<Vec<u8>> = lines.chunks(100).map(<[&[u8]]>::concat).collect();
    b.run("follow a file", || {
        let mut rows = 0;
        for p in &pieces {
            rows += t.more(p, t.columns.len(), &Overrides::default()).unwrap().rows;
        }
        rows
    });
    let mut grown: Vec<Series> = values.iter().map(|v| Series::new(v.clone())).collect();
    b.run("follow a file, series", || grown.iter_mut().for_each(|s| s.grow(s.values.clone(), 999_900)));

    let named = |l: &&[u8]| {
        let cells = std::str::from_utf8(l).unwrap().trim().split(',').take(5);
        cells.zip(["t", "a", "b", "c", "d"]).map(|(c, n)| format!("{n}:{c}")).collect::<Vec<_>>().join(",")
    };
    let json = |l: &&[u8]| {
        let cells = std::str::from_utf8(l).unwrap().trim().split(',').take(5);
        let cells = cells.zip(["t", "a", "b", "c", "d"]).map(|(c, n)| format!("\"{n}\": {c}")).collect::<Vec<_>>();
        format!("{{{}}}", cells.join(", "))
    };
    let kinds = [
        ("CSV", lines.iter().map(|l| String::from_utf8_lossy(l).trim().to_owned()).collect::<Vec<_>>()),
        ("names", lines.iter().map(named).collect()),
        ("JSON", lines.iter().map(json).collect()),
    ];
    for (kind, lines) in &kinds {
        let pieces: Vec<Vec<u8>> = lines.chunks(100).map(|l| (l.join("\n") + "\n").into_bytes()).collect();
        b.run(&format!("live {kind}"), || {
            let (mut l, mut table) = (Lines::default(), None::<Table>);
            for (i, p) in pieces.iter().enumerate() {
                l.push(i as i64 * 100_000_000, p);
                match table.as_ref().filter(|_| !l.is_stale()).and_then(|t| l.more(t)) {
                    Some(more) => table.as_mut().unwrap().extend(more),
                    None => table = l.table(),
                }
            }
            table.map(|t| t.rows)
        });
    }

    b.run("pass to the page", || {
        let sender = Sender::new([&t].into_iter());
        let mut receiver = Receiver::new([&t].into_iter()).unwrap();
        for p in sender {
            receiver.add(&p).unwrap();
        }
    });
}
