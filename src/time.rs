//! Calendar maths and timestamp parsing. Small enough not to need a date library.

use serde::{Deserialize, Serialize};

pub const SEC: i64 = 1_000_000_000;
pub const DAY: i64 = 86_400 * SEC;
const MONTHS: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];

/// Days since 1970-01-01 (proleptic Gregorian).
pub fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let mp = (m as i64 + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d as i64 - 1;
    era * 146_097 + yoe * 365 + yoe / 4 - yoe / 100 + doy - 719_468
}

pub fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (yoe + era * 400 + (m <= 2) as i64, m, d)
}

pub fn month_name(m: u32) -> &'static str {
    MONTHS[(m as usize - 1) % 12]
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Order {
    Ymd,
    Dmy,
    Mdy,
}

/// What the cells of a time column contain.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Stamp {
    DateTime(Order),
    Date(Order),
    /// Time of day (or elapsed `h:mm:ss`) without a date.
    Clock,
}

pub struct Parsed {
    pub ns: i64,
    /// UTC offset in minutes, if the cell spelled one out.
    pub offset: Option<i32>,
    has_time: bool,
    meridiem: bool,
}

struct Scan<'a> {
    b: &'a [u8],
    i: usize,
}

impl<'a> Scan<'a> {
    fn peek(&self) -> u8 {
        self.b.get(self.i).copied().unwrap_or(0)
    }

    fn eat(&mut self, set: &[u8]) -> Option<u8> {
        let c = self.peek();
        (c != 0 && set.contains(&c)).then(|| {
            self.i += 1;
            c
        })
    }

    fn blanks(&mut self) {
        while self.peek() == b' ' {
            self.i += 1;
        }
    }

    fn digits(&mut self) -> &'a [u8] {
        let start = self.i;
        while self.peek().is_ascii_digit() {
            self.i += 1;
        }
        &self.b[start..self.i]
    }

    fn number(&mut self, max_len: usize) -> Option<i64> {
        let d = self.digits();
        (!d.is_empty() && d.len() <= max_len).then(|| value(d))
    }

    fn word(&mut self) -> &'a [u8] {
        let start = self.i;
        while self.peek().is_ascii_alphabetic() {
            self.i += 1;
        }
        &self.b[start..self.i]
    }

    fn month(&mut self) -> Option<i64> {
        if self.peek().is_ascii_digit() {
            return self.number(2);
        }
        let w = self.word();
        let m = MONTHS.iter().position(|m| w.len() >= 3 && w[..3].eq_ignore_ascii_case(m.as_bytes()))?;
        Some(m as i64 + 1)
    }

    fn date(&mut self, order: Order) -> Option<i64> {
        const SEPARATORS: &[u8] = b"-/._ ";
        let start = self.i;
        let (y, m, d);
        if self.peek().is_ascii_alphabetic() {
            m = self.month()?;
            self.blanks();
            d = self.number(2)?;
            self.eat(b",");
            self.blanks();
            y = self.number(4)?;
        } else {
            let first = self.digits();
            match first.len() {
                8 | 14 => {
                    self.i = start + 8;
                    y = value(&first[..4]);
                    m = value(&first[4..6]);
                    d = value(&first[6..8]);
                }
                4 => {
                    y = value(first);
                    let sep = self.eat(SEPARATORS)?;
                    m = self.month()?;
                    self.eat(&[sep])?;
                    d = self.number(2)?;
                }
                1 | 2 => {
                    let a = value(first);
                    let sep = self.eat(SEPARATORS)?;
                    self.blanks();
                    let named = self.peek().is_ascii_alphabetic();
                    let b = self.month()?;
                    self.eat(&[sep, b','])?;
                    self.blanks();
                    let last = self.digits();
                    let c = value(last);
                    if !matches!(last.len(), 2 | 4) && order != Order::Ymd {
                        return None;
                    }
                    (y, m, d) = match order {
                        _ if named => (c, b, a),
                        Order::Dmy => (c, b, a),
                        Order::Mdy => (c, a, b),
                        Order::Ymd => (a, b, c),
                    };
                }
                _ => return None,
            }
        }
        let y = match y {
            0..70 => y + 2000,
            70..100 => y + 1900,
            _ => y,
        };
        let leap = y % 4 == 0 && (y % 100 != 0 || y % 400 == 0);
        let len = match m {
            2 => 28 + leap as i64,
            4 | 6 | 9 | 11 => 30,
            1..=12 => 31,
            _ => return None,
        };
        // i64 nanoseconds reach from 1678 to 2261.
        if !(1..=len).contains(&d) || !(1680..=2260).contains(&y) {
            return None;
        }
        Some(days_from_civil(y, m as u32, d as u32))
    }

    /// Nanoseconds since midnight, and whether AM/PM was given.
    fn clock(&mut self, max_hour_len: usize) -> Option<(i64, bool)> {
        let h = self.digits();
        let (mut hour, min, mut sec);
        sec = 0;
        if self.eat(b":").is_some() {
            if h.is_empty() || h.len() > max_hour_len {
                return None;
            }
            hour = value(h);
            min = self.number(2)?;
            if self.eat(b":").is_some() {
                sec = self.number(2)?;
            }
        } else if matches!(h.len(), 4 | 6) {
            hour = value(&h[..2]);
            min = value(&h[2..4]);
            if h.len() == 6 {
                sec = value(&h[4..6]);
            }
        } else {
            return None;
        }
        let mut frac = 0;
        if matches!(self.peek(), b'.' | b',' | b':') && self.b.get(self.i + 1).is_some_and(u8::is_ascii_digit) {
            self.i += 1;
            let f = self.digits();
            let mut scale = SEC / 10;
            for c in f.iter().take(9) {
                frac += (c - b'0') as i64 * scale;
                scale /= 10;
            }
        }
        if min > 59 || sec > 60 {
            return None;
        }
        let save = self.i;
        self.blanks();
        let word = self.word();
        let meridiem = word.eq_ignore_ascii_case(b"am") || word.eq_ignore_ascii_case(b"pm");
        if meridiem {
            hour = hour % 12 + if word[0] | 32 == b'p' { 12 } else { 0 };
        } else {
            self.i = save;
        }
        Some(((hour * 3600 + min * 60 + sec) * SEC + frac, meridiem))
    }

    fn offset(&mut self) -> Option<i32> {
        self.blanks();
        let word = self.word();
        if [&b"Z"[..], b"UTC", b"GMT"].iter().any(|z| word.eq_ignore_ascii_case(z)) {
            return Some(0);
        }
        let sign = if self.eat(b"+-")? == b'-' { -1 } else { 1 };
        let d = self.digits();
        let (h, m) = match d.len() {
            4 => (value(&d[..2]), value(&d[2..])),
            1 | 2 => {
                let m = if self.eat(b":").is_some() { self.number(2)? } else { 0 };
                (value(d), m)
            }
            _ => return None,
        };
        (h <= 15 && m < 60).then_some(sign * (h * 60 + m) as i32)
    }
}

fn value(digits: &[u8]) -> i64 {
    digits.iter().fold(0i64, |v, c| v.wrapping_mul(10).wrapping_add((c - b'0') as i64))
}

pub fn parse(cell: &[u8], stamp: Stamp) -> Option<Parsed> {
    let mut s = Scan { b: cell, i: 0 };
    let order = match stamp {
        Stamp::Clock => {
            let (ns, meridiem) = s.clock(5)?;
            return (s.i == cell.len()).then_some(Parsed { ns, offset: None, has_time: true, meridiem });
        }
        Stamp::DateTime(o) | Stamp::Date(o) => o,
    };
    let mut ns = s.date(order)? * DAY;
    if s.i == cell.len() {
        return Some(Parsed { ns, offset: None, has_time: false, meridiem: false });
    }
    s.eat(b"Tt_-,");
    s.blanks();
    let (clock, meridiem) = s.clock(2)?;
    if clock > DAY {
        return None;
    }
    ns += clock;
    let mut offset = None;
    if s.i < cell.len() {
        offset = Some(s.offset()?);
        ns -= offset.unwrap_or(0) as i64 * 60 * SEC;
    }
    s.blanks();
    (s.i == cell.len()).then_some(Parsed { ns, offset, has_time: true, meridiem })
}

/// Finds the format shared by nearly all `cells` (given in file order), and the
/// UTC offset if one is written out.
pub fn detect(cells: &[&[u8]]) -> Option<(Stamp, Option<i32>)> {
    if cells.is_empty() {
        return None;
    }
    let mut best: Option<(_, Stamp, Option<i32>)> = None;
    let candidates =
        [Stamp::DateTime(Order::Dmy), Stamp::DateTime(Order::Mdy), Stamp::DateTime(Order::Ymd), Stamp::Clock];
    for (rank, stamp) in candidates.into_iter().enumerate() {
        let (mut ok, mut backwards, mut has_time, mut meridiem) = (0, 0, false, false);
        let (mut lo, mut hi, mut last) = (i64::MAX, i64::MIN, i64::MIN);
        let mut offset = None;
        for p in cells.iter().filter_map(|c| parse(c, stamp)) {
            ok += 1;
            backwards += (p.ns < last) as usize;
            last = p.ns;
            (lo, hi) = (lo.min(p.ns), hi.max(p.ns));
            has_time |= p.has_time;
            meridiem |= p.meridiem;
            offset = offset.or(p.offset);
        }
        if ok * 20 < cells.len() * 19 {
            continue;
        }
        // 03/04/2025 is ambiguous: prefer the reading that runs forward in time over the
        // shortest span, then day-first, unless AM/PM hints at a US format.
        let us = stamp == Stamp::DateTime(Order::Mdy) && meridiem;
        let score = (backwards, hi.saturating_sub(lo), if us { 0 } else { rank as u8 + 1 });
        let stamp = match stamp {
            Stamp::DateTime(o) if !has_time => Stamp::Date(o),
            s => s,
        };
        if best.as_ref().is_none_or(|(b, ..)| score < *b) {
            best = Some((score, stamp, offset));
        }
    }
    best.map(|(_, stamp, offset)| (stamp, offset))
}

/// The clock that times are shown in.
#[derive(Clone, Copy, PartialEq, Debug, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub enum Zone {
    /// Minutes ahead of UTC.
    Fixed(i32),
    /// The one of this computer, with its daylight saving time.
    Local,
}

impl Zone {
    pub const UTC: Self = Self::Fixed(0);

    /// Minutes ahead of UTC at a certain time.
    pub fn offset(self, utc_ns: i64) -> i32 {
        match self {
            Self::Fixed(minutes) => minutes,
            Self::Local => local_offset(utc_ns.div_euclid(SEC)),
        }
    }

    pub fn local(self, utc_ns: i64) -> i64 {
        utc_ns.saturating_add(self.offset(utc_ns) as i64 * 60 * SEC)
    }

    /// Of a time that a clock shows twice in autumn, this is the first.
    pub fn utc(self, local_ns: i64) -> i64 {
        let guess = |offset: i32| local_ns.saturating_sub(offset as i64 * 60 * SEC);
        let (before, after) = (self.offset(guess(0).saturating_sub(DAY)), self.offset(guess(0).saturating_add(DAY)));
        let right = [before, after].into_iter().find(|o| self.offset(guess(*o)) == *o);
        guess(right.unwrap_or(before))
    }
}

impl TryFrom<String> for Zone {
    type Error = String;

    fn try_from(s: String) -> Result<Self, String> {
        match s.trim().to_lowercase().as_str() {
            "local" => Ok(Self::Local),
            t => {
                let mut scan = Scan { b: t.as_bytes(), i: 0 };
                let offset = scan.offset().filter(|_| scan.i == t.len());
                offset.map(Self::Fixed).ok_or_else(|| format!("“{s}” is no time zone; use local, utc or +02:00"))
            }
        }
    }
}

impl From<Zone> for String {
    fn from(z: Zone) -> Self {
        match z {
            Zone::Local => "local".into(),
            Zone::UTC => "utc".into(),
            Zone::Fixed(m) => {
                format!("{}{:02}:{:02}", if m < 0 { '-' } else { '+' }, m.abs() / 60, m.abs() % 60)
            }
        }
    }
}

fn system_offset(utc: i64) -> i32 {
    use chrono::{DateTime, Local, Offset, TimeZone};
    let at = DateTime::from_timestamp(utc, 0).map(|t| t.naive_utc());
    at.map_or(0, |t| Local.offset_from_utc_datetime(&t).fix().local_minus_utc() / 60)
}

#[cfg(not(test))]
use system_offset as local_offset;
#[cfg(test)]
use tests::berlin as local_offset;

/// A length of time in nanoseconds, written like `-1h 30min`.
#[derive(Clone, Copy, PartialEq, Debug, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct Length(pub i64);

const UNITS: [(&str, i64); 7] =
    [("w", 7 * DAY), ("d", DAY), ("h", 3600 * SEC), ("min", 60 * SEC), ("s", SEC), ("ms", SEC / 1000), ("ns", 1)];

impl TryFrom<String> for Length {
    type Error = String;

    fn try_from(s: String) -> Result<Self, String> {
        let wrong = || format!("“{s}” is no length of time; write it like 90s, 1h 30min or -2d");
        let t = s.trim();
        let (sign, mut rest) = match t.strip_prefix(['-', '−']) {
            Some(rest) => (-1.0, rest),
            None => (1.0, t.strip_prefix('+').unwrap_or(t)),
        };
        let mut sum = 0.0;
        loop {
            rest = rest.trim_start();
            let number = rest.len() - rest.trim_start_matches(|c: char| c.is_ascii_digit() || c == '.').len();
            let value: f64 = rest[..number].parse().map_err(|_| wrong())?;
            rest = rest[number..].trim_start();
            let word = rest.len() - rest.trim_start_matches(|c: char| c.is_alphabetic()).len();
            let unit = match &rest[..word] {
                "m" | "minutes" | "minute" => "min",
                "sec" | "second" | "seconds" => "s",
                "hour" | "hours" => "h",
                "day" | "days" => "d",
                "week" | "weeks" => "w",
                u => u,
            };
            sum += value * UNITS.iter().find(|(u, _)| *u == unit).ok_or_else(wrong)?.1 as f64;
            rest = &rest[word..];
            if rest.trim().is_empty() {
                // A thousand years are more than any clock is off.
                return if sum < 1000.0 * 365.0 * DAY as f64 {
                    Ok(Self((sign * sum).round() as i64))
                } else {
                    Err(wrong())
                };
            }
        }
    }
}

impl From<Length> for String {
    fn from(l: Length) -> Self {
        let mut rest = l.0.unsigned_abs();
        let mut parts = Vec::new();
        for (unit, n) in UNITS.iter().filter(|(u, _)| *u != "w") {
            if rest >= *n as u64 {
                parts.push(format!("{}{unit}", rest / *n as u64));
                rest %= *n as u64;
            }
        }
        match parts.is_empty() {
            true => "0s".into(),
            false => format!("{}{}", if l.0 < 0 { "-" } else { "" }, parts.join(" ")),
        }
    }
}

/// What to do with rows whose time is before the one of the row above.
#[derive(Clone, Copy, PartialEq, Debug, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Backwards {
    Sort,
    /// The clock was set back, and time went on nevertheless.
    Continue,
}

/// A place where the clock was set back.
#[derive(Clone, Copy, PartialEq, Debug)]
pub struct Jump {
    pub row: usize,
    pub by: i64,
}

/// Whether a device that lost its time may have just begun to count again.
fn is_new_clock(ns: i64) -> bool {
    [1970, 1980, 2000].iter().any(|y| (ns - days_from_civil(*y, 1, 1) * DAY).abs() < DAY)
}

/// What suits times that jump back. They have a date if they are `dated`.
pub fn choose(ns: &[i64], dated: bool) -> Backwards {
    let starts: Vec<usize> = (1..ns.len()).filter(|i| ns[*i] < ns[i - 1]).collect();
    // Rows that arrive out of order do so often, while a clock is rarely set.
    if starts.len() * 200 > ns.len() {
        return Backwards::Sort;
    }
    // Such a log may be all from the first days of 2000, so its parts can look as if they were swapped.
    if dated && starts.iter().any(|i| is_new_clock(ns[*i])) {
        return Backwards::Continue;
    }
    let ends = starts.iter().copied().chain([ns.len()]);
    let mut parts: Vec<(i64, i64)> =
        std::iter::once(0).chain(starts.iter().copied()).zip(ends).map(|(a, b)| (ns[a], ns[b - 1])).collect();
    parts.sort_unstable();
    let sampled: i128 = parts.iter().map(|p| (p.1 - p.0) as i128).sum();
    // A log that starts over at the top of the file, or files that were joined in the wrong order.
    let apart = parts.windows(2).all(|p| p[0].1 <= p[1].0 && (p[1].0 as i128 - p[0].1 as i128) <= sampled * 10);
    if apart { Backwards::Sort } else { Backwards::Continue }
}

/// Lets time go on where the clock was set back, until it reaches the time of before. `step` is the usual distance.
pub fn go_on(ns: &mut [i64], step: i64) -> Vec<Jump> {
    let mut jumps = Vec::new();
    let (mut ahead, mut last) = (0i64, i64::MIN);
    for (row, t) in ns.iter_mut().enumerate() {
        if *t >= last {
            ahead = 0;
        }
        let mut now = t.saturating_add(ahead);
        if now < last {
            let next = last.saturating_add(step);
            jumps.push(Jump { row, by: next.saturating_sub(now) });
            ahead = next.saturating_sub(*t);
            now = next;
        }
        (*t, last) = (now, now);
    }
    jumps
}

/// Reads a point in time as a person types it. One without a date is on the day of `near`; both are local.
pub fn read(text: &str, near: i64, dated: bool, zone: Zone) -> Option<i64> {
    let cell = text.trim().as_bytes();
    if let Some(p) = parse(cell, Stamp::Clock) {
        return Some(if dated { zone.utc(near.div_euclid(DAY) * DAY + p.ns) } else { p.ns });
    }
    let p = [Order::Dmy, Order::Mdy].into_iter().find_map(|o| parse(cell, Stamp::DateTime(o))).filter(|_| dated)?;
    Some(if p.offset.is_some() { p.ns } else { zone.utc(p.ns) })
}

/// Splits local nanoseconds into date and time-of-day fields.
pub struct Fields {
    pub year: i64,
    pub month: u32,
    pub day: u32,
    pub hour: i64,
    pub min: i64,
    pub sec: i64,
    pub ns: i64,
}

pub fn fields(local_ns: i64) -> Fields {
    let (year, month, day) = civil_from_days(local_ns.div_euclid(DAY));
    let t = local_ns.rem_euclid(DAY);
    let s = t / SEC;
    Fields { year, month, day, hour: s / 3600, min: s / 60 % 60, sec: s % 60, ns: t % SEC }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ns(cell: &str, stamp: Stamp) -> Option<i64> {
        parse(cell.as_bytes(), stamp).map(|p| p.ns)
    }

    #[test]
    fn civil_round_trip() {
        for d in (-150_000..150_000).step_by(37) {
            let (y, m, day) = civil_from_days(d);
            assert_eq!(days_from_civil(y, m, day), d);
        }
        assert_eq!(days_from_civil(2000, 3, 1), 11_017);
    }

    #[test]
    fn many_spellings_of_one_instant() {
        let want = Some((days_from_civil(2025, 2, 12) * 86_400 + 38_514) * SEC);
        let any = Stamp::DateTime(Order::Dmy);
        for s in [
            "2025-02-12T10:41:54Z",
            "2025-02-12 10:41:54",
            "2025-02-12T12:41:54+02:00",
            "2025-02-12 05:11:54-0530",
            "2025/02/12 10:41:54.000",
            "20250212T104154",
            "20250212104154",
            "12.02.2025 10:41:54",
            "12/02/25 10:41:54",
            "12 Feb 2025 10:41:54",
            "Feb 12, 2025 10:41:54 AM",
            "2025-02-12 10:41:54 UTC",
        ] {
            assert_eq!(ns(s, any), want, "{s}");
        }
        assert_eq!(ns("02/12/2025 10:41:54 am", Stamp::DateTime(Order::Mdy)), want);
        assert_eq!(ns("2025-02-12 10:41:54,250", any), want.map(|w| w + SEC / 4));
    }

    /// Where the tests take place.
    pub fn berlin(utc: i64) -> i32 {
        let (year, ..) = civil_from_days(utc.div_euclid(86_400));
        let change = |month: u32| {
            let last = days_from_civil(year, month, 31);
            (last - (last + 4).rem_euclid(7)) * 86_400 + 3600
        };
        if (change(3)..change(10)).contains(&utc) { 120 } else { 60 }
    }

    #[test]
    fn the_system_knows_its_zone() {
        assert!(system_offset(1_750_000_000).abs() <= 14 * 60);
    }

    fn at(text: &str) -> i64 {
        ns(text, Stamp::DateTime(Order::Dmy)).unwrap()
    }

    #[test]
    fn local_time_knows_summer() {
        let (winter, summer) = (at("2025-01-10 12:00:00"), at("2025-07-10 12:00:00"));
        assert_eq!((Zone::Local.offset(winter), Zone::Local.offset(summer)), (60, 120));
        for t in ["2025-03-30 01:59:00", "2025-03-30 03:01:00", "2025-10-26 01:59:00", "2025-10-26 03:01:00"] {
            assert_eq!(Zone::Local.local(Zone::Local.utc(at(t))), at(t), "{t}");
        }
        // This one came twice.
        assert_eq!(Zone::Local.utc(at("2025-10-26 02:30:00")), at("2025-10-26 00:30:00"));
        // And this one never.
        assert_eq!(Zone::Local.local(Zone::Local.utc(at("2025-03-30 02:30:00"))), at("2025-03-30 03:30:00"));
    }

    #[test]
    fn zones_and_lengths_are_written_as_read() {
        for z in ["local", "utc", "+02:00", "-05:30"] {
            assert_eq!(String::from(Zone::try_from(z.to_owned()).unwrap()), z);
        }
        assert!(Zone::try_from("Berlin".to_owned()).is_err());
        for (text, ns, back) in [
            ("-1h", -3600 * SEC, "-1h"),
            ("+90 s", 90 * SEC, "1min 30s"),
            ("1h 30min", 5400 * SEC, "1h 30min"),
            ("2w", 14 * DAY, "14d"),
            ("0.5s", SEC / 2, "500ms"),
            ("0s", 0, "0s"),
        ] {
            let l = Length::try_from(text.to_owned()).unwrap();
            assert_eq!((l.0, String::from(l).as_str()), (ns, back), "{text}");
        }
        for wrong in ["", "5", "h", "1 year", "1h 5", "99999999d"] {
            assert!(Length::try_from(wrong.to_owned()).is_err(), "{wrong}");
        }
    }

    #[test]
    fn a_clock_that_was_set_back() {
        let choose = |ns: &[i64]| choose(ns, false);
        let sec = |v: &[i64]| v.iter().map(|s| s * SEC).collect::<Vec<_>>();
        // It runs an hour ahead, is corrected, and later catches up.
        let mut ns: Vec<i64> = (0..1000).map(|i| if i < 500 { 3600 + i } else { i } * SEC).collect();
        ns.extend(sec(&[9000, 9001]));
        assert_eq!(choose(&ns), Backwards::Continue);
        let jumps = go_on(&mut ns, SEC);
        assert_eq!(jumps, [Jump { row: 500, by: 3600 * SEC }]);
        assert_eq!(ns[498..503], sec(&[4098, 4099, 4100, 4101, 4102]));
        assert_eq!(ns[1000..], sec(&[9000, 9001]));
        // A log that starts over at the top of the file once it is full.
        let ring: Vec<i64> = (0..1000).map(|i| if i < 300 { 2000 + i } else { 1000 + i } * SEC).collect();
        assert_eq!(choose(&ring), Backwards::Sort);
        // A device that lost its time wakes up in 2000.
        let lost: Vec<i64> = (0..1000).map(|i| if i < 300 { 800_000_000 + i } else { i } * SEC).collect();
        assert_eq!(choose(&lost), Backwards::Continue);
        assert_eq!(choose(&sec(&[5, 1, 3])), Backwards::Sort);
        // It does so again, before the clock was ever set.
        let day = days_from_civil(2000, 1, 1) * DAY;
        let again: Vec<i64> = (0..1000).map(|i| day + if i < 100 { 3 * DAY + i * SEC } else { i * 60 * SEC }).collect();
        assert_eq!(super::choose(&again, true), Backwards::Continue);
        assert_eq!(super::choose(&again.iter().map(|t| t + 90 * DAY).collect::<Vec<_>>(), true), Backwards::Sort);
    }

    #[test]
    fn reads_what_people_type() {
        let near = at("2025-06-14 17:00:00");
        let read = |t: &str| read(t, near, true, Zone::Fixed(120));
        for t in ["2025-06-14 18:30", "14.06.2025 18:30:00", "18:30", "6:30 pm", "2025-06-14T16:30Z"] {
            assert_eq!(read(t), Some(at("2025-06-14 16:30:00")), "{t}");
        }
        assert_eq!(read("2025-06-15"), Some(at("2025-06-14 22:00:00")));
        assert_eq!((read("soon"), read("")), (None, None));
        assert_eq!(super::read("1:30:00", 0, false, Zone::UTC), Some(5400 * SEC));
    }

    #[test]
    fn rejects_non_dates() {
        for s in ["12.50", "1.2.3", "hello", "2025-13-01", "2025-02-30", "31.02.2025", "", "-", "12"] {
            assert_eq!(ns(s, Stamp::DateTime(Order::Dmy)), None, "{s}");
        }
        assert_eq!(ns("12.50", Stamp::Clock), None);
    }

    #[test]
    fn detects_day_month_order() {
        let d = |c: &[&str]| detect(&c.iter().map(|s| s.as_bytes()).collect::<Vec<_>>()).unwrap().0;
        assert_eq!(d(&["13/02/2025", "14/02/2025"]), Stamp::Date(Order::Dmy));
        assert_eq!(d(&["02/13/2025", "02/14/2025"]), Stamp::Date(Order::Mdy));
        // Only the month-first reading is one day apart.
        assert_eq!(d(&["02/03/2025 10:00", "02/04/2025 10:00"]), Stamp::DateTime(Order::Mdy));
        assert_eq!(d(&["02.03.2025 10:00", "02.03.2025 10:01"]), Stamp::DateTime(Order::Dmy));
        assert_eq!(d(&["1:02 PM", "1:03 PM"]), Stamp::Clock);
    }
}
