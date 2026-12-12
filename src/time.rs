//! Timestamp handling without `chrono`: parse RFC3339 (UTC `…Z`) by hand and
//! convert to the system-local date via `libc::localtime_r`.

use std::cell::RefCell;

use rustc_hash::FxHashMap;

/// Days from the civil date to the Unix epoch (Howard Hinnant's algorithm).
pub const fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}

pub fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// Seconds east of UTC at `secs`. `localtime_r` takes a process-wide lock and
/// rereads `TZ` on every call, which made it the main source of contention
/// across scan threads. Zone offsets are whole quarter hours and change on
/// quarter hours, so each thread asks once per quarter hour it sees.
fn utc_offset(secs: i64) -> i64 {
    thread_local! {
        static OFFSETS: RefCell<FxHashMap<i64, i64>> = RefCell::new(FxHashMap::default());
    }
    let quarter = secs.div_euclid(900);
    OFFSETS.with(|o| {
        *o.borrow_mut().entry(quarter).or_insert_with(|| {
            let t = (quarter * 900) as libc::time_t;
            let mut tmv: libc::tm = unsafe { std::mem::zeroed() };
            let res = unsafe { libc::localtime_r(&t, &mut tmv) };
            if res.is_null() {
                0
            } else {
                tmv.tm_gmtoff as i64
            }
        })
    })
}

/// A local calendar date, YYYY-MM-DD, so byte order is date order. Inline
/// rather than a `String`: every usage row carries one.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub struct Day([u8; 10]);

impl Day {
    pub fn parse(s: &str) -> Option<Day> {
        let shaped = s.len() == 10
            && s.bytes().enumerate().all(|(i, b)| match i {
                4 | 7 => b == b'-',
                _ => b.is_ascii_digit(),
            });
        if !shaped {
            return None;
        }
        let day = Day(s.as_bytes().try_into().unwrap());
        // Civil conversion normalizes overflow (e.g. April 31 becomes May 1).
        (Day::from_number(day.number()) == day).then_some(day)
    }

    pub fn month(&self) -> &str {
        &self.as_str()[..7]
    }

    pub fn as_str(&self) -> &str {
        std::str::from_utf8(&self.0).unwrap()
    }

    /// Days since the Unix epoch.
    pub fn number(&self) -> i64 {
        let n = |r: std::ops::Range<usize>| self.as_str()[r].parse::<i64>().unwrap();
        days_from_civil(n(0..4), n(5..7), n(8..10))
    }

    fn from_number(days: i64) -> Day {
        let (y, m, d) = civil_from_days(days);
        let mut b = [b'-'; 10];
        for (at, width, mut v) in [(0, 4, y as u32), (5, 2, m), (8, 2, d)] {
            for k in (at..at + width).rev() {
                b[k] = b'0' + (v % 10) as u8;
                v /= 10;
            }
        }
        Day(b)
    }
}

pub fn parse_ts(ts: &str) -> Option<(i64, Day)> {
    utc_ms(ts).map(|ms| (ms, local_day(ms)))
}

/// Unix milliseconds of an RFC3339 UTC timestamp.
pub fn utc_ms(ts: &str) -> Option<i64> {
    let b = ts.as_bytes();
    if b.len() < 19 {
        return None;
    }
    let n = |s: usize, e: usize| ts.get(s..e).and_then(|x| x.parse::<i64>().ok());
    let (y, mo, d) = (n(0, 4)?, n(5, 7)?, n(8, 10)?);
    let (h, mi, s) = (n(11, 13)?, n(14, 16)?, n(17, 19)?);

    let mut frac = 0i64;
    if b.get(19) == Some(&b'.') {
        for k in 20..23 {
            let digit = b
                .get(k)
                .filter(|c| c.is_ascii_digit())
                .map_or(0, |c| (c - b'0') as i64);
            frac = frac * 10 + digit;
        }
    }

    Some((days_from_civil(y, mo, d) * 86400 + h * 3600 + mi * 60 + s) * 1000 + frac)
}

/// The system-local calendar date of a Unix-epoch millisecond instant.
pub fn local_day(ms: i64) -> Day {
    let secs = ms.div_euclid(1000);
    Day::from_number((secs + utc_offset(secs)).div_euclid(86400))
}

pub fn iso_from_ms(ms: i64) -> String {
    let secs = ms.div_euclid(1000);
    let millis = ms.rem_euclid(1000);
    let days = secs.div_euclid(86400);
    let rem = secs.rem_euclid(86400);
    let (y, m, d) = civil_from_days(days);
    let (h, mi, s) = (rem / 3600, (rem % 3600) / 60, rem % 60);
    format!("{y:04}-{m:02}-{d:02}T{h:02}:{mi:02}:{s:02}.{millis:03}Z")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn calendar_dates_respect_month_lengths_and_century_leap_years() {
        assert!(Day::parse("2000-02-29").is_some());
        for date in [
            "1900-02-29",
            "2026-00-01",
            "2026-13-01",
            "2026-01-00",
            "2026-01-32",
        ] {
            assert!(Day::parse(date).is_none(), "{date}");
        }
    }

    #[test]
    fn fraction_digits_become_milliseconds() {
        // The ms value drives the auto-review cutover, session ordering and
        // the Codex replay-burst gap; a wrong scale shifts all three.
        let base = parse_ts("2026-01-01T00:00:00Z").unwrap().0;
        assert_eq!(parse_ts("2026-01-01T00:00:00.5Z").unwrap().0 - base, 500);
        assert_eq!(
            parse_ts("2026-01-01T00:00:00.123456Z").unwrap().0 - base,
            123
        );
        assert_eq!(parse_ts("2026-01-01T00:00:00.000Z").unwrap().0 - base, 0);
    }

    #[test]
    fn cached_offsets_give_localtime_dates() {
        // Every 7 minutes over a year, so DST changes in the test's zone and
        // quarter-hour cache boundaries are both crossed.
        let start = 1_767_225_600; // 2026-01-01T00:00:00Z
        for secs in (start..start + 366 * 86_400).step_by(420) {
            let t = secs as libc::time_t;
            let mut tm: libc::tm = unsafe { std::mem::zeroed() };
            assert!(!unsafe { libc::localtime_r(&t, &mut tm) }.is_null());
            let want = format!(
                "{:04}-{:02}-{:02}",
                tm.tm_year + 1900,
                tm.tm_mon + 1,
                tm.tm_mday
            );
            assert_eq!(local_day(secs * 1000).as_str(), want, "{secs}");
        }
    }

    #[test]
    fn iso_round_trips() {
        let ms = 1_785_369_600_123; // 2026-07-30T00:00:00.123Z
        assert_eq!(iso_from_ms(ms), "2026-07-30T00:00:00.123Z");
        assert_eq!(parse_ts(&iso_from_ms(ms)).unwrap().0, ms);
    }
}
