//! Parsing and formatting of short durations such as `30s`, `20m`, or `2h`.

use std::time::Duration;

/// Parse `<n>s`, `<n>m`, `<n>h`, or a raw number of seconds.
pub fn parse_duration(text: &str) -> Result<Duration, String> {
    let (digits, unit_secs) = [('s', 1_u64), ('m', 60), ('h', 3_600)]
        .into_iter()
        .find_map(|(suffix, unit)| text.strip_suffix(suffix).map(|digits| (digits, unit)))
        .unwrap_or((text, 1));
    if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(format!(
            "invalid duration `{text}`: use a whole number of seconds, or a suffix such as 30s, \
             20m, or 2h"
        ));
    }
    digits
        .parse::<u64>()
        .ok()
        .and_then(|value| value.checked_mul(unit_secs))
        .map(Duration::from_secs)
        .ok_or_else(|| format!("duration `{text}` is too large"))
}

/// Parse a schedule interval in whole seconds: plain seconds (`60`) or units in descending
/// order (`30s`, `5m`, `2h`, `1d`, `1h30m`, `1d12h`). The interval must be at least 1 second.
pub fn parse_interval(text: &str) -> Result<u64, String> {
    let invalid = || {
        format!(
            "invalid interval `{text}`: use whole seconds, or units such as 30s, 5m, 2h, 1d, or \
             1h30m"
        )
    };
    let total = if !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit()) {
        text.parse::<u64>().map_err(|_| invalid())?
    } else {
        let mut total = 0_u64;
        let mut digits = String::new();
        let mut last_unit = u64::MAX;
        for character in text.chars() {
            if character.is_ascii_digit() {
                digits.push(character);
                continue;
            }
            let unit = match character {
                'd' => 86_400,
                'h' => 3_600,
                'm' => 60,
                's' => 1,
                _ => return Err(invalid()),
            };
            if digits.is_empty() || unit >= last_unit {
                return Err(invalid());
            }
            let value = digits.parse::<u64>().map_err(|_| invalid())?;
            total = value
                .checked_mul(unit)
                .and_then(|seconds| total.checked_add(seconds))
                .ok_or_else(|| format!("interval `{text}` is too large"))?;
            digits.clear();
            last_unit = unit;
        }
        if !digits.is_empty() || last_unit == u64::MAX {
            return Err(invalid());
        }
        total
    };
    if total == 0 {
        return Err(format!("interval `{text}` must be at least 1 second"));
    }
    Ok(total)
}

/// Render remaining milliseconds as `1h02m03s`, `19m59s`, or `42s`.
pub fn format_millis(millis: u64) -> String {
    let total = millis / 1_000;
    let hours = total / 3_600;
    let minutes = total % 3_600 / 60;
    let seconds = total % 60;
    if hours > 0 {
        format!("{hours}h{minutes:02}m{seconds:02}s")
    } else if minutes > 0 {
        format!("{minutes}m{seconds:02}s")
    } else {
        format!("{seconds}s")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_suffixes_and_raw_seconds() {
        assert_eq!(parse_duration("30s"), Ok(Duration::from_secs(30)));
        assert_eq!(parse_duration("20m"), Ok(Duration::from_mins(20)));
        assert_eq!(parse_duration("2h"), Ok(Duration::from_hours(2)));
        assert_eq!(parse_duration("90"), Ok(Duration::from_secs(90)));
        assert_eq!(parse_duration("0"), Ok(Duration::ZERO));
    }

    #[test]
    fn rejects_malformed_values() {
        for text in [
            "", "s", "m", "-1", "+5", "1.5h", "5 m", "10ms", "1d", "h2", "é",
        ] {
            assert!(parse_duration(text).is_err(), "{text:?} should fail");
        }
    }

    #[test]
    fn rejects_overflow() {
        let max = u64::MAX.to_string();
        assert!(parse_duration(&max).is_ok());
        assert!(parse_duration(&format!("{max}m")).is_err());
        assert!(parse_duration(&format!("{max}h")).is_err());
        assert!(parse_duration("99999999999999999999").is_err());
    }

    #[test]
    fn parses_schedule_intervals() {
        for (text, seconds) in [
            ("60", 60),
            ("30s", 30),
            ("5m", 300),
            ("2h", 7_200),
            ("1d", 86_400),
            ("1h30m", 5_400),
            ("1d12h", 129_600),
            ("2m5s", 125),
        ] {
            assert_eq!(parse_interval(text), Ok(seconds), "{text}");
        }
        for text in [
            "", "0", "0s", "s", "1x", "1m1h", "1h1h", "5m3", "1.5h", "-1m", " 1m", "1h 30m",
        ] {
            assert!(parse_interval(text).is_err(), "{text:?} should fail");
        }
        assert!(parse_interval("99999999999999999999d").is_err());
    }

    #[test]
    fn formats_remaining_time() {
        assert_eq!(format_millis(999), "0s");
        assert_eq!(format_millis(42_000), "42s");
        assert_eq!(format_millis(1_199_000), "19m59s");
        assert_eq!(format_millis(3_723_000), "1h02m03s");
    }
}
