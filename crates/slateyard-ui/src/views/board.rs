//! Board view: threads by channel with live lease countdowns.

use std::time::Instant;

use dioxus::prelude::*;

use super::refresh_now;
use super::widgets::{Labels, LeaseBar, StateBadge};
use crate::state::{StateFilter, ThreadRow, UiState};

/// Channel chips, state filter, and thread rows.
#[component]
pub fn BoardView(state: Signal<UiState>, now: Signal<Instant>) -> Element {
    let now = *now.read();
    let (channels, channel_filter, state_filter, rows, has_board) = {
        let ui = state.read();
        (
            ui.snapshot
                .channels
                .iter()
                .map(|channel| channel.name.clone())
                .collect::<Vec<_>>(),
            ui.channel_filter.clone(),
            ui.state_filter,
            ui.thread_rows(now),
            ui.snapshot.board.is_some(),
        )
    };
    if !has_board {
        return rsx! {
            div { class: "empty",
                "No boards yet. Run "
                code { "slateyard init" }
                " in a repository to create one."
            }
        };
    }
    rsx! {
        div { class: "filters",
            button {
                class: if channel_filter.is_none() { "chip on" } else { "chip" },
                onclick: move |_| state.write().channel_filter = None,
                "all channels"
            }
            for name in channels {
                ChannelChip {
                    key: "{name}",
                    state,
                    on: channel_filter.as_deref() == Some(name.as_str()),
                    name: name.clone(),
                }
            }
            div { class: "sep" }
            for filter in StateFilter::ALL {
                button {
                    key: "{filter.label()}",
                    class: if filter == state_filter { "chip on" } else { "chip" },
                    onclick: move |_| state.write().state_filter = filter,
                    "{filter.label()}"
                }
            }
        }
        if rows.is_empty() {
            div { class: "empty", "No threads match these filters." }
        } else {
            div { class: "rows",
                for row in rows {
                    ThreadRowView { key: "{row.number}", state, row }
                }
            }
        }
    }
}

/// One channel filter chip.
#[component]
fn ChannelChip(state: Signal<UiState>, name: String, on: bool) -> Element {
    let selected = name.clone();
    rsx! {
        button {
            class: if on { "chip on" } else { "chip" },
            onclick: move |_| state.write().channel_filter = Some(selected.clone()),
            "#{name}"
        }
    }
}

/// One clickable thread row.
#[component]
fn ThreadRowView(state: Signal<UiState>, row: ThreadRow) -> Element {
    let number = row.number;
    rsx! {
        div {
            class: "row",
            onclick: move |_| {
                state.write().show_thread(number);
                refresh_now(state);
            },
            div { class: "num", "#{number}" }
            div {
                div { class: "title", "{row.title}" }
                div { class: "meta",
                    StateBadge { state: row.state }
                    span { "#{row.channel}" }
                    Labels { labels: row.labels.clone() }
                    if let Some(branch) = &row.branch {
                        span { class: "branch", "{branch}" }
                    }
                }
            }
            div {
                if let (Some(actor), Some(countdown)) = (&row.actor, row.countdown) {
                    div { class: "actor", "{actor}" }
                    LeaseBar { countdown }
                } else {
                    div { class: "unclaimed", "unclaimed" }
                }
            }
        }
    }
}
