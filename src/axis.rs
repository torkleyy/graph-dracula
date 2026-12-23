//! Tick positions and value formatting.

use crate::time::{self, DAY, SEC, Zone};

pub struct Tick {
    pub at: f64,
    pub label: String,
    /// Second line, shown where the date (or minute) changes.
    pub sub: Option<String>,
}

/// How x values are to be read.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum XKind {
    Number,
    /// Seconds after `base_ns`, which is in UTC.
    Time {
        base_ns: i64,
        zone: Zone,
        dated: bool,
    },
}

/// The largest of 1, 2, 5 × 10ⁿ steps that gives at most `max` ticks.
pub fn step(span: f64, max: f64) -> f64 {
    let raw = span / max.max(1.0);
    let mag = 10f64.powf(raw.log10().floor());
    mag * [1.0, 2.0, 5.0, 10.0].into_iter().find(|s| s * mag >= raw * 0.999_999).unwrap_or(10.0)
}

pub fn number_ticks(lo: f64, hi: f64, max: f64) -> Vec<Tick> {
    let span = hi - lo;
    if !(span > 0.0 && span.is_finite()) {
        return Vec::new();
    }
    let s = step(span, max);
    let first = (lo / s).ceil();
    let far = lo.abs().max(hi.abs());
    (0..200)
        .map(|i| (first + i as f64) * s)
        .take_while(|v| *v <= hi)
        // The sum of -0.3 and 0.3 should read 0, not 5e-17.
        .map(|v| if v.abs() < s * 1e-6 { 0.0 } else { v })
        .map(|at| Tick { at, label: tick_label(at, s, far), sub: None })
        .collect()
}

/// `far` is the largest value on the axis, so that all its labels have the same form.
fn tick_label(v: f64, step: f64, far: f64) -> String {
    if (far >= 1e7 && step >= 1e4) || far < 1e-3 {
        // Enough digits to tell neighbours apart.
        let digits = ((far / step).log10().floor() + 1.0).clamp(0.0, 12.0) as usize;
        return if v == 0.0 { "0".into() } else { exponent(v, digits) };
    }
    let decimals = (-step.log10().floor()).clamp(0.0, 9.0) as usize;
    grouped(v, decimals)
}

fn exponent(v: f64, digits: usize) -> String {
    let s = format!("{v:.digits$e}");
    let (m, e) = s.split_once('e').unwrap_or((&s, "0"));
    let m = if m.contains('.') { m.trim_end_matches('0').trim_end_matches('.') } else { m };
    format!("{m}e{e}")
}

/// Fixed decimals with a thin space between thousands from 10 000 up.
pub fn grouped(v: f64, decimals: usize) -> String {
    let s = format!("{:.decimals$}", v.abs());
    let (int, frac) = s.split_once('.').map_or((s.as_str(), ""), |(i, f)| (i, f));
    let mut out = String::new();
    if v < 0.0 && s.bytes().any(|c| matches!(c, b'1'..=b'9')) {
        out.push('-');
    }
    for (i, c) in int.chars().enumerate() {
        if int.len() > 4 && i > 0 && (int.len() - i).is_multiple_of(3) {
            out.push('\u{a0}');
        }
        out.push(c);
    }
    if !frac.is_empty() {
        out.push('.');
        out += frac;
    }
    out
}

/// A value for tooltips: as precise as the file, but no more than useful at `range`.
pub fn value(v: f64, decimals: Option<u8>, file: u8, range: f64) -> String {
    if v.is_nan() {
        return "–".into();
    }
    if v.is_infinite() {
        return if v > 0.0 { "∞".into() } else { "-∞".into() };
    }
    let useful = match range.abs() {
        r if r >= 1000.0 => 1,
        r if r >= 100.0 => 2,
        r if r >= 1.0 => 3,
        r if r > 0.0 => (3.0 - r.log10().floor()).min(9.0) as u8,
        _ => 3,
    };
    let decimals = decimals.unwrap_or(useful.min(file));
    if v.abs() >= 1e12 || (v != 0.0 && v.abs() < 1e-6) {
        return exponent(v, 5);
    }
    grouped(v, decimals as usize)
}

pub fn x_ticks(kind: XKind, lo: f64, hi: f64, max: f64) -> Vec<Tick> {
    match kind {
        XKind::Number => number_ticks(lo, hi, max),
        XKind::Time { base_ns, zone, dated } => time_ticks(lo, hi, base_ns, zone, dated, max),
    }
}

/// The time `x` seconds after `base`. The ends of an axis may be further apart than i64 nanoseconds reach.
fn after(base: i64, x: f64) -> i64 {
    const LAST: i128 = (i64::MAX / DAY - 1) as i128 * DAY as i128;
    (base as i128 + (x * SEC as f64).round() as i128).clamp(-LAST, LAST) as i64
}

fn time_ticks(lo: f64, hi: f64, base_ns: i64, zone: Zone, dated: bool, max: f64) -> Vec<Tick> {
    const STEPS: [f64; 24] = [
        1.0,
        2.0,
        5.0,
        10.0,
        15.0,
        30.0,
        60.0,
        120.0,
        300.0,
        600.0,
        900.0,
        1800.0,
        3600.0,
        7200.0,
        10_800.0,
        21_600.0,
        43_200.0,
        86_400.0,
        172_800.0,
        345_600.0,
        604_800.0,
        864_000.0,
        1_209_600.0,
        1_728_000.0,
    ];
    let span = hi - lo;
    if !(span > 0.0 && span.is_finite()) {
        return Vec::new();
    }
    // Work relative to local midnight before the base, where f64 seconds stay exact.
    let offset = zone.offset(after(base_ns, lo));
    let local = base_ns + offset as i64 * 60 * SEC;
    let day0 = local.div_euclid(DAY);
    let shift = local.rem_euclid(DAY) as f64 / SEC as f64;
    let raw = span / max.max(1.0);
    // Where a local time is on the axis. The zone may change its offset within view.
    let place = |v: f64| match zone {
        Zone::Fixed(_) => v - shift,
        Zone::Local => (zone.utc(after(day0 * DAY, v)) as i128 - base_ns as i128) as f64 / SEC as f64,
    };
    if raw > 1_728_000.0 && dated {
        return month_ticks(lo + shift, hi + shift, day0, place, max);
    }
    let s = if raw < 1.0 { step(span, max) } else { STEPS.into_iter().find(|s| *s >= raw).unwrap_or(raw) };
    let first = ((lo + shift) / s).ceil();
    let mut last_day = i64::MIN;
    let mut last_min = i64::MIN;
    let decimals = (-s.log10().floor()).clamp(0.0, 9.0) as usize;
    let mut out = Vec::new();
    for i in 0..200 {
        let v = (first + i as f64) * s;
        // Up to an hour, ticks are evenly spaced, and only their labels differ.
        let at = if s > 3600.0 { place(v) } else { v - shift };
        if at > hi {
            break;
        }
        // Round so that 59.9999999 does not print as :59.
        let change = zone.offset(after(base_ns, at)) - offset;
        let ns = after(day0 * DAY, if s > 3600.0 { at + shift } else { v }) + change as i64 * 60 * SEC;
        let f = time::fields(ns);
        let day = ns.div_euclid(DAY);
        let date = || format!("{} {} {}", f.day, time::month_name(f.month), f.year);
        let clock = || format!("{:02}:{:02}", f.hour, f.min);
        let (label, sub);
        if s >= 86_400.0 && dated {
            label = format!("{} {}", f.day, time::month_name(f.month));
            sub = (last_day == i64::MIN || time::fields(last_day * DAY).year != f.year).then(|| f.year.to_string());
        } else if s >= 1.0 {
            label = if s >= 60.0 { clock() } else { format!("{}:{:02}", clock(), f.sec) };
            sub = (dated && day != last_day).then(date);
        } else {
            let minute = ns.div_euclid(60 * SEC);
            let sec = f.sec as f64 + f.ns as f64 / SEC as f64;
            label = format!(":{sec:0w$.decimals$}", w = decimals + 3);
            sub = match (dated && day != last_day, minute != last_min) {
                (true, _) => Some(format!("{}, {}", date(), clock())),
                (_, true) => Some(clock()),
                _ => None,
            };
            last_min = minute;
        }
        last_day = day;
        out.push(Tick { at, label, sub });
    }
    out
}

/// `place` turns seconds after `day0` into a position.
fn month_ticks(lo: f64, hi: f64, day0: i64, place: impl Fn(f64) -> f64, max: f64) -> Vec<Tick> {
    let months = (hi - lo) / (30.44 * 86_400.0) / max;
    let s = [1, 2, 3, 6].into_iter().find(|s| *s as f64 >= months);
    let s = s.unwrap_or_else(|| step((hi - lo) / (365.25 * 86_400.0), max).max(1.0) as i64 * 12);
    let (y, m, _) = time::civil_from_days(day0 + (lo / 86_400.0).floor() as i64);
    let mut n = (y * 12 + m as i64 - 1).div_euclid(s) * s;
    let mut out: Vec<Tick> = Vec::new();
    let mut last_year = i64::MIN;
    while out.len() < 200 {
        let (y, m) = (n.div_euclid(12), n.rem_euclid(12) as u32 + 1);
        let v = (time::days_from_civil(y, m, 1) - day0) as f64 * 86_400.0;
        n += s;
        if v < lo {
            continue;
        }
        if v > hi {
            break;
        }
        let (label, sub) = if s >= 12 {
            (y.to_string(), None)
        } else {
            (time::month_name(m).to_owned(), (y != last_year).then(|| y.to_string()))
        };
        last_year = y;
        out.push(Tick { at: place(v), label, sub });
    }
    out
}

/// The x position without the date, with sub-seconds only if the data needs them. `file` is the number of decimals there.
pub fn x_value(kind: XKind, x: f64, step: f64, file: u8) -> String {
    match kind {
        XKind::Number if step >= 1.0 && step.fract() == 0.0 && x.fract() == 0.0 => value(x, Some(0), 0, step),
        XKind::Number => value(x, None, file, step.max(x.abs() * 1e-6) * 10.0),
        XKind::Time { base_ns, zone, dated } => {
            let decimals =
                if step >= 1.0 || step <= 0.0 { 0 } else { (-step.log10().floor() + 1.0).clamp(3.0, 9.0) as u32 };
            let unit = SEC / 10i64.pow(decimals);
            let ns = zone.local(after(base_ns, x));
            let ns = (ns + unit / 2).div_euclid(unit) * unit;
            let f = time::fields(ns);
            // Elapsed times may exceed a day.
            let hour = if dated { f.hour } else { f.hour + ns.div_euclid(DAY) * 24 };
            let mut s = format!("{hour:02}:{:02}:{:02}", f.min, f.sec);
            if decimals > 0 {
                s += &format!(".{:0w$}", f.ns / unit, w = decimals as usize);
            }
            s
        }
    }
}

fn day_of(kind: XKind, x: f64) -> Option<time::Fields> {
    let XKind::Time { base_ns, zone, dated: true } = kind else { return None };
    Some(time::fields(zone.local(after(base_ns, x))))
}

/// The day of an x position, such as `14 Jun`.
pub fn date(kind: XKind, x: f64) -> Option<String> {
    day_of(kind, x).map(|f| format!("{} {}", f.day, time::month_name(f.month)))
}

/// An x position to edit, which `read_x` understands.
pub fn write_x(kind: XKind, x: f64, step: f64, file: u8) -> String {
    let date = day_of(kind, x).map(|f| format!("{}-{:02}-{:02} ", f.year, f.month, f.day));
    date.unwrap_or_default() + &x_value(kind, x, step, file).replace('\u{a0}', "")
}

/// `near` is the position that the text replaces.
pub fn read_x(kind: XKind, text: &str, near: f64) -> Option<f64> {
    match kind {
        XKind::Number => read_number(text),
        XKind::Time { base_ns, zone, dated } => {
            let near = zone.local(after(base_ns, near));
            let ns = time::read(text, near, dated, zone)?;
            Some((ns as i128 - base_ns as i128) as f64 / SEC as f64)
        }
    }
}

pub fn read_number(text: &str) -> Option<f64> {
    let text: String = text.chars().filter(|c| !c.is_whitespace()).collect();
    text.replace(',', ".").replace('−', "-").parse().ok().filter(|v: &f64| v.is_finite())
}

/// A length of time in its two largest units, such as `2 h 13 min`.
pub fn duration(seconds: f64) -> String {
    if seconds < 1.0 {
        let ms = seconds * 1000.0;
        return format!("{} ms", grouped(ms, if ms < 10.0 { 1 } else { 0 }));
    }
    if seconds < 60.0 {
        return format!("{} s", grouped((seconds * 10.0).round() / 10.0, (seconds.fract() > 0.05) as usize));
    }
    const UNITS: [(&str, u64); 4] = [("d", 86_400), ("h", 3600), ("min", 60), ("s", 1)];
    let mut rest = seconds.round() as u64;
    let largest = UNITS.iter().position(|(_, n)| rest >= *n).unwrap_or(3);
    let mut parts = Vec::new();
    for (unit, n) in UNITS.iter().skip(largest).take(2) {
        if rest >= *n {
            parts.push(format!("{} {unit}", rest / n));
        }
        rest %= n;
    }
    parts.join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn labels(t: &[Tick]) -> Vec<&str> {
        t.iter().map(|t| t.label.as_str()).collect()
    }

    #[test]
    fn numeric() {
        assert_eq!(labels(&number_ticks(-0.31, 0.31, 7.0)), ["-0.3", "-0.2", "-0.1", "0.0", "0.1", "0.2", "0.3"]);
        assert_eq!(
            labels(&number_ticks(0.0, 20_000.0, 4.0)),
            ["0", "5000", "10\u{a0}000", "15\u{a0}000", "20\u{a0}000"]
        );
        assert_eq!(labels(&number_ticks(0.0, 3e8, 3.0)), ["0", "1e8", "2e8", "3e8"]);
        assert_eq!(labels(&number_ticks(-1e-6, 1e-6, 4.0)), ["-1e-6", "-5e-7", "0", "5e-7", "1e-6"]);
        // Far from zero, neighbours still differ.
        assert_eq!(labels(&number_ticks(2e7, 2e7 + 2.0, 2.0))[..2], ["20\u{a0}000\u{a0}000", "20\u{a0}000\u{a0}001"]);
        assert_eq!(labels(&number_ticks(1.7e9, 1.7e9 + 2e6, 2.0))[..2], ["1.7e9", "1.701e9"]);
        assert!(number_ticks(1.0, 1.0, 5.0).is_empty());
    }

    #[test]
    fn clock_and_dates() {
        let base_ns = (time::days_from_civil(2025, 2, 11) * 86_400 + 20 * 3600 + 1800) * SEC;
        let k = XKind::Time { base_ns, zone: Zone::Fixed(60), dated: true };
        // Local time starts at 21:30.
        let t = x_ticks(k, 0.0, 4.0 * 3600.0, 5.0);
        assert_eq!(labels(&t), ["22:00", "23:00", "00:00", "01:00"]);
        assert_eq!(t[0].sub.as_deref(), Some("11 Feb 2025"));
        assert_eq!(t[2].sub.as_deref(), Some("12 Feb 2025"));
        assert_eq!(t[0].at, 1800.0);
        let t = x_ticks(k, 0.2, 0.9, 7.0);
        assert_eq!(labels(&t)[..2], [":00.2", ":00.3"]);
        let t = x_ticks(k, 0.0, 200.0 * 86_400.0, 8.0);
        assert_eq!(labels(&t)[..2], ["Mar", "Apr"]);
        assert_eq!(x_value(k, 0.25, 0.01, 0), "21:30:00.250");
        assert_eq!(x_value(k, 59.9999, 1.0, 0), "21:31:00");
    }

    #[test]
    fn ticks_when_summer_ends() {
        // From midnight in Berlin on.
        let base_ns = (time::days_from_civil(2025, 10, 25) * 86_400 + 22 * 3600) * SEC;
        let k = XKind::Time { base_ns, zone: Zone::Local, dated: true };
        let t = x_ticks(k, 0.0, 5.0 * 3600.0, 6.0);
        assert_eq!(labels(&t), ["00:00", "01:00", "02:00", "02:00", "03:00", "04:00"]);
        // The day has 25 hours.
        let t = x_ticks(k, 0.0, 30.0 * 3600.0, 3.0);
        assert_eq!(labels(&t), ["00:00", "12:00", "00:00"]);
        assert_eq!(t.iter().map(|t| t.at / 3600.0).collect::<Vec<_>>(), [0.0, 13.0, 25.0]);
        let t = x_ticks(k, 0.0, 200.0 * 86_400.0, 8.0);
        assert_eq!((labels(&t)[0], t[0].at), ("Nov", 6.0 * 86_400.0 + 3600.0));
        assert_eq!(x_value(k, 3.5 * 3600.0, 1.0, 0), "02:30:00");
    }

    #[test]
    fn positions_are_read_as_written() {
        let base_ns = (time::days_from_civil(2025, 2, 11) * 86_400 + 20 * 3600 + 1800) * SEC;
        let k = XKind::Time { base_ns, zone: Zone::Local, dated: true };
        assert_eq!(write_x(k, 60.0, 1.0, 0), "2025-02-11 21:31:00");
        assert_eq!(read_x(k, "2025-02-11 21:31:00", 0.0), Some(60.0));
        assert_eq!(read_x(k, "22:30", 0.0), Some(3600.0));
        let elapsed = XKind::Time { base_ns: 0, zone: Zone::UTC, dated: false };
        assert_eq!(write_x(elapsed, 90_061.0, 1.0, 0), "25:01:01");
        assert_eq!(read_x(elapsed, "25:01:01", 0.0), Some(90_061.0));
        assert_eq!(write_x(XKind::Number, 12_345.0, 1.0, 0), "12345");
        assert_eq!((read_x(XKind::Number, "1 234,5", 0.0), read_x(XKind::Number, "x", 0.0)), (Some(1234.5), None));
    }

    #[test]
    fn durations() {
        let of = [0.25, 4.0, 12.5, 60.0, 185.0, 7980.0, 90_000.0, 86_460.0].map(duration);
        assert_eq!(of, ["250 ms", "4 s", "12.5 s", "1 min", "3 min 5 s", "2 h 13 min", "1 d 1 h", "1 d"]);
    }

    #[test]
    fn far_dates() {
        let base_ns = time::days_from_civil(1680, 1, 1) * DAY;
        let k = XKind::Time { base_ns, zone: Zone::UTC, dated: true };
        let x = (time::days_from_civil(2260, 12, 31) - time::days_from_civil(1680, 1, 1)) as f64 * 86_400.0;
        assert_eq!(x_value(k, x + 3600.0, 1.0, 0), "01:00:00");
        let t = x_ticks(k, x, x + 4.0 * 3600.0, 5.0);
        assert_eq!((labels(&t)[1], t[0].sub.as_deref()), ("01:00", Some("31 Dec 2260")));
        // Beyond what can be stored, there are still no wrong turns.
        assert_eq!(x_ticks(k, x * 1.1, x * 1.1 + 60.0, 5.0).len(), x_ticks(k, x, x + 60.0, 5.0).len());
    }

    #[test]
    fn values() {
        assert_eq!(value(14.03833, None, 6, 50.0), "14.038");
        assert_eq!(value(14.0, None, 0, 50.0), "14");
        assert_eq!(value(f64::NAN, None, 3, 1.0), "–");
        assert_eq!(value(-0.0001, None, 6, 5000.0), "0.0");
        assert_eq!(value(1234567.0, Some(0), 0, 1.0), "1\u{a0}234\u{a0}567");
        assert_eq!(x_value(XKind::Number, 525.0, 1.0, 0), "525");
        assert_eq!(x_value(XKind::Number, 0.525, 0.005, 3), "0.525");
    }
}
