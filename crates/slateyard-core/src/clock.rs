//! Production clock pairing a suspend-aware monotonic clock with a boot identity.

use rustix::time::{ClockId, Timespec, clock_gettime};
use slateyard_model::{Clock, ClockReading};

/// Linux file exposing a random identifier that changes on every boot.
#[cfg(target_os = "linux")]
const BOOT_ID_PATH: &str = "/proc/sys/kernel/random/boot_id";

/// Production [`Clock`] for the daemon.
///
/// On Linux the monotonic reading uses `CLOCK_BOOTTIME`, which keeps advancing while the
/// machine is suspended, and the clock identity is the kernel boot ID. On other Unix systems
/// it falls back to `CLOCK_MONOTONIC` and a per-process identity, which conservatively treats
/// a daemon restart like a reboot.
#[derive(Debug, Clone)]
pub struct SystemClock {
    clock_id: String,
}

impl SystemClock {
    /// Create a clock and resolve the boot identity once.
    #[must_use]
    pub fn new() -> Self {
        Self {
            clock_id: resolve_clock_id(),
        }
    }

    /// Boot/monotonic clock identity attached to every reading.
    #[must_use]
    pub fn clock_id(&self) -> &str {
        &self.clock_id
    }
}

impl Default for SystemClock {
    fn default() -> Self {
        Self::new()
    }
}

impl Clock for SystemClock {
    fn now(&self) -> ClockReading {
        ClockReading {
            clock_id: self.clock_id.clone(),
            monotonic_ns: timespec_to_ns(clock_gettime(monotonic_clock_id())),
            utc_ms: jiff::Timestamp::now().as_millisecond(),
        }
    }
}

#[cfg(any(target_os = "linux", target_os = "android"))]
const fn monotonic_clock_id() -> ClockId {
    ClockId::Boottime
}

#[cfg(not(any(target_os = "linux", target_os = "android")))]
const fn monotonic_clock_id() -> ClockId {
    ClockId::Monotonic
}

fn timespec_to_ns(ts: Timespec) -> u64 {
    let secs = u64::try_from(ts.tv_sec).unwrap_or(0);
    let nanos = u64::try_from(ts.tv_nsec).unwrap_or(0);
    secs.saturating_mul(1_000_000_000).saturating_add(nanos)
}

#[cfg(target_os = "linux")]
fn resolve_clock_id() -> String {
    std::fs::read_to_string(BOOT_ID_PATH)
        .ok()
        .map(|raw| raw.trim().to_owned())
        .filter(|id| !id.is_empty())
        .map_or_else(process_clock_id, |id| format!("boot:{id}"))
}

#[cfg(not(target_os = "linux"))]
fn resolve_clock_id() -> String {
    process_clock_id()
}

fn process_clock_id() -> String {
    format!(
        "process:{}:{}",
        std::process::id(),
        jiff::Timestamp::now().as_nanosecond()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn readings_are_monotonic_and_share_identity() {
        let clock = SystemClock::new();
        let first = clock.now();
        let second = clock.now();
        assert_eq!(first.clock_id, second.clock_id);
        assert!(second.monotonic_ns >= first.monotonic_ns);
        assert!(first.utc_ms > 1_600_000_000_000);
        assert!(!clock.clock_id().is_empty());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_identity_is_stable_across_instances() {
        assert_eq!(SystemClock::new().clock_id(), SystemClock::new().clock_id());
        assert!(SystemClock::new().clock_id().starts_with("boot:"));
    }
}
