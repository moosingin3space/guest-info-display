//! The arithmetic and wording of a `countdown` node, kept free of Freya types
//! so midnight can be tested without waiting for it.

use chrono::{DateTime, NaiveDate, NaiveDateTime, TimeDelta, TimeZone};

/// `2027-01-01`, `2027-01-01 00:00` or `2027-01-01 00:00:00`, with a space or
/// a `T` between the two halves. A bare date means the midnight it starts at.
pub fn parse_target(raw: &str) -> Option<NaiveDateTime> {
    let raw = raw.trim();
    if let Ok(date) = NaiveDate::parse_from_str(raw, "%Y-%m-%d") {
        return date.and_hms_opt(0, 0, 0);
    }
    [
        "%Y-%m-%d %H:%M",
        "%Y-%m-%d %H:%M:%S",
        "%Y-%m-%dT%H:%M",
        "%Y-%m-%dT%H:%M:%S",
    ]
    .iter()
    .find_map(|format| NaiveDateTime::parse_from_str(raw, format).ok())
}

/// How long before its moment a countdown starts keeping the screen awake.
/// The whole evening, because an inhibit only prevents blanking: it cannot
/// bring back a screen that went dark an hour earlier.
const AWAKE_BEFORE: TimeDelta = TimeDelta::hours(6);
/// And how long after, so `done` gets seen.
const AWAKE_AFTER: TimeDelta = TimeDelta::minutes(10);

/// Whether a countdown to `target` should keep the screen from blanking.
pub fn keeps_awake<Tz: TimeZone>(target: NaiveDateTime, now: &DateTime<Tz>) -> bool {
    resolve(target, &now.timezone()).is_some_and(|target| {
        let left = target.signed_duration_since(now);
        -AWAKE_AFTER < left && left <= AWAKE_BEFORE
    })
}

/// The moment the wall clock in `zone` reads `target`.
///
/// Clocks going forward can skip it altogether; the hour after it is then the
/// same moment, as the clock would have read without the change.
pub fn resolve<Tz: TimeZone>(target: NaiveDateTime, zone: &Tz) -> Option<DateTime<Tz>> {
    zone.from_local_datetime(&target).earliest().or_else(|| {
        zone.from_local_datetime(&(target + TimeDelta::hours(1)))
            .earliest()
    })
}

/// Whole seconds from `now` until the wall clock in `now`'s timezone reads
/// `target`, or `None` once it has.
///
/// Rounded up, so "1" stays up for the whole of the last second and the
/// countdown ends on the target rather than a second before it.
pub fn remaining<Tz: TimeZone>(target: NaiveDateTime, now: &DateTime<Tz>) -> Option<i64> {
    let left = resolve(target, &now.timezone())?.signed_duration_since(now);
    if left <= TimeDelta::zero() {
        return None;
    }
    Some(left.num_seconds() + i64::from(left.subsec_nanos() > 0))
}

/// Only the units still in play: `2d 05:03:09`, `5:03:09`, `3:09`, then a bare
/// `9` through the last minute, which is the part a room shouts out loud.
pub fn describe(seconds: i64) -> String {
    let (d, h, m, s) = (
        seconds / 86_400,
        seconds / 3_600 % 24,
        seconds / 60 % 60,
        seconds % 60,
    );
    if d > 0 {
        format!("{d}d {h:02}:{m:02}:{s:02}")
    } else if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else if m > 0 {
        format!("{m}:{s:02}")
    } else {
        s.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::FixedOffset;

    fn left(now: &str) -> Option<i64> {
        let now: DateTime<FixedOffset> = now.parse().expect("test time");
        remaining(parse_target("2027-01-01").expect("target"), &now)
    }

    #[test]
    fn targets_parse_with_or_without_a_time() {
        let midnight = parse_target("2027-01-01");
        assert!(midnight.is_some());
        for same in [
            "2027-01-01 00:00",
            "2027-01-01 00:00:00",
            "2027-01-01T00:00",
            "2027-01-01T00:00:00",
        ] {
            assert_eq!(parse_target(same), midnight, "{same}");
        }
        for bad in [
            "",
            "midnight",
            "2027-02-30",
            "2027-01-01 25:00",
            "01/01/2027",
        ] {
            assert_eq!(parse_target(bad), None, "{bad}");
        }
    }

    #[test]
    fn ends_exactly_on_the_target_in_local_time() {
        assert_eq!(left("2026-12-31T23:59:50-08:00"), Some(10));
        // A tick lands just after its second begins, and still reads as it.
        assert_eq!(left("2026-12-31T23:59:50.004-08:00"), Some(10));
        assert_eq!(left("2026-12-31T23:59:59.999-08:00"), Some(1));
        assert_eq!(left("2027-01-01T00:00:00-08:00"), None);
        assert_eq!(left("2027-01-01T03:00:00-08:00"), None);
    }

    #[test]
    fn the_screen_stays_awake_for_the_evening_and_a_little_after() {
        let awake = |now: &str| {
            let now: DateTime<FixedOffset> = now.parse().expect("test time");
            keeps_awake(parse_target("2027-01-01").expect("target"), &now)
        };
        assert!(!awake("2026-12-31T17:59:59-08:00"));
        assert!(awake("2026-12-31T18:00:00-08:00"));
        assert!(awake("2027-01-01T00:09:59-08:00"));
        assert!(!awake("2027-01-01T00:10:00-08:00"));
    }

    #[test]
    fn units_drop_away_as_they_run_out() {
        assert_eq!(describe(2 * 86_400 + 5 * 3_600 + 3 * 60 + 9), "2d 05:03:09");
        assert_eq!(describe(86_400), "1d 00:00:00");
        assert_eq!(describe(86_399), "23:59:59");
        assert_eq!(describe(3_600), "1:00:00");
        assert_eq!(describe(3_599), "59:59");
        assert_eq!(describe(60), "1:00");
        assert_eq!(describe(59), "59");
        assert_eq!(describe(1), "1");
    }
}
