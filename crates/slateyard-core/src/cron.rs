//! Standard 5-field cron expressions evaluated in a time zone.
//!
//! An expression has five whitespace-separated fields: `minute hour day-of-month month
//! day-of-week`. Each field is a comma-separated list of `*`, `*/n`, `a`, `a-b`, `a-b/n`, or
//! `a/n` (short for `a-max/n`). Day-of-week `0` and `7` both mean Sunday. As in Vixie cron,
//! when both day-of-month and day-of-week are restricted (neither starts with `*`), a day
//! matches if either field matches; otherwise both must match.
//!
//! Times are civil times in the schedule's time zone. A local time that does not exist
//! (skipped by a daylight saving jump forward) never fires, and a local time that occurs
//! twice (repeated by a jump back) fires once, at its first occurrence.

use jiff::Timestamp;
use jiff::civil::{Date, DateTime};
use jiff::tz::{AmbiguousOffset, TimeZone};

use crate::error::{CoreError, CoreResult};

/// Time zone used when a schedule names none.
pub const DEFAULT_TIMEZONE: &str = "UTC";

/// Years searched before giving up on finding a matching time. Rare but valid patterns
/// need decades: February 29 on a Sunday follows 2032 only in 2060.
const MAX_SEARCH_YEARS: u32 = 40;

/// Days searched before giving up on finding a matching time, so an expression that can
/// never match fails cleanly instead of looping.
const MAX_SEARCH_DAYS: u32 = MAX_SEARCH_YEARS * 366;

/// Resolve a schedule time zone: `UTC`, `local` (the system zone), or an IANA name.
///
/// # Errors
/// Returns [`CoreError::InvalidInput`] for an unknown time zone.
pub fn parse_timezone(name: &str) -> CoreResult<TimeZone> {
    match name {
        "" | "UTC" | "utc" => Ok(TimeZone::UTC),
        "local" => Ok(TimeZone::system()),
        other => TimeZone::get(other)
            .map_err(|error| CoreError::invalid(format!("unknown time zone `{other}`: {error}"))),
    }
}

/// A parsed cron expression bound to a time zone.
#[derive(Debug, Clone)]
pub struct CronSchedule {
    minutes: u64,
    hours: u64,
    days_of_month: u64,
    months: u64,
    days_of_week: u64,
    dom_star: bool,
    dow_star: bool,
    tz: TimeZone,
}

/// Inclusive bounds and name of one cron field.
struct Field {
    name: &'static str,
    min: u8,
    max: u8,
}

const MINUTE: Field = Field {
    name: "minute",
    min: 0,
    max: 59,
};
const HOUR: Field = Field {
    name: "hour",
    min: 0,
    max: 23,
};
const DAY_OF_MONTH: Field = Field {
    name: "day-of-month",
    min: 1,
    max: 31,
};
const MONTH: Field = Field {
    name: "month",
    min: 1,
    max: 12,
};
const DAY_OF_WEEK: Field = Field {
    name: "day-of-week",
    min: 0,
    max: 7,
};

/// Whether `bit` is set in `mask`.
fn has(mask: u64, bit: u8) -> bool {
    1_u64
        .checked_shl(u32::from(bit))
        .is_some_and(|flag| mask & flag != 0)
}

/// `mask` with `bit` set.
fn with(mask: u64, bit: u8) -> u64 {
    1_u64
        .checked_shl(u32::from(bit))
        .map_or(mask, |flag| mask | flag)
}

/// Set bits of `mask` within `min..=max`, ascending.
fn bits(mask: u64, min: u8, max: u8) -> impl DoubleEndedIterator<Item = u8> + Clone {
    (min..=max).filter(move |bit| has(mask, *bit))
}

fn parse_number(field: &Field, text: &str) -> CoreResult<u8> {
    let value: u8 = text.parse().map_err(|_| {
        CoreError::invalid(format!(
            "cron {} value `{text}` is not a number",
            field.name
        ))
    })?;
    if value < field.min || value > field.max {
        return Err(CoreError::invalid(format!(
            "cron {} value {value} is outside {}-{}",
            field.name, field.min, field.max
        )));
    }
    Ok(value)
}

/// Parse one field into a bit mask.
fn parse_field(field: &Field, text: &str) -> CoreResult<u64> {
    let mut mask = 0_u64;
    for part in text.split(',') {
        if part.is_empty() {
            return Err(CoreError::invalid(format!(
                "cron {} field `{text}` has an empty list item",
                field.name
            )));
        }
        let (range, step) = match part.split_once('/') {
            Some((range, step)) => {
                let step: u8 = step.parse().map_err(|_| {
                    CoreError::invalid(format!("cron {} step `{step}` is not a number", field.name))
                })?;
                if step == 0 {
                    return Err(CoreError::invalid(format!(
                        "cron {} step must be at least 1",
                        field.name
                    )));
                }
                (range, Some(step))
            }
            None => (part, None),
        };
        let (low, high) = if range == "*" {
            (field.min, field.max)
        } else if let Some((low, high)) = range.split_once('-') {
            (parse_number(field, low)?, parse_number(field, high)?)
        } else {
            let value = parse_number(field, range)?;
            // `a/n` means every n-th value from `a` to the end of the range.
            (value, if step.is_some() { field.max } else { value })
        };
        if low > high {
            return Err(CoreError::invalid(format!(
                "cron {} range `{range}` runs backwards",
                field.name
            )));
        }
        for value in (low..=high).step_by(usize::from(step.unwrap_or(1))) {
            mask = with(mask, value);
        }
    }
    Ok(mask)
}

/// Longest possible month length (February counts 29 days).
const fn max_days_in_month(month: u8) -> u8 {
    match month {
        2 => 29,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    }
}

fn small(value: i8) -> u8 {
    u8::try_from(value).unwrap_or(0)
}

fn jiff_error(error: &jiff::Error) -> CoreError {
    CoreError::invalid(format!("time out of range: {error}"))
}

fn timestamp(ms: i64) -> CoreResult<Timestamp> {
    Timestamp::from_millisecond(ms).map_err(|e| jiff_error(&e))
}

impl CronSchedule {
    /// Parse and validate a 5-field expression evaluated in `timezone`.
    ///
    /// # Errors
    /// Returns [`CoreError::InvalidInput`] for a malformed expression, a day that can never
    /// occur (such as `30 2` for February 30), or an unknown time zone.
    pub fn parse(expr: &str, timezone: &str) -> CoreResult<Self> {
        let tz = parse_timezone(timezone)?;
        let fields: Vec<&str> = expr.split_whitespace().collect();
        let [minute, hour, dom, month, dow] = fields.as_slice() else {
            return Err(CoreError::invalid(format!(
                "cron expression `{expr}` must have 5 fields (minute hour day-of-month month \
                 day-of-week), found {}",
                fields.len()
            )));
        };
        let mut days_of_week = parse_field(&DAY_OF_WEEK, dow)?;
        if has(days_of_week, 7) {
            days_of_week = with(days_of_week, 0) & !with(0, 7);
        }
        let schedule = Self {
            minutes: parse_field(&MINUTE, minute)?,
            hours: parse_field(&HOUR, hour)?,
            days_of_month: parse_field(&DAY_OF_MONTH, dom)?,
            months: parse_field(&MONTH, month)?,
            days_of_week,
            dom_star: dom.starts_with('*'),
            dow_star: dow.starts_with('*'),
            tz,
        };
        // Only day-of-month decides the day when day-of-week is unrestricted, so some
        // selected day must exist in some selected month.
        if schedule.dow_star {
            let possible = bits(schedule.months, MONTH.min, MONTH.max).any(|month| {
                bits(schedule.days_of_month, 1, 31).any(|day| day <= max_days_in_month(month))
            });
            if !possible {
                return Err(CoreError::invalid(format!(
                    "cron expression `{expr}` names a day that never occurs in its months"
                )));
            }
        }
        Ok(schedule)
    }

    /// The schedule's time zone.
    #[must_use]
    pub const fn timezone(&self) -> &TimeZone {
        &self.tz
    }

    fn day_matches(&self, date: Date) -> bool {
        if !has(self.months, small(date.month())) {
            return false;
        }
        let dom = has(self.days_of_month, small(date.day()));
        let dow = has(
            self.days_of_week,
            small(date.weekday().to_sunday_zero_offset()),
        );
        if self.dom_star || self.dow_star {
            dom && dow
        } else {
            dom || dow
        }
    }

    /// UTC milliseconds of a civil time, or `None` when it falls in a gap.
    fn instant(&self, datetime: DateTime) -> CoreResult<Option<i64>> {
        let ambiguous = self.tz.to_ambiguous_timestamp(datetime);
        if matches!(ambiguous.offset(), AmbiguousOffset::Gap { .. }) {
            return Ok(None);
        }
        let instant = ambiguous.earlier().map_err(|e| jiff_error(&e))?;
        Ok(Some(instant.as_millisecond()))
    }

    /// Matching times of one day, latest first or earliest first.
    fn times(&self, reverse: bool) -> Vec<(i8, i8)> {
        let mut times: Vec<(i8, i8)> = bits(self.hours, HOUR.min, HOUR.max)
            .flat_map(|hour| {
                bits(self.minutes, MINUTE.min, MINUTE.max).map(move |minute| (hour, minute))
            })
            .filter_map(|(hour, minute)| {
                Some((i8::try_from(hour).ok()?, i8::try_from(minute).ok()?))
            })
            .collect();
        if reverse {
            times.reverse();
        }
        times
    }

    /// The first matching time strictly after `after_utc_ms`, on a minute boundary.
    ///
    /// # Errors
    /// Returns [`CoreError::InvalidInput`] when no time matches within about
    /// `MAX_SEARCH_YEARS` years.
    pub fn next_after(&self, after_utc_ms: i64) -> CoreResult<i64> {
        let mut date = timestamp(after_utc_ms)?.to_zoned(self.tz.clone()).date();
        let times = self.times(false);
        for _ in 0..MAX_SEARCH_DAYS {
            if self.day_matches(date) {
                for &(hour, minute) in &times {
                    if let Some(ms) = self.instant(date.at(hour, minute, 0, 0))?
                        && ms > after_utc_ms
                    {
                        return Ok(ms);
                    }
                }
            }
            date = date.tomorrow().map_err(|e| jiff_error(&e))?;
        }
        Err(CoreError::invalid(format!(
            "cron expression has no run time within the next {MAX_SEARCH_YEARS} years"
        )))
    }

    /// The latest matching time in `earliest_utc_ms..=now_utc_ms`, if any.
    ///
    /// The search walks whole days backwards, so a long outage costs at most a few thousand
    /// day checks, never one step per missed minute. It starts a day after `now`'s local
    /// date: a fall-back transition at midnight can put `now` on a local date before one
    /// whose earlier occurrence already passed.
    ///
    /// # Errors
    /// Returns [`CoreError::InvalidInput`] for timestamps outside the supported range.
    pub fn latest_at_or_before(
        &self,
        now_utc_ms: i64,
        earliest_utc_ms: i64,
    ) -> CoreResult<Option<i64>> {
        if earliest_utc_ms > now_utc_ms {
            return Ok(None);
        }
        let mut date = timestamp(now_utc_ms)?
            .to_zoned(self.tz.clone())
            .date()
            .tomorrow()
            .map_err(|e| jiff_error(&e))?;
        let first_date = timestamp(earliest_utc_ms)?.to_zoned(self.tz.clone()).date();
        let times = self.times(true);
        for _ in 0..MAX_SEARCH_DAYS {
            if date < first_date {
                return Ok(None);
            }
            if self.day_matches(date) {
                for &(hour, minute) in &times {
                    let Some(ms) = self.instant(date.at(hour, minute, 0, 0))? else {
                        continue;
                    };
                    if ms > now_utc_ms {
                        continue;
                    }
                    if ms < earliest_utc_ms {
                        return Ok(None);
                    }
                    return Ok(Some(ms));
                }
            }
            date = date.yesterday().map_err(|e| jiff_error(&e))?;
        }
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ms(text: &str) -> i64 {
        text.parse::<Timestamp>().unwrap().as_millisecond()
    }

    fn iso(ms: i64) -> String {
        Timestamp::from_millisecond(ms).unwrap().to_string()
    }

    fn next(expr: &str, tz: &str, after: &str) -> String {
        iso(CronSchedule::parse(expr, tz)
            .unwrap()
            .next_after(ms(after))
            .unwrap())
    }

    #[test]
    fn parses_lists_ranges_and_steps() {
        let cron = CronSchedule::parse("*/15 9-17/4 1,15 * 1-5", "UTC").unwrap();
        assert_eq!(
            bits(cron.minutes, 0, 59).collect::<Vec<_>>(),
            [0, 15, 30, 45]
        );
        assert_eq!(bits(cron.hours, 0, 23).collect::<Vec<_>>(), [9, 13, 17]);
        assert_eq!(bits(cron.days_of_month, 1, 31).collect::<Vec<_>>(), [1, 15]);
        assert_eq!(
            bits(cron.days_of_week, 0, 6).collect::<Vec<_>>(),
            [1, 2, 3, 4, 5]
        );
        let short = CronSchedule::parse("50/5 * * * *", "UTC").unwrap();
        assert_eq!(bits(short.minutes, 0, 59).collect::<Vec<_>>(), [50, 55]);
    }

    #[test]
    fn day_of_week_seven_is_sunday() {
        let seven = CronSchedule::parse("0 0 * * 7", "UTC").unwrap();
        let zero = CronSchedule::parse("0 0 * * 0", "UTC").unwrap();
        assert_eq!(seven.days_of_week, zero.days_of_week);
        let range = CronSchedule::parse("0 0 * * 5-7", "UTC").unwrap();
        assert_eq!(
            bits(range.days_of_week, 0, 6).collect::<Vec<_>>(),
            [0, 5, 6]
        );
        // 2026-12-06 is a Sunday.
        assert_eq!(
            next("0 0 * * 7", "UTC", "2026-12-01T00:00:00Z"),
            "2026-12-06T00:00:00Z"
        );
    }

    #[test]
    fn rejects_malformed_expressions() {
        for expr in [
            "* * * *",
            "* * * * * *",
            "60 * * * *",
            "* 24 * * *",
            "* * 0 * *",
            "* * * 13 *",
            "* * * * 8",
            "*/0 * * * *",
            "5-1 * * * *",
            "1,,2 * * * *",
            "a * * * *",
            "@daily",
            "0 0 30 2 *",
            "0 0 31 4,6,9,11 *",
        ] {
            assert!(
                matches!(
                    CronSchedule::parse(expr, "UTC"),
                    Err(CoreError::InvalidInput(_))
                ),
                "`{expr}` should be rejected"
            );
        }
    }

    #[test]
    fn rejects_unknown_time_zones() {
        assert!(matches!(
            CronSchedule::parse("* * * * *", "Mars/Olympus_Mons"),
            Err(CoreError::InvalidInput(_))
        ));
        assert!(CronSchedule::parse("* * * * *", "local").is_ok());
        assert!(CronSchedule::parse("* * * * *", "Europe/Berlin").is_ok());
    }

    #[test]
    fn next_is_strictly_after_and_minute_aligned() {
        assert_eq!(
            next("* * * * *", "UTC", "2026-01-01T10:00:00Z"),
            "2026-01-01T10:01:00Z"
        );
        assert_eq!(
            next("* * * * *", "UTC", "2026-01-01T10:00:30.500Z"),
            "2026-01-01T10:01:00Z"
        );
        assert_eq!(
            next("30 9 * * *", "UTC", "2026-01-01T09:30:00Z"),
            "2026-01-02T09:30:00Z"
        );
        assert_eq!(
            next("0 0 1 1 *", "UTC", "2026-06-01T00:00:00Z"),
            "2027-01-01T00:00:00Z"
        );
    }

    #[test]
    fn restricted_day_of_month_and_week_match_either() {
        // Vixie union: the 13th of the month or any Friday. 2026-02-01 is a Sunday, so
        // the first Friday (Feb 6) comes before the 13th.
        assert_eq!(
            next("0 0 13 * 5", "UTC", "2026-02-01T00:00:00Z"),
            "2026-02-06T00:00:00Z"
        );
        // With day-of-week unrestricted, only the 13th counts.
        assert_eq!(
            next("0 0 13 * *", "UTC", "2026-02-01T00:00:00Z"),
            "2026-02-13T00:00:00Z"
        );
        // A starred step keeps the intersection: odd days that are also Mondays.
        // 2026-02-02 is a Monday (even), 2026-02-09 a Monday (odd).
        assert_eq!(
            next("0 0 */2 * 1", "UTC", "2026-02-01T00:00:00Z"),
            "2026-02-09T00:00:00Z"
        );
    }

    #[test]
    fn february_29_waits_for_a_leap_year() {
        assert_eq!(
            next("0 12 29 2 *", "UTC", "2026-03-01T00:00:00Z"),
            "2028-02-29T12:00:00Z"
        );
        // 2100 is not a leap year, so the next one after 2096 is 2104.
        assert_eq!(
            next("0 0 29 2 *", "UTC", "2096-03-01T00:00:00Z"),
            "2104-02-29T00:00:00Z"
        );
    }

    #[test]
    fn leap_day_sundays_are_found_decades_apart() {
        // February 29 falls on a Sunday in 2032 and next in 2060.
        assert_eq!(
            next("0 0 29 2 */7", "UTC", "2032-03-01T00:00:00Z"),
            "2060-02-29T00:00:00Z"
        );
        let cron = CronSchedule::parse("0 0 29 2 */7", "UTC").unwrap();
        assert_eq!(
            cron.latest_at_or_before(ms("2060-03-01T00:00:00Z"), ms("2032-03-01T00:00:00Z"))
                .unwrap()
                .map(iso),
            Some("2060-02-29T00:00:00Z".to_owned())
        );
    }

    #[test]
    fn coalescing_sees_a_midnight_fall_back() {
        // St. John's left daylight time at 00:01 on 2009-11-01 (02:31 UTC), turning the
        // clock back to 23:01 on October 31. Midnight of November 1 had already passed
        // (02:30 UTC) although the local date is October 31 again.
        let cron = CronSchedule::parse("0 0 * * *", "America/St_Johns").unwrap();
        let now = ms("2009-11-01T02:45:00Z");
        assert_eq!(
            cron.latest_at_or_before(now, ms("2009-10-30T00:00:00Z"))
                .unwrap()
                .map(iso),
            Some("2009-11-01T02:30:00Z".to_owned())
        );
    }

    #[test]
    fn evaluates_in_the_schedule_time_zone() {
        // 09:00 in Berlin is 08:00 UTC in winter and 07:00 UTC in summer.
        assert_eq!(
            next("0 9 * * *", "Europe/Berlin", "2026-01-10T12:00:00Z"),
            "2026-01-11T08:00:00Z"
        );
        assert_eq!(
            next("0 9 * * *", "Europe/Berlin", "2026-07-10T12:00:00Z"),
            "2026-07-11T07:00:00Z"
        );
    }

    #[test]
    fn skipped_local_times_never_fire_and_repeated_ones_fire_once() {
        // New York jumps from 02:00 to 03:00 on 2026-03-08: 02:30 does not exist that day.
        assert_eq!(
            next("30 2 * * *", "America/New_York", "2026-03-07T12:00:00Z"),
            "2026-03-09T06:30:00Z"
        );
        // On 2026-11-01, 01:30 happens twice (EDT then EST); it fires at the first.
        let cron = CronSchedule::parse("30 1 * * *", "America/New_York").unwrap();
        let first = cron.next_after(ms("2026-11-01T00:00:00Z")).unwrap();
        assert_eq!(iso(first), "2026-11-01T05:30:00Z");
        let second = cron.next_after(first).unwrap();
        assert_eq!(iso(second), "2026-11-02T06:30:00Z");
    }

    #[test]
    fn coalesces_missed_ticks_to_the_latest_due_slot() {
        let cron = CronSchedule::parse("*/5 * * * *", "UTC").unwrap();
        let earliest = ms("2026-01-01T10:05:00Z");
        let now = ms("2026-01-01T10:23:10Z");
        assert_eq!(
            cron.latest_at_or_before(now, earliest).unwrap().map(iso),
            Some("2026-01-01T10:20:00Z".to_owned())
        );
        // Exactly due.
        assert_eq!(
            cron.latest_at_or_before(earliest, earliest).unwrap(),
            Some(earliest)
        );
        // Not yet due.
        assert_eq!(
            cron.latest_at_or_before(earliest.saturating_sub(1), earliest)
                .unwrap(),
            None
        );
    }

    #[test]
    fn coalescing_a_long_outage_is_fast() {
        // Years of every-minute ticks must not be walked one by one.
        let cron = CronSchedule::parse("* * * * *", "UTC").unwrap();
        let start = std::time::Instant::now();
        let latest = cron
            .latest_at_or_before(ms("2033-06-01T12:34:56Z"), ms("2026-01-01T00:00:00Z"))
            .unwrap();
        assert_eq!(latest.map(iso), Some("2033-06-01T12:34:00Z".to_owned()));
        // A rare slot far back is found by walking days, not minutes.
        let rare = CronSchedule::parse("0 0 29 2 *", "UTC").unwrap();
        let latest = rare
            .latest_at_or_before(ms("2031-01-01T00:00:00Z"), ms("2024-02-29T00:00:00Z"))
            .unwrap();
        assert_eq!(latest.map(iso), Some("2028-02-29T00:00:00Z".to_owned()));
        assert!(start.elapsed() < std::time::Duration::from_secs(2));
    }
}
