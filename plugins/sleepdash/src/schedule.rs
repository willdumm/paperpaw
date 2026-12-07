//! When the device is to wake next to fetch the picture again, from the two
//! settings the reader writes: `every`, an interval, and `at`, times of day.
//! The format is the one of the CrossPoint fork's `WakeSchedule.h`, so that
//! one `config.json` means the same on both firmwares:
//!
//! - `every`: `"4h"`, `"90m"`, `"1h30m"`, or bare minutes (`"240"`);
//! - `at`: local times of day, comma-separated: `"06:00"` or `"6:00, 18:30"`;
//! - `at` wins where it reads and the clock is set (and its time zone known),
//!   otherwise `every` applies;
//! - empty, `off` or `0` turns a field off;
//! - the result is kept within [`MIN_WAKE_S`] and [`MAX_WAKE_S`], so that a
//!   typo cannot drain the battery.
//!
//! The time zone is the device's offset now (`Snapshot::utc_offset_minutes`):
//! across a change of summer time the first wake after it is an hour off.

/// The shortest wait between two wakes (s).
pub const MIN_WAKE_S: u32 = 15 * 60;
/// The longest wait between two wakes (s).
pub const MAX_WAKE_S: u32 = 7 * 24 * 3600;
/// How many times of day `at` keeps; more are checked, not kept.
pub const MAX_TIMES: usize = 8;
/// A clock before this (2025-01-01, Unix seconds) was never set.
pub const CLOCK_SET_AFTER: i64 = 1_735_689_600;

const DAY_S: i64 = 24 * 3600;

/// Whether a field is turned off: empty, `off` or `0`.
fn is_off(field: &str) -> bool {
    matches!(field.trim(), "" | "off" | "0")
}

/// The interval of `every` in seconds; `None` where it is off or does not
/// read. Longer than [`MAX_WAKE_S`] is [`MAX_WAKE_S`].
#[must_use]
pub fn interval(every: &str) -> Option<u32> {
    if is_off(every) {
        return None;
    }
    let mut rest = every.trim().as_bytes();
    let mut total: u64 = 0;
    let mut any = false;
    while let Some(&first) = rest.first() {
        if !first.is_ascii_digit() {
            return None;
        }
        let mut n: u64 = 0;
        while let Some(&digit) = rest.first().filter(|b| b.is_ascii_digit()) {
            n = n * 10 + u64::from(digit - b'0');
            if n > u64::from(MAX_WAKE_S) {
                return None;
            }
            rest = &rest[1..];
        }
        rest = rest.trim_ascii_start();
        match rest.first() {
            Some(b'h' | b'H') => {
                total += n * 3600;
                rest = &rest[1..];
            }
            Some(b'm' | b'M') => {
                total += n * 60;
                rest = &rest[1..];
            }
            // A bare number is minutes, and only alone.
            None if !any => total += n * 60,
            _ => return None,
        }
        any = true;
        rest = rest.trim_ascii_start();
    }
    if total == 0 {
        return None;
    }
    Some(u32::try_from(total.min(u64::from(MAX_WAKE_S))).unwrap_or(MAX_WAKE_S))
}

/// The times of day of `at`, in minutes after midnight.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Times {
    minutes: [u16; MAX_TIMES],
    count: usize,
}

impl Times {
    /// The times, in the order written.
    #[must_use]
    pub fn minutes(&self) -> &[u16] {
        &self.minutes[..self.count]
    }
}

/// The times of `at`; `None` where it is off or any of them does not read.
#[must_use]
pub fn times(at: &str) -> Option<Times> {
    if is_off(at) {
        return None;
    }
    let mut kept = Times {
        minutes: [0; MAX_TIMES],
        count: 0,
    };
    let mut rest = at.trim().as_bytes();
    while !rest.is_empty() {
        let (hours, after) = digits(rest);
        if !(1..=2).contains(&hours.1) || after.first() != Some(&b':') {
            return None;
        }
        let (minutes, after) = digits(&after[1..]);
        if minutes.1 != 2 || hours.0 > 23 || minutes.0 > 59 {
            return None;
        }
        if kept.count < MAX_TIMES {
            kept.minutes[kept.count] = hours.0 * 60 + minutes.0;
            kept.count += 1;
        }
        rest = after.trim_ascii_start();
        match rest.split_first() {
            Some((b',', after)) => rest = after.trim_ascii_start(),
            Some(_) => return None,
            None => {}
        }
    }
    (kept.count > 0).then_some(kept)
}

/// Up to two digits at the start of `text`: their value and how many there
/// were, and what follows.
fn digits(text: &[u8]) -> ((u16, usize), &[u8]) {
    let mut value = 0;
    let mut count = 0;
    let mut rest = text;
    while count < 2
        && let Some(&digit) = rest.first().filter(|b| b.is_ascii_digit())
    {
        value = value * 10 + u16::from(digit - b'0');
        count += 1;
        rest = &rest[1..];
    }
    ((value, count), rest)
}

/// Seconds from `now` (Unix seconds) to the next of `times` in the zone
/// `utc_offset_minutes` east of UTC, a minute ahead at least: a wake that
/// comes a few seconds early does not wait for the same time again.
#[must_use]
pub fn until_next(now: i64, utc_offset_minutes: i16, times: &Times) -> u32 {
    let local = now + i64::from(utc_offset_minutes) * 60;
    let midnight = local.div_euclid(DAY_S) * DAY_S;
    let next = times
        .minutes()
        .iter()
        .map(|&minutes| {
            let today = midnight + i64::from(minutes) * 60 - local;
            if today >= 60 { today } else { today + DAY_S }
        })
        .min()
        .unwrap_or(0);
    u32::try_from(next).unwrap_or(0)
}

/// Kept within [`MIN_WAKE_S`] and [`MAX_WAKE_S`].
fn clamp(seconds: u32) -> u32 {
    seconds.clamp(MIN_WAKE_S, MAX_WAKE_S)
}

/// Seconds until the next wake for the settings `every` and `at`, at `now`
/// (Unix seconds, if the clock is known) in the zone `utc_offset_minutes`
/// (if known); `None`: no wake.
#[must_use]
pub fn next_wake(
    every: &str,
    at: &str,
    now: Option<i64>,
    utc_offset_minutes: Option<i16>,
) -> Option<u32> {
    if let (Some(times), Some(now), Some(offset)) = (times(at), now, utc_offset_minutes)
        && now >= CLOCK_SET_AFTER
    {
        return Some(clamp(until_next(now, offset, &times)));
    }
    interval(every).map(clamp)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 2026-12-07 05:00:00 UTC.
    const NOW: i64 = 1_796_619_600;

    #[test]
    fn intervals_read_as_crosspoint_reads_them() {
        assert_eq!(interval("4h"), Some(4 * 3600));
        assert_eq!(interval("90m"), Some(90 * 60));
        assert_eq!(interval("1h30m"), Some(90 * 60));
        assert_eq!(interval("1H 30M"), Some(90 * 60));
        assert_eq!(interval(" 240 "), Some(240 * 60));
        assert_eq!(interval("999h"), Some(MAX_WAKE_S));
    }

    #[test]
    fn intervals_that_do_not_read_are_none() {
        for field in [
            "",
            "off",
            "0",
            " 0 ",
            "0h",
            "4x",
            "h",
            "1h30",
            "-4h",
            "4.5h",
            "99999999m",
        ] {
            assert_eq!(interval(field), None, "{field:?}");
        }
    }

    #[test]
    fn times_of_day_read_as_crosspoint_reads_them() {
        assert_eq!(times("06:00").unwrap().minutes(), &[360]);
        assert_eq!(times("6:00, 18:30").unwrap().minutes(), &[360, 1110]);
        assert_eq!(times("06:00,").unwrap().minutes(), &[360]);
        let many = times("1:00,2:00,3:00,4:00,5:00,6:00,7:00,8:00,9:00").unwrap();
        assert_eq!(many.minutes().len(), MAX_TIMES);
        for field in [
            "",
            "off",
            "0",
            "6",
            "6:0",
            "24:00",
            "6:60",
            "123:00",
            "6:00 7:00",
            "6:00;7:00",
            "9:00,x",
        ] {
            assert_eq!(times(field), None, "{field:?}");
        }
    }

    #[test]
    fn the_next_time_of_day_is_today_or_tomorrow() {
        let six_and_half_past_six = times("06:00, 18:30").unwrap();
        // 05:00 UTC: 06:00 is an hour away in UTC.
        assert_eq!(until_next(NOW, 0, &six_and_half_past_six), 3600);
        // UTC-8: 21:00 local, the next is 06:00 tomorrow.
        assert_eq!(until_next(NOW, -480, &six_and_half_past_six), 9 * 3600);
        // UTC+1: 06:00 local now, so not again until 18:30.
        assert_eq!(
            until_next(NOW, 60, &six_and_half_past_six),
            12 * 3600 + 1800
        );
        // Less than a minute early is the same time: the next one.
        assert_eq!(
            until_next(NOW - 30, 60, &times("06:00").unwrap()),
            24 * 3600 + 30
        );
    }

    #[test]
    fn at_wins_where_the_clock_and_zone_are_known() {
        assert_eq!(next_wake("4h", "06:00", Some(NOW), Some(0)), Some(3600));
        // No clock, a clock never set or no zone: every.
        assert_eq!(next_wake("4h", "06:00", None, Some(0)), Some(4 * 3600));
        assert_eq!(
            next_wake("4h", "06:00", Some(1000), Some(0)),
            Some(4 * 3600)
        );
        assert_eq!(next_wake("4h", "06:00", Some(NOW), None), Some(4 * 3600));
        // `at` that does not read: every.
        assert_eq!(next_wake("4h", "6", Some(NOW), Some(0)), Some(4 * 3600));
    }

    #[test]
    fn the_wake_is_clamped_and_both_off_is_none() {
        assert_eq!(next_wake("5m", "", Some(NOW), Some(0)), Some(MIN_WAKE_S));
        assert_eq!(
            next_wake("off", "05:05", Some(NOW), Some(0)),
            Some(MIN_WAKE_S)
        );
        assert_eq!(next_wake("off", "", Some(NOW), Some(0)), None);
        assert_eq!(next_wake("0", "off", None, None), None);
    }
}
