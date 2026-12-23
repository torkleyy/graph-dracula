//! Writes the synthetic files in `samples/`, and large ones for speed tests:
//!
//! ```sh
//! cargo run --example generate                      # samples/
//! cargo run --example generate -- 3000000 big.csv   # that many rows
//! ```

use std::{
    f64::consts::TAU,
    fs::{self, File},
    io::{BufWriter, Result, Write},
};

/// A small deterministic generator, so that the samples never change by accident.
struct Noise(u64);

impl Noise {
    fn uniform(&mut self) -> f64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 11) as f64 / (1u64 << 53) as f64
    }

    /// Roughly normal with the given spread.
    fn spread(&mut self, s: f64) -> f64 {
        ((0..6).map(|_| self.uniform()).sum::<f64>() - 3.0) * s * 1.4
    }
}

fn smooth(x: f64, from: f64, to: f64) -> f64 {
    let t = ((x - from) / (to - from)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

/// One hour on an e-bike: ISO timestamps, units in the header, states, a status
/// register, error codes and sparse notes.
fn ride(out: &mut impl Write) -> Result<()> {
    let mut n = Noise(0x5eed);
    writeln!(
        out,
        "time,speed [km/h],cadence [rpm],heart rate [bpm],altitude [m],battery [V],current [A],motor [°C],assist,status,error,brake,note"
    )?;
    let (mut speed, mut heart, mut motor, mut charge, mut hot) = (0.0, 92.0, 21.0, 1.0, false);
    let height =
        |s: f64| 180.0 + 240.0 * smooth(s, 500.0, 1700.0) - 150.0 * smooth(s, 1950.0, 2500.0) + 9.0 * (s / 140.0).sin();
    for i in 0..3600 {
        let s = i as f64;
        let grade = (height(s + 5.0) - height(s - 5.0)) / 10.0;
        let stopped = (1750..1900).contains(&i) || !(20..=3560).contains(&i) || (2900..2925).contains(&i);
        let assist = match i {
            _ if stopped => "OFF",
            500..1700 if grade > 0.24 => "TURBO",
            400..1750 => "TOUR",
            1950..2500 => "OFF",
            _ => "ECO",
        };
        let help = match assist {
            "TURBO" => 13.0,
            "TOUR" => 7.0,
            "ECO" => 3.0,
            _ => 0.0,
        };
        hot = motor > if hot { 62.0 } else { 70.0 };
        let target =
            if stopped { 0.0 } else { (25.0 - grade * 45.0 + help * 0.4 + 2.0 * (s / 31.0).sin()).clamp(6.0, 52.0) };
        let brake = target < speed - 2.5;
        speed += (target - speed) * 0.09 + n.spread(0.12) * (speed > 1.0) as u8 as f64;
        speed = speed.max(0.0);
        let cadence: f64 = if stopped || speed > 38.0 { 0.0 } else { 74.0 + 9.0 * (s / 47.0).sin() + n.spread(2.0) };
        let current =
            if stopped { 0.12 } else { (help * (1.0 + grade) * if hot { 0.6 } else { 1.0 } + n.spread(0.35)).max(0.0) };
        heart += (92.0 + cadence * 0.45 + grade.max(0.0) * 90.0 - heart) * 0.012 + n.spread(0.3);
        motor += (21.0 + current * 4.6 - motor) * 0.0045 + n.spread(0.03);
        charge -= current * 9e-6;
        let battery = 34.5 + 7.0 * charge - current * 0.09 + n.spread(0.015);
        let light = i > 2700;
        let error = match i {
            1310..1335 => 21,
            2903..2911 => 40,
            _ => 0,
        };
        let status = (!stopped) as u8
            | ((help > 0.0) as u8) << 1
            | (light as u8) << 2
            | (hot as u8) << 3
            | ((error > 0) as u8) << 5;
        let note = match i {
            20 => "Start",
            1700 => "Summit",
            2500 => "Lake road",
            2903 => "Puncture?",
            3560 => "Home",
            _ => "",
        };
        // The heart rate strap drops out for a while.
        let pulse = if (2210..2260).contains(&i) { String::new() } else { format!("{heart:.0}") };
        writeln!(
            out,
            "2025-06-14T17:{:02}:{:02}+02:00,{speed:.1},{cadence:.0},{pulse},{:.1},{battery:.2},{current:.2},{motor:.1},{assist},0x{status:02X},{error},{},{note}",
            i / 60,
            i % 60,
            height(s) + n.spread(0.1),
            if brake { "on" } else { "off" },
        )?;
    }
    Ok(())
}

/// Two days in a greenhouse, as a German spreadsheet exports it: a preamble, separate
/// date and time columns, semicolons and decimal commas.
fn greenhouse(out: &mut impl Write) -> Result<()> {
    let mut n = Noise(0x9eaf);
    let de = |v: f64, digits: usize| format!("{v:.digits$}").replace('.', ",");
    writeln!(out, "Gewächshaus Nord\nExport;Messwerte\n")?;
    writeln!(out, "Datum;Uhrzeit;Innen (°C);Außen (°C);Luftfeuchte (%);CO2 (ppm);Licht (klx);Pumpe;Lüftung")?;
    let (mut inside, mut damp, mut vent) = (17.0, 78.0, "zu");
    for i in 0..2 * 24 * 60 {
        let h = i as f64 / 60.0;
        let sun =
            ((h % 24.0 - 6.0) / 15.0 * TAU / 2.0).sin().max(0.0) * ((6.0..21.0).contains(&(h % 24.0)) as u8 as f64);
        let clouds = if h > 24.0 { 0.55 + 0.35 * (h * 3.1).sin() * (h * 1.3).cos() } else { 1.0 };
        let light = sun * clouds * 62.0;
        let outside = 13.0 + 8.0 * ((h - 9.0) / 24.0 * TAU).sin() + n.spread(0.05);
        vent = match inside {
            t if t > 29.0 => "offen",
            t if t < 23.5 => "zu",
            t if t > 25.0 && vent == "zu" || t < 27.0 && vent == "offen" => "halb",
            _ => vent,
        };
        let loss = match vent {
            "offen" => 0.05,
            "halb" => 0.025,
            _ => 0.007,
        };
        inside += light * 0.0052 - (inside - outside) * loss + n.spread(0.02);
        let pump = matches!(i % 720, 420..435);
        damp += (82.0 - light * 0.45 - damp) * 0.01 + pump as u8 as f64 * 0.5 + n.spread(0.08);
        let co2 = 420.0 + 260.0 * (1.0 - sun) * if vent == "zu" { 1.0 } else { 0.3 } + n.spread(3.0);
        writeln!(
            out,
            "{:02}.05.2025;{:02}:{:02};{};{};{};{co2:.0};{};{};{vent}",
            12 + i / 1440,
            i / 60 % 24,
            i % 60,
            de(inside, 2),
            de(outside, 2),
            de(damp, 1),
            de(light, 1),
            if pump { "ein" } else { "aus" },
        )?;
    }
    Ok(())
}

/// A damped spring. It has no time column, and x runs back and forth.
fn spring(out: &mut impl Write) -> Result<()> {
    writeln!(out, "displacement (mm)\tforce (N)\tvelocity (mm/s)")?;
    for i in 0..1200 {
        let t = i as f64 / 100.0;
        let fade = (-t / 6.0).exp();
        let (x, v) = (12.0 * fade * (t * 4.0).cos(), -48.0 * fade * (t * 4.0).sin());
        writeln!(out, "{x:.4}\t{:.4}\t{v:.3}", 2.4 * x + 0.004 * x * x * x + 0.09 * v)?;
    }
    Ok(())
}

/// Many rows at 100 Hz for speed tests.
fn large(out: &mut impl Write, rows: u64) -> Result<()> {
    let mut n = Noise(0xb16);
    writeln!(out, "time,a,b,c,d,e,f,count,state,flags")?;
    let mut walk = [0.0; 3];
    for i in 0..rows {
        let t = i as f64 / 100.0;
        walk.iter_mut().for_each(|w| *w += n.spread(0.02));
        let spike = if i % 777_777 == 5 { 40.0 } else { 0.0 };
        writeln!(
            out,
            "{:.2},{:.4},{:.4},{:.4},{:.3},{:.3},{:.5},{},{},{}",
            1_750_000_000.0 + t,
            (t / 60.0).sin() * 10.0 + n.spread(0.3) + spike,
            walk[0],
            walk[1],
            100.0 + walk[2],
            n.uniform() * 50.0,
            (t * 0.7).cos(),
            i % 4096,
            ["idle", "ramp", "hold"][(i / 90_000 % 3) as usize],
            i / 5000 % 16,
        )?;
    }
    Ok(())
}

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let create = |path: &str| File::create(path).map(|f| BufWriter::with_capacity(1 << 20, f));
    if let [rows, path] = &args[..] {
        let rows = rows.parse().expect("the first argument is the number of rows");
        return large(&mut create(path)?, rows);
    }
    fs::create_dir_all("samples/e-bike")?;
    ride(&mut create("samples/e-bike/ride_2025-06-14.csv")?)?;
    greenhouse(&mut create("samples/greenhouse.csv")?)?;
    spring(&mut create("samples/spring.tsv")?)
}
