//! Small shared view pieces.

use dioxus::prelude::*;
use slateyard_model::{ThreadNumber, ThreadState};

use super::refresh_now;
use crate::attach;
use crate::format;
use crate::state::{Countdown, UiState};

/// Draining lease countdown bar (amber below 3 minutes, red below 1 minute).
#[component]
pub fn LeaseBar(countdown: Countdown) -> Element {
    let class = countdown.urgency().css_class();
    let percent = countdown.percent();
    let text = format::duration_ms(countdown.remaining_ms);
    rsx! {
        div { class: "lease",
            div { class: "lease-track",
                div { class: "lease-fill {class}", style: "width: {percent}%" }
            }
            span { class: "lease-time {class}", "{text}" }
        }
    }
}

/// Thread lifecycle badge.
#[component]
pub fn StateBadge(state: ThreadState) -> Element {
    let (text, class) = format::thread_state_badge(state);
    rsx! {
        span { class: "badge {class}", "{text}" }
    }
}

/// Label pills.
#[component]
pub fn Labels(labels: Vec<String>) -> Element {
    rsx! {
        for label in labels {
            span { key: "{label}", class: "label", "{label}" }
        }
    }
}

/// Project scope badge: the project name, or `workspace` for workspace-wide items.
#[component]
pub fn ScopeBadge(board: Option<String>) -> Element {
    let (class, title) = if board.is_some() {
        ("scope project", "Project")
    } else {
        ("scope workspace", "Workspace-wide")
    };
    let name = board.unwrap_or_else(|| "workspace".to_owned());
    rsx! {
        span { class: "{class}", title: "{title}", "{name}" }
    }
}

/// Clickable `repo#N` reference that opens the thread without touching the project chips.
#[component]
pub fn ThreadLink(state: Signal<UiState>, board: String, number: ThreadNumber) -> Element {
    let target = board.clone();
    rsx! {
        button {
            class: "link ref",
            title: "Open {board}#{number}",
            onclick: move |event: Event<MouseData>| {
                event.stop_propagation();
                state.write().open_thread(&target, number);
                refresh_now(state);
            },
            "{board}#{number}"
        }
    }
}

/// Small T3 Code open link: opens the session URL in the browser and reports the outcome.
#[component]
pub fn OpenLink(state: Signal<UiState>, link: String, label: String) -> Element {
    let target = link.clone();
    if !attach::is_web_link(&link) {
        return rsx! {};
    }
    rsx! {
        a {
            class: "link t3",
            href: "{link}",
            title: "Open {link}",
            onclick: move |event: Event<MouseData>| {
                event.prevent_default();
                event.stop_propagation();
                let message = attach::open_link(&target).unwrap_or_else(|error| error);
                state.write().notice = Some(message);
            },
            "{label}"
        }
    }
}
