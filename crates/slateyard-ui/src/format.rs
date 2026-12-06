//! Small text formatting helpers shared by the views.

use std::time::{SystemTime, UNIX_EPOCH};

use slateyard_model::{AttemptDisposition, SessionState, ThreadState};

/// Format a millisecond duration as a compact countdown such as `14m 22s` or `1h 05m`.
#[must_use]
pub fn duration_ms(ms: u64) -> String {
    let total_secs = ms / 1_000;
    let hours = total_secs / 3_600;
    let minutes = (total_secs % 3_600) / 60;
    let seconds = total_secs % 60;
    if hours > 0 {
        format!("{hours}h {minutes:02}m")
    } else if minutes > 0 {
        format!("{minutes}m {seconds:02}s")
    } else {
        format!("{seconds}s")
    }
}

/// Current civil UTC time in milliseconds since the Unix epoch.
#[must_use]
pub fn now_utc_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| {
            i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX)
        })
}

/// Describe how long ago `created_at_ms` was, relative to `now_ms` (for example, `3m 04s ago`).
#[must_use]
pub fn age(created_at_ms: i64, now_ms: i64) -> String {
    let elapsed = now_ms.saturating_sub(created_at_ms);
    match u64::try_from(elapsed) {
        Ok(ms) if ms >= 1_000 => format!("{} ago", duration_ms(ms)),
        _ => "just now".to_owned(),
    }
}

/// Describe a Latchrun cache expiry, given as decimal Unix seconds, relative to `now_ms`
/// (for example, `in 14m 22s`). Text that is not a timestamp is shown as is.
#[must_use]
pub fn cache_expiry(expires_at: &str, now_ms: i64) -> String {
    let whole = expires_at.split('.').next().unwrap_or(expires_at);
    let Some(expires_ms) = whole
        .parse::<i64>()
        .ok()
        .and_then(|secs| secs.checked_mul(1_000))
    else {
        return expires_at.to_owned();
    };
    match u64::try_from(expires_ms.saturating_sub(now_ms)) {
        Ok(ms) if ms >= 1_000 => format!("in {}", duration_ms(ms)),
        _ => "now".to_owned(),
    }
}

/// Shorten a commit SHA or digest for display, keeping the full value when it is short.
#[must_use]
pub fn short_hash(hash: &str) -> &str {
    hash.get(..12).unwrap_or(hash)
}

/// Badge text and CSS modifier for a thread lifecycle state.
#[must_use]
pub const fn thread_state_badge(state: ThreadState) -> (&'static str, &'static str) {
    match state {
        ThreadState::Open => ("open", "badge-open"),
        ThreadState::Done => ("done", "badge-done"),
        ThreadState::Cancelled => ("cancelled", "badge-muted"),
    }
}

/// Badge text and CSS modifier for a lease attempt disposition.
#[must_use]
pub const fn disposition_badge(disposition: AttemptDisposition) -> (&'static str, &'static str) {
    match disposition {
        AttemptDisposition::Active => ("active", "badge-open"),
        AttemptDisposition::Released => ("released", "badge-muted"),
        AttemptDisposition::Completed => ("completed", "badge-done"),
        AttemptDisposition::Expired => ("expired", "badge-warn"),
        AttemptDisposition::Invalidated => ("invalidated", "badge-danger"),
    }
}

/// Badge text and CSS modifier for an observed runner session state.
#[must_use]
pub fn session_state_badge(state: Option<&SessionState>) -> (String, &'static str) {
    match state {
        None => ("no session".to_owned(), "badge-muted"),
        Some(SessionState::Alive) => ("Alive".to_owned(), "badge-done"),
        Some(SessionState::Exited { code: Some(code) }) => {
            (format!("Exited({code})"), "badge-warn")
        }
        Some(SessionState::Exited { code: None }) => ("Exited".to_owned(), "badge-warn"),
        Some(SessionState::Missing) => ("Missing".to_owned(), "badge-danger"),
        Some(SessionState::Unknown { .. }) => ("Unknown".to_owned(), "badge-muted"),
    }
}

/// Badge text and CSS modifier for an attention item kind.
#[must_use]
pub fn attention_badge(kind: &str) -> (String, &'static str) {
    let class = match kind {
        "question" => "badge-question",
        "policy_denied" | "hook_failed" | "schedule_failed" => "badge-danger",
        "unresolved_effect" | "expired_dirty" | "approval_pending" => "badge-warn",
        _ => "badge-muted",
    };
    (kind.replace('_', " "), class)
}

/// Badge CSS modifier for a hook run status.
#[must_use]
pub fn hook_run_class(status: &str) -> &'static str {
    match status {
        "succeeded" => "badge-done",
        "failed" | "rejected" => "badge-danger",
        _ => "badge-muted",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cache_expiry_counts_down_from_unix_seconds() {
        assert_eq!(cache_expiry("1000.25", 100_000), "in 15m 00s");
        assert_eq!(cache_expiry("90", 100_000), "now");
        assert_eq!(cache_expiry("soon", 0), "soon");
    }

    #[test]
    fn durations_render_compactly() {
        assert_eq!(duration_ms(0), "0s");
        assert_eq!(duration_ms(999), "0s");
        assert_eq!(duration_ms(45_000), "45s");
        assert_eq!(duration_ms(862_000), "14m 22s");
        assert_eq!(duration_ms(65_000), "1m 05s");
        assert_eq!(duration_ms(3_900_000), "1h 05m");
    }

    #[test]
    fn ages_never_go_negative() {
        assert_eq!(age(10_000, 5_000), "just now");
        assert_eq!(age(0, 500), "just now");
        assert_eq!(age(0, 184_000), "3m 04s ago");
    }

    #[test]
    fn short_hash_keeps_short_values() {
        assert_eq!(short_hash("abc"), "abc");
        assert_eq!(short_hash("0123456789abcdef"), "0123456789ab");
    }

    #[test]
    fn session_badges_name_every_state() {
        assert_eq!(session_state_badge(Some(&SessionState::Alive)).0, "Alive");
        assert_eq!(
            session_state_badge(Some(&SessionState::Exited { code: Some(2) })).0,
            "Exited(2)"
        );
        assert_eq!(
            session_state_badge(Some(&SessionState::Missing)).0,
            "Missing"
        );
        assert_eq!(
            session_state_badge(Some(&SessionState::Unknown {
                reason: "tmux down".to_owned()
            }))
            .0,
            "Unknown"
        );
        assert_eq!(session_state_badge(None).0, "no session");
    }
}
