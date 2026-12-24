//! The time zone that times are shown in.

use crate::time::{DAY, Order, SEC, Stamp, offset, parse};
use serde::{Deserialize, Serialize};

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
            t => offset(t).map(Self::Fixed).ok_or_else(|| format!("“{s}” is no time zone; use local, utc or +02:00")),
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

/// Reads a point in time as a person types it. One without a date is on the day of `near`; both are local.
pub fn read(text: &str, near: i64, dated: bool, zone: Zone) -> Option<i64> {
    let cell = text.trim().as_bytes();
    if let Some(p) = parse(cell, Stamp::Clock) {
        return Some(if dated { zone.utc(near.div_euclid(DAY) * DAY + p.ns) } else { p.ns });
    }
    let p = [Order::Dmy, Order::Mdy].into_iter().find_map(|o| parse(cell, Stamp::DateTime(o))).filter(|_| dated)?;
    Some(if p.offset.is_some() { p.ns } else { zone.utc(p.ns) })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::time::{civil_from_days, days_from_civil};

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
        parse(text.as_bytes(), Stamp::DateTime(Order::Dmy)).unwrap().ns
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
    fn zones_are_written_as_read() {
        for z in ["local", "utc", "+02:00", "-05:30"] {
            assert_eq!(String::from(Zone::try_from(z.to_owned()).unwrap()), z);
        }
        assert!(Zone::try_from("Berlin".to_owned()).is_err());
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
}
