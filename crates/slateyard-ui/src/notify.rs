//! Desktop notifications for new questions and approval requests.
//!
//! [`crate::state::UiState`] decides *when* to notify (only for attention items that arrive
//! after the first snapshot); this module decides *what* to show and fires a best-effort OS
//! notification on a background thread: `notify-send` on Linux and other Unix desktops,
//! `osascript` on macOS. A missing tool or a failed launch is ignored.

use std::process::{Command, Stdio};

use slateyard_api::AttentionItem;

/// Longest notification body, in characters.
const MAX_BODY_CHARS: usize = 240;

/// One desktop notification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DesktopNotice {
    /// Title line, such as `Question on api#12`.
    pub title: String,
    /// Body text.
    pub body: String,
}

/// Where an attention item lives, such as `api#12`, `api`, or `workspace`.
#[must_use]
pub fn scope_label(item: &AttentionItem) -> String {
    match (&item.board, item.thread) {
        (Some(board), Some(number)) => format!("{board}#{number}"),
        (Some(board), None) => board.clone(),
        (None, _) => "workspace".to_owned(),
    }
}

/// The notification for a new `question` or `approval_pending` item; `None` for other kinds.
#[must_use]
pub fn notice_for(item: &AttentionItem) -> Option<DesktopNotice> {
    let scope = scope_label(item);
    let title = match item.kind.as_str() {
        "question" => item.actor.as_ref().map_or_else(
            || format!("Question on {scope}"),
            |actor| format!("{actor} asks on {scope}"),
        ),
        "approval_pending" => {
            let what = item.target_kind.as_deref().unwrap_or("automation");
            format!("Approve {what} on {scope}?")
        }
        _ => return None,
    };
    Some(DesktopNotice {
        title,
        body: crate::cards::truncate(&item.summary, MAX_BODY_CHARS),
    })
}

/// Quote `text` as an `AppleScript` string literal.
fn applescript_string(text: &str) -> String {
    let escaped: String = text
        .chars()
        .map(|character| match character {
            '\\' => "\\\\".to_owned(),
            '"' => "\\\"".to_owned(),
            character if character.is_control() => " ".to_owned(),
            character => character.to_string(),
        })
        .collect();
    format!("\"{escaped}\"")
}

/// The program and arguments that show `notice` on operating system `os` (as in
/// [`std::env::consts::OS`]), or `None` where no notifier is known.
#[must_use]
pub fn command_for(os: &str, notice: &DesktopNotice) -> Option<(String, Vec<String>)> {
    match os {
        "macos" => Some((
            "osascript".to_owned(),
            vec![
                "-e".to_owned(),
                format!(
                    "display notification {} with title {}",
                    applescript_string(&notice.body),
                    applescript_string(&notice.title)
                ),
            ],
        )),
        "linux" | "freebsd" | "openbsd" | "netbsd" | "dragonfly" => Some((
            "notify-send".to_owned(),
            vec![
                "--app-name=Slateyard".to_owned(),
                "--".to_owned(),
                notice.title.clone(),
                notice.body.clone(),
            ],
        )),
        _ => None,
    }
}

/// Show `notice` on this machine without blocking the UI. Failures are silent.
pub fn send(notice: &DesktopNotice) {
    let Some((program, args)) = command_for(std::env::consts::OS, notice) else {
        return;
    };
    std::thread::spawn(move || {
        // A missing notifier is not an error worth surfacing.
        let _status = Command::new(program)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(kind: &str) -> AttentionItem {
        AttentionItem {
            board: Some("api".to_owned()),
            thread: slateyard_model::ThreadNumber::new(12).ok(),
            kind: kind.to_owned(),
            summary: "question from claude-1: \"ship\" it?".to_owned(),
            created_at_ms: 1,
            actor: Some("claude-1".to_owned()),
            ..AttentionItem::default()
        }
    }

    #[test]
    fn only_questions_and_approvals_notify() {
        assert_eq!(
            notice_for(&item("question")).map(|notice| notice.title),
            Some("claude-1 asks on api#12".to_owned())
        );
        let approval = AttentionItem {
            thread: None,
            target_kind: Some("hook".to_owned()),
            ..item("approval_pending")
        };
        assert_eq!(
            notice_for(&approval).map(|notice| notice.title),
            Some("Approve hook on api?".to_owned())
        );
        assert_eq!(notice_for(&item("hook_failed")), None);
    }

    #[test]
    fn commands_quote_text_for_each_platform() {
        let notice = notice_for(&item("question")).into_iter().next();
        let Some(notice) = notice else {
            return;
        };
        let (program, args) = command_for("macos", &notice).unwrap_or_default();
        assert_eq!(program, "osascript");
        assert_eq!(
            args.last().map(String::as_str),
            Some(
                "display notification \"question from claude-1: \\\"ship\\\" it?\" with title \"claude-1 asks on api#12\""
            )
        );
        let (program, args) = command_for("linux", &notice).unwrap_or_default();
        assert_eq!(program, "notify-send");
        assert_eq!(
            args.get(2).map(String::as_str),
            Some("claude-1 asks on api#12")
        );
        assert_eq!(command_for("windows", &notice), None);
    }
}
