//! Client-side lease countdown math.
//!
//! The daemon reports `remaining_ms` from its monotonic clock when a snapshot loads. The UI
//! records the local [`Instant`] of that load and drains the countdown with one shared
//! one-second tick, so it never polls the daemon just to animate a timer.

use std::time::{Duration, Instant};

use slateyard_model::DEFAULT_LEASE_TTL_SECS;

/// Below this many milliseconds a countdown turns amber.
pub const WARNING_BELOW_MS: u64 = 3 * 60 * 1_000;

/// Below this many milliseconds a countdown turns red.
pub const CRITICAL_BELOW_MS: u64 = 60 * 1_000;

/// Default lease length in milliseconds, used as the full width of a countdown bar.
pub const DEFAULT_LEASE_MS: u64 = DEFAULT_LEASE_TTL_SECS.saturating_mul(1_000);

/// How close a lease is to expiry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Urgency {
    /// Three minutes or more remain.
    Healthy,
    /// Less than three minutes remain.
    Warning,
    /// Less than one minute remains.
    Critical,
    /// The countdown reached zero; the daemon will expire the lease on its next sweep.
    Expired,
}

impl Urgency {
    /// CSS modifier class for this urgency.
    #[must_use]
    pub const fn css_class(self) -> &'static str {
        match self {
            Self::Healthy => "lease-ok",
            Self::Warning => "lease-warn",
            Self::Critical => "lease-critical",
            Self::Expired => "lease-expired",
        }
    }
}

/// Milliseconds elapsed between `since` and `now`, clamped at zero and at `u64::MAX`.
#[must_use]
pub fn elapsed_ms(since: Instant, now: Instant) -> u64 {
    duration_ms(now.saturating_duration_since(since))
}

/// Convert a duration to whole milliseconds, saturating at `u64::MAX`.
#[must_use]
pub fn duration_ms(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

/// Remaining lease time now, given the daemon's `remaining_ms` at snapshot load time.
#[must_use]
pub fn remaining_ms(reported_ms: u64, loaded_at: Instant, now: Instant) -> u64 {
    reported_ms.saturating_sub(elapsed_ms(loaded_at, now))
}

/// Classify a remaining time into an [`Urgency`].
#[must_use]
pub const fn urgency(remaining_ms: u64) -> Urgency {
    if remaining_ms == 0 {
        Urgency::Expired
    } else if remaining_ms < CRITICAL_BELOW_MS {
        Urgency::Critical
    } else if remaining_ms < WARNING_BELOW_MS {
        Urgency::Warning
    } else {
        Urgency::Healthy
    }
}

/// Full width of a countdown bar: the default lease length, or longer for a longer lease.
#[must_use]
pub fn bar_total_ms(reported_ms: u64) -> u64 {
    reported_ms.max(DEFAULT_LEASE_MS)
}

/// Bar fill percentage (0 to 100) for `remaining_ms` out of `total_ms`.
#[must_use]
pub fn progress_percent(remaining_ms: u64, total_ms: u64) -> u64 {
    remaining_ms
        .min(total_ms)
        .saturating_mul(100)
        .checked_div(total_ms)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn countdown_drains_and_clamps_at_zero() {
        let loaded = Instant::now();
        let later = loaded + Duration::from_secs(10);
        assert_eq!(remaining_ms(60_000, loaded, later), 50_000);
        assert_eq!(remaining_ms(5_000, loaded, later), 0);
        // A tick from before the snapshot never adds time.
        assert_eq!(remaining_ms(5_000, later, loaded), 5_000);
    }

    #[test]
    fn urgency_thresholds() {
        assert_eq!(urgency(0), Urgency::Expired);
        assert_eq!(urgency(59_999), Urgency::Critical);
        assert_eq!(urgency(60_000), Urgency::Warning);
        assert_eq!(urgency(179_999), Urgency::Warning);
        assert_eq!(urgency(180_000), Urgency::Healthy);
    }

    #[test]
    fn progress_is_bounded() {
        assert_eq!(progress_percent(600_000, 1_200_000), 50);
        assert_eq!(progress_percent(2_000_000, 1_200_000), 100);
        assert_eq!(progress_percent(0, 1_200_000), 0);
        assert_eq!(progress_percent(10, 0), 0);
        assert_eq!(bar_total_ms(10), DEFAULT_LEASE_MS);
        assert_eq!(bar_total_ms(3_600_000), 3_600_000);
    }
}
