//! Overview: live leases, threads across every project, and the live activity feed.

use std::time::Instant;

use dioxus::prelude::*;
use slateyard_api::FleetEvent;
use slateyard_model::RunnerKind;

use super::refresh_now;
use super::widgets::{Labels, LeaseBar, OpenLink, ScopeBadge, StateBadge, ThreadLink};
use crate::format;
use crate::state::{SessionRow, StateFilter, ThreadRow, UiState};

/// Live lease strip, then threads beside the activity feed.
#[component]
pub fn OverviewView(state: Signal<UiState>, now: Signal<Instant>) -> Element {
    let now = *now.read();
    let (rows, loaded, total, leases, activity, state_filter, has_boards) = {
        let ui = state.read();
        (
            ui.thread_rows(now),
            ui.snapshot.threads.len(),
            ui.thread_total(),
            ui.session_rows(now),
            ui.visible_activity()
                .into_iter()
                .cloned()
                .collect::<Vec<_>>(),
            ui.state_filter,
            !ui.snapshot.boards.is_empty(),
        )
    };
    if !has_boards {
        return rsx! {
            div { class: "empty",
                "No projects yet. Run "
                code { "slateyard init" }
                " in a repository to register one."
            }
        };
    }
    let now_ms = format::now_utc_ms();
    let count = rows.len();
    let noun = if count == 1 { "thread" } else { "threads" };
    // The daemon applies the project and state filters before its limit; say so when the
    // limit still cut the list.
    let truncated = u64::try_from(loaded).unwrap_or(u64::MAX) < total;
    rsx! {
        if !leases.is_empty() {
            section { class: "lease-strip",
                div { class: "section-title", "Live leases" }
                div { class: "lease-cards",
                    for lease in leases {
                        LeaseCard { key: "{lease.board}-{lease.number}", state, lease }
                    }
                }
            }
        }
        div { class: "overview-split",
            section { class: "threads-col",
                div { class: "filters",
                    for filter in StateFilter::ALL {
                        button {
                            key: "{filter.label()}",
                            class: if filter == state_filter { "chip on" } else { "chip" },
                            onclick: move |_| {
                                if state.write().set_state_filter(filter) {
                                    refresh_now(state);
                                }
                            },
                            "{filter.label()}"
                        }
                    }
                    if truncated {
                        span {
                            class: "count-text",
                            title: "The daemon returns the most recently updated threads first",
                            "Showing {loaded} of {total}"
                        }
                    } else {
                        span { class: "count-text", "{count} {noun}" }
                    }
                }
                if rows.is_empty() {
                    div { class: "empty", "No threads match these filters." }
                } else {
                    div { class: "rows",
                        for row in rows {
                            ThreadRowView { key: "{row.board}-{row.number}", state, row, now_ms }
                        }
                    }
                }
            }
            aside { class: "activity-col",
                div { class: "section-title", "Live activity" }
                if activity.is_empty() {
                    div { class: "empty small", "No activity yet." }
                } else {
                    div { class: "feed",
                        for event in activity {
                            ActivityItem { key: "{event.event.seq}", state, event, now_ms }
                        }
                    }
                }
            }
        }
    }
}

/// One live lease card in the strip.
#[component]
fn LeaseCard(state: Signal<UiState>, lease: SessionRow) -> Element {
    let runner = lease.runner.as_str();
    rsx! {
        div { class: "lease-card",
            div { class: "lease-card-head",
                ThreadLink { state, board: lease.board.clone(), number: lease.number }
                span { class: "badge badge-muted", "{runner}" }
            }
            div { class: "title", title: "{lease.title}", "{lease.title}" }
            div { class: "meta",
                span { class: "actor", "{lease.actor}" }
                if let Some(link) = lease.link.clone() {
                    OpenLink { state, link, label: "Open in T3".to_owned() }
                }
            }
            if let Some(countdown) = lease.countdown {
                LeaseBar { countdown }
            }
        }
    }
}

/// One clickable thread row.
#[component]
fn ThreadRowView(state: Signal<UiState>, row: ThreadRow, now_ms: i64) -> Element {
    let number = row.number;
    let board = row.board.clone();
    let updated = format::age(row.updated_at_ms, now_ms);
    let t3_link = row
        .link
        .clone()
        .filter(|_| row.runner == Some(RunnerKind::T3));
    rsx! {
        div {
            class: "row fleet-row",
            onclick: move |_| {
                state.write().open_thread(&board, number);
                refresh_now(state);
            },
            div { class: "ref-col",
                ScopeBadge { board: Some(row.board.clone()) }
                span { class: "num", "#{number}" }
            }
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
                    div { class: "lease-head",
                        span { class: "actor", "{actor}" }
                        if let Some(link) = t3_link {
                            OpenLink { state, link, label: "T3".to_owned() }
                        }
                    }
                    LeaseBar { countdown }
                } else {
                    div { class: "unclaimed", "unclaimed" }
                }
            }
            div { class: "when", "{updated}" }
        }
    }
}

/// One activity feed entry.
#[component]
fn ActivityItem(state: Signal<UiState>, event: FleetEvent, now_ms: i64) -> Element {
    let (badge, class) = format::event_badge(&event.event.kind);
    let summary = format::event_summary(&event);
    let age = format::age(event.event.created_at_ms, now_ms);
    let link = event.board.clone().zip(event.event.thread_number);
    rsx! {
        div { class: "feed-item",
            div { class: "feed-head",
                span { class: "badge {class}", title: "{event.event.kind}", "{badge}" }
                ScopeBadge { board: event.board.clone() }
                if let Some((board, number)) = link {
                    ThreadLink { state, board, number }
                }
                span { class: "when", "{age}" }
            }
            div { class: "feed-body",
                span { class: "actor", "{event.event.actor}" }
                " {summary}"
            }
        }
    }
}
