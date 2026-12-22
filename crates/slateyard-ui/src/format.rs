//! Small text formatting helpers shared by the views.

use std::time::{SystemTime, UNIX_EPOCH};

use slateyard_api::FleetEvent;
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

/// Describe how far in the future `at_ms` is, relative to `now_ms` (for example,
/// `in 3m 04s`), or `due` once it has passed.
#[must_use]
pub fn until(at_ms: i64, now_ms: i64) -> String {
    match u64::try_from(at_ms.saturating_sub(now_ms)) {
        Ok(ms) if ms >= 1_000 => format!("in {}", duration_ms(ms)),
        _ => "due".to_owned(),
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

/// Badge text and CSS modifier for an activity event kind.
#[must_use]
pub fn event_badge(kind: &str) -> (&'static str, &'static str) {
    match kind {
        "card.posted" => ("card", "badge-open"),
        "thread.opened" => ("opened", "badge-open"),
        "thread.done" => ("done", "badge-done"),
        "thread.cancelled" => ("cancelled", "badge-muted"),
        "thread.reopened" => ("reopened", "badge-open"),
        "thread.labeled" | "thread.unlabeled" => ("label", "badge-muted"),
        "lease.claimed" => ("claimed", "badge-question"),
        "lease.renewed" => ("renewed", "badge-muted"),
        "lease.completed" => ("completed", "badge-done"),
        "lease.released" => ("released", "badge-muted"),
        "lease.expired" => ("expired", "badge-warn"),
        "lease.invalidated" => ("invalidated", "badge-danger"),
        "hook.ran" => ("hook", "badge-open"),
        "schedule.tick" | "schedule.ran" => ("schedule", "badge-open"),
        "hook.enabled" | "schedule.resumed" | "hook.added" | "schedule.added" => {
            ("approved", "badge-done")
        }
        "hook.disabled" | "schedule.disabled" | "schedule.paused" => ("disabled", "badge-warn"),
        "effect.enqueued" | "effect.updated" => ("effect", "badge-muted"),
        "script.published" => ("script", "badge-muted"),
        _ => ("event", "badge-muted"),
    }
}

/// String field of an event payload.
fn payload_str<'a>(event: &'a FleetEvent, field: &str) -> Option<&'a str> {
    event
        .event
        .payload
        .get(field)
        .and_then(serde_json::Value::as_str)
}

/// Concise human summary of an activity event.
#[must_use]
pub fn event_summary(event: &FleetEvent) -> String {
    let kind = event.event.kind.as_str();
    let text = |field: &str| payload_str(event, field).unwrap_or("").to_owned();
    match kind {
        "card.posted" => format!("posted a {} card", text("card_type")),
        "thread.opened" => format!("opened \"{}\"", text("title")),
        "thread.done" => "marked the thread done".to_owned(),
        "thread.cancelled" => payload_str(event, "reason")
            .map(str::trim)
            .filter(|reason| !reason.is_empty())
            .map_or_else(
                || "cancelled the thread".to_owned(),
                |reason| format!("cancelled the thread: {reason}"),
            ),
        "thread.reopened" => payload_str(event, "previous_state")
            .filter(|state| !state.is_empty())
            .map_or_else(
                || "reopened the thread".to_owned(),
                |state| format!("reopened the thread (was {state})"),
            ),
        "thread.labeled" => format!("added label {}", text("label")),
        "thread.unlabeled" => format!("removed label {}", text("label")),
        "lease.claimed" => "claimed the lease".to_owned(),
        "lease.renewed" => "renewed the lease".to_owned(),
        "lease.completed" => "completed the lease".to_owned(),
        "lease.released" => "released the lease".to_owned(),
        "lease.expired" => "lease expired".to_owned(),
        "lease.invalidated" => "lease invalidated".to_owned(),
        "hook.ran" => {
            let head = format!("hook {} {}", text("hook"), text("status"));
            payload_str(event, "error")
                .filter(|error| !error.is_empty())
                .map_or_else(|| head.clone(), |error| format!("{head}: {error}"))
        }
        "schedule.tick" => format!("schedule {} fired", text("name")),
        _ => kind.replace(['.', '_'], " "),
    }
}

/// Whether every whitespace-separated term of `query` appears (case-insensitively) in at
/// least one of `fields`. An empty query matches everything.
#[must_use]
pub fn matches_query(query: &str, fields: &[&str]) -> bool {
    let lowered: Vec<String> = fields.iter().map(|field| field.to_lowercase()).collect();
    query.split_whitespace().all(|term| {
        let term = term.to_lowercase();
        lowered.iter().any(|field| field.contains(&term))
    })
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use slateyard_model::{BoardEvent, EventSeq};

    use super::*;

    fn event(kind: &str, payload: serde_json::Value) -> FleetEvent {
        FleetEvent {
            board: Some("alpha".to_owned()),
            event: BoardEvent {
                seq: EventSeq::new(1),
                event_version: 1,
                kind: kind.to_owned(),
                board_id: None,
                channel_name: None,
                thread_number: None,
                actor: "a".to_owned(),
                entity_id: "E-1".to_owned(),
                causal_id: None,
                payload,
                created_at_ms: 1,
            },
        }
    }

    #[test]
    fn cancelled_and_reopened_events_read_as_sentences() {
        for (kind, payload, summary) in [
            ("thread.cancelled", json!({}), "cancelled the thread"),
            (
                "thread.cancelled",
                json!({"reason": null}),
                "cancelled the thread",
            ),
            (
                "thread.cancelled",
                json!({"reason": " "}),
                "cancelled the thread",
            ),
            (
                "thread.cancelled",
                json!({"reason": "superseded by #9"}),
                "cancelled the thread: superseded by #9",
            ),
            ("thread.reopened", json!({}), "reopened the thread"),
            (
                "thread.reopened",
                json!({"previous_state": "done"}),
                "reopened the thread (was done)",
            ),
        ] {
            assert_eq!(event_summary(&event(kind, payload)), summary);
        }
        assert_eq!(
            event_badge("thread.cancelled"),
            ("cancelled", "badge-muted")
        );
        assert_eq!(event_badge("thread.reopened"), ("reopened", "badge-open"));
    }

    #[test]
    fn query_terms_must_all_match_some_field() {
        assert!(matches_query("", &["anything"]));
        assert!(matches_query("  ", &[]));
        assert!(matches_query("Lease beta", &["beta", "Fix lease bug"]));
        assert!(!matches_query("lease gamma", &["beta", "Fix lease bug"]));
    }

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
    fn until_counts_down_and_reports_due() {
        assert_eq!(until(184_000, 0), "in 3m 04s");
        assert_eq!(until(0, 5_000), "due");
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
