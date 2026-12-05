//! Sessions view: active worktrees and runner sessions with an Attach action, a read-only
//! terminal preview, and the local Latchrun sessions.

use std::time::Instant;

use dioxus::prelude::*;
use slateyard_model::{LatchrunSessionInfo, ThreadNumber};

use super::widgets::LeaseBar;
use super::{app_client, refresh_now};
use crate::attach;
use crate::format;
use crate::live;
use crate::state::{AttachPanel, SessionRow, UiState};

/// Every active leased thread with its runner state.
#[component]
pub fn SessionsView(state: Signal<UiState>, now: Signal<Instant>) -> Element {
    let now = *now.read();
    let (rows, panel, latchrun) = {
        let ui = state.read();
        (
            ui.session_rows(now),
            ui.attach.clone(),
            ui.latchrun_sessions().to_vec(),
        )
    };
    rsx! {
        if rows.is_empty() {
            div { class: "empty", "No active leases. Claimed threads show their worktrees and sessions here." }
        } else {
            div { class: "rows",
                for row in rows {
                    SessionItem { key: "{row.board}-{row.number}", state, row }
                }
            }
        }
        if let Some(panel) = panel {
            AttachBox { state, panel }
        }
        if !latchrun.is_empty() {
            LatchrunSessions { sessions: latchrun }
        }
    }
}

/// Sessions of the local Latchrun service. Metadata only; never secrets or command output.
#[component]
fn LatchrunSessions(sessions: Vec<LatchrunSessionInfo>) -> Element {
    rsx! {
        section { class: "latchrun",
            div { class: "section-title", "Latchrun sessions" }
            div { class: "rows",
                for session in sessions {
                    div { key: "{session.name}", class: "session",
                        div {
                            div { class: "title", "{session.name}" }
                            div { class: "meta",
                                span { class: "badge badge-muted", "{session.state}" }
                                span { class: "badge badge-muted", "scope: {session.command_scope}" }
                                if session.unattended {
                                    span { class: "badge badge-muted", "unattended" }
                                }
                                if let Some(expires) = &session.cache_expires_at {
                                    span { class: "meta", "cache expires {format::cache_expiry(expires, format::now_utc_ms())}" }
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}

/// One active session.
#[component]
fn SessionItem(state: Signal<UiState>, row: SessionRow) -> Element {
    let (session_text, session_class) = format::session_state_badge(row.session_state.as_ref());
    let runner = row.runner.as_str();
    let board = row.board.clone();
    let number = row.number;
    let open_board = row.board.clone();
    rsx! {
        div { class: "session",
            div {
                div { class: "title",
                    button {
                        class: "link",
                        onclick: move |_| {
                            state.write().open_thread(&open_board, number);
                            refresh_now(state);
                        },
                        "#{number}"
                    }
                    " {row.title}"
                }
                div { class: "meta",
                    span { class: "actor", "{row.actor}" }
                    span { class: "badge badge-muted", "{runner}" }
                    span { class: "badge {session_class}", "{session_text}" }
                    if let Some(branch) = &row.branch {
                        span { class: "branch", "{branch}" }
                    }
                }
                if let Some(path) = &row.worktree {
                    div { class: "path", "{path}" }
                } else {
                    div { class: "path", "no worktree" }
                }
                if let Some(preview) = &row.preview {
                    pre { class: "terminal-tail", title: "Last lines of the runner terminal (read-only)", "{preview}" }
                }
            }
            div {
                if let Some(countdown) = row.countdown {
                    LeaseBar { countdown }
                }
            }
            div {
                button {
                    class: "btn",
                    disabled: !row.has_session,
                    title: if row.has_session { "Show the attach command" } else { "No runner session to attach to" },
                    onclick: move |_| load_attach(state, board.clone(), number),
                    "Attach"
                }
            }
        }
    }
}

/// Fetch the attach command for a thread and show it in the attach panel.
fn load_attach(mut state: Signal<UiState>, board: String, number: ThreadNumber) {
    let client = app_client();
    spawn(async move {
        let lookup = board.clone();
        match live::fetch(client, move |client| client.attach_info(&lookup, number)).await {
            Ok(info) => {
                state.write().attach = Some(AttachPanel {
                    board,
                    thread: info.thread,
                    command: attach::command_line(&info.attach),
                    spec: info.attach,
                    message: None,
                });
            }
            Err(error) => {
                state.write().notice = Some(format!("Cannot attach to #{number}: {error}"));
            }
        }
    });
}

/// Attach command with terminal and clipboard actions.
#[component]
fn AttachBox(state: Signal<UiState>, panel: AttachPanel) -> Element {
    let launch_spec = panel.spec.clone();
    let copy_text = panel.command.clone();
    let mut set_message = move |message: String| {
        if let Some(panel) = state.write().attach.as_mut() {
            panel.message = Some(message);
        }
    };
    rsx! {
        section { class: "attach-panel",
            div { class: "section-title", "Attach to #{panel.thread} on {panel.board}" }
            code { class: "attach-cmd", "{panel.command}" }
            div { class: "actions",
                button {
                    class: "btn primary",
                    onclick: move |_| {
                        let message = attach::launch_in_terminal(&launch_spec).unwrap_or_else(|error| error);
                        set_message(message);
                    },
                    "Open in $TERMINAL"
                }
                button {
                    class: "btn",
                    onclick: move |_| {
                        let message = attach::copy_to_clipboard(&copy_text).unwrap_or_else(|error| error);
                        set_message(message);
                    },
                    "Copy command"
                }
                button { class: "btn", onclick: move |_| state.write().attach = None, "Close" }
                if let Some(message) = &panel.message {
                    span { class: "meta", "{message}" }
                }
            }
        }
    }
}
