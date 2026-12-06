//! Typed card interpretation for the thread timeline.
//!
//! Each built-in card type maps to a specialized [`CardView`]. A card whose type is unknown,
//! or whose body lacks the fields its renderer needs, falls back to a pretty-printed JSON
//! block so custom schemas always render.

use serde_json::Value;

/// Display model for one card body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CardView {
    /// Free-form prose, optionally addressed to an actor and carrying a reaction.
    Note {
        /// Note text.
        text: String,
        /// Addressee, if any.
        to: Option<String>,
        /// Short answer such as `approved`, if any.
        reaction: Option<String>,
    },
    /// Progress state update.
    Status {
        /// Short state word (for example, `testing`).
        state: String,
        /// Optional detail line.
        detail: Option<String>,
    },
    /// Work result with test counts.
    Result {
        /// Commit SHA the result refers to.
        commit: String,
        /// Number of passing tests, if reported.
        tests_passed: Option<u64>,
        /// Number of failing tests, if reported.
        tests_failed: Option<u64>,
        /// Optional summary.
        summary: Option<String>,
    },
    /// Question waiting on a human or another actor.
    Question {
        /// Addressee, if any.
        to: Option<String>,
        /// Question text.
        text: String,
        /// Background the asker gave, if any.
        context: Option<String>,
        /// One-click answers the asker offered (may be empty).
        choices: Vec<String>,
    },
    /// Handoff to a reviewer or successor.
    Handoff {
        /// Handoff summary.
        summary: String,
        /// Branch to pick up, if any.
        branch: Option<String>,
        /// Commit to pick up, if any.
        commit: Option<String>,
    },
    /// Credentialed command denied by Latchrun policy.
    PolicyDenied {
        /// Command alias that was denied.
        alias: Option<String>,
        /// Latchrun operation ID.
        operation_id: Option<String>,
        /// Denial reason.
        reason: Option<String>,
    },
    /// Fallback for custom or malformed cards.
    Json {
        /// Pretty-printed card body.
        pretty: String,
    },
}

fn field(data: &Value, key: &str) -> Option<String> {
    data.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

fn count(data: &Value, key: &str) -> Option<u64> {
    data.get(key).and_then(Value::as_u64)
}

/// Most choices a question card renders (matches the `question` schema's `maxItems`).
pub const MAX_CHOICES: usize = 8;

/// Non-blank string entries of a JSON array field, at most [`MAX_CHOICES`].
fn strings(data: &Value, key: &str) -> Vec<String> {
    data.get(key)
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|item| !item.is_empty())
                .take(MAX_CHOICES)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

/// Addressee of a card (`to`), if it names one.
#[must_use]
pub fn addressee(view: &CardView) -> Option<&str> {
    match view {
        CardView::Note { to, .. } | CardView::Question { to, .. } => to.as_deref(),
        _ => None,
    }
}

/// Pretty-print a JSON value, falling back to its compact form.
#[must_use]
pub fn pretty_json(data: &Value) -> String {
    serde_json::to_string_pretty(data).unwrap_or_else(|_| data.to_string())
}

/// Interpret a card body according to its type.
#[must_use]
pub fn card_view(card_type: &str, data: &Value) -> CardView {
    let view = match card_type {
        "note" => field(data, "text").map(|text| CardView::Note {
            text,
            to: field(data, "to"),
            reaction: field(data, "reaction"),
        }),
        "status" => field(data, "state").map(|state| CardView::Status {
            state,
            detail: field(data, "detail"),
        }),
        "result" => field(data, "commit").map(|commit| CardView::Result {
            commit,
            tests_passed: count(data, "tests_passed"),
            tests_failed: count(data, "tests_failed"),
            summary: field(data, "summary"),
        }),
        "question" => field(data, "text").map(|text| CardView::Question {
            to: field(data, "to"),
            text,
            context: field(data, "context"),
            choices: strings(data, "choices"),
        }),
        "handoff" => field(data, "summary").map(|summary| CardView::Handoff {
            summary,
            branch: field(data, "branch"),
            commit: field(data, "commit"),
        }),
        "policy_denied" if data.is_object() => Some(CardView::PolicyDenied {
            alias: field(data, "alias"),
            operation_id: field(data, "operation_id").or_else(|| field(data, "op_id")),
            reason: field(data, "reason"),
        }),
        _ => None,
    };
    view.unwrap_or_else(|| CardView::Json {
        pretty: pretty_json(data),
    })
}

/// One-line summary of a card body, used in compact lists and tests.
#[must_use]
pub fn summary(view: &CardView) -> String {
    match view {
        CardView::Note { text, reaction, .. } => reaction.as_ref().map_or_else(
            || first_line(text),
            |reaction| format!("[{reaction}] {}", first_line(text)),
        ),
        CardView::Status { state, detail } => detail
            .as_ref()
            .map_or_else(|| state.clone(), |detail| format!("{state}: {detail}")),
        CardView::Result {
            commit,
            tests_passed,
            tests_failed,
            summary,
        } => {
            let mut parts = vec![format!("commit {}", crate::format::short_hash(commit))];
            if let Some(passed) = tests_passed {
                parts.push(format!("{passed} passed"));
            }
            if let Some(failed) = tests_failed {
                parts.push(format!("{failed} failed"));
            }
            if let Some(summary) = summary {
                parts.push(first_line(summary));
            }
            parts.join(" · ")
        }
        CardView::Question { to, text, .. } => to.as_ref().map_or_else(
            || first_line(text),
            |to| format!("@{to}: {}", first_line(text)),
        ),
        CardView::Handoff {
            summary, branch, ..
        } => branch.as_ref().map_or_else(
            || first_line(summary),
            |branch| format!("{} ({branch})", first_line(summary)),
        ),
        CardView::PolicyDenied {
            alias,
            operation_id,
            reason,
        } => format!(
            "denied {} (op {}): {}",
            alias.as_deref().unwrap_or("unknown alias"),
            operation_id.as_deref().unwrap_or("?"),
            reason.as_deref().unwrap_or("no reason given")
        ),
        CardView::Json { pretty } => {
            let compact: String = pretty.split_whitespace().collect::<Vec<_>>().join(" ");
            truncate(&compact, 120)
        }
    }
}

fn first_line(text: &str) -> String {
    truncate(text.lines().next().unwrap_or_default().trim(), 160)
}

/// Truncate `text` to at most `max_chars` characters, adding an ellipsis when shortened.
#[must_use]
pub fn truncate(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_owned();
    }
    let mut out: String = text.chars().take(max_chars.saturating_sub(1)).collect();
    out.push('…');
    out
}

/// Whether a test-result count indicates failure (any failing test).
#[must_use]
pub const fn has_failures(tests_failed: Option<u64>) -> bool {
    matches!(tests_failed, Some(failed) if failed > 0)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn builtin_cards_get_specialized_views() {
        assert_eq!(
            card_view("note", &json!({"text": "hello"})),
            CardView::Note {
                text: "hello".to_owned(),
                to: None,
                reaction: None,
            }
        );
        let reply = card_view(
            "note",
            &json!({"text": "Go ahead.", "to": "claude-1", "reaction": "go_ahead"}),
        );
        assert_eq!(addressee(&reply), Some("claude-1"));
        assert_eq!(summary(&reply), "[go_ahead] Go ahead.");
        assert_eq!(
            card_view(
                "result",
                &json!({"commit": "abc", "tests_passed": 3, "tests_failed": 1})
            ),
            CardView::Result {
                commit: "abc".to_owned(),
                tests_passed: Some(3),
                tests_failed: Some(1),
                summary: None
            }
        );
        assert_eq!(
            card_view("question", &json!({"text": "ok?", "to": "human"})),
            CardView::Question {
                to: Some("human".to_owned()),
                text: "ok?".to_owned(),
                context: None,
                choices: Vec::new(),
            }
        );
        assert_eq!(
            card_view(
                "question",
                &json!({"text": "port?", "context": "8080 busy", "choices": ["8081", " ", 3, "9090"]})
            ),
            CardView::Question {
                to: None,
                text: "port?".to_owned(),
                context: Some("8080 busy".to_owned()),
                choices: vec!["8081".to_owned(), "9090".to_owned()],
            }
        );
    }

    #[test]
    fn malformed_and_custom_cards_fall_back_to_json() {
        assert!(matches!(
            card_view("note", &json!({"body": "x"})),
            CardView::Json { .. }
        ));
        assert!(matches!(
            card_view("bench", &json!({"ns": 12})),
            CardView::Json { .. }
        ));
    }

    #[test]
    fn truncate_counts_characters() {
        assert_eq!(truncate("äöü", 3), "äöü");
        assert_eq!(truncate("äöüß", 3), "äö…");
    }
}
