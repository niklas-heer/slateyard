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
    fn formats_remaining_time() {
        assert_eq!(format_millis(999), "0s");
        assert_eq!(format_millis(42_000), "42s");
        assert_eq!(format_millis(1_199_000), "19m59s");
        assert_eq!(format_millis(3_723_000), "1h02m03s");
    }
}
