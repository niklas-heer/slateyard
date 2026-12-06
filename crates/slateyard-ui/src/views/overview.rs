//! Overview: workspace pulse, live leases, threads across every project, and the live
//! activity feed.

use std::time::Instant;

use dioxus::prelude::*;
use slateyard_api::FleetEvent;
use slateyard_model::RunnerKind;

use super::widgets::{Labels, LeaseBar, OpenLink, ScopeBadge, StateBadge, ThreadLink};
use super::{app_client, refresh_now, refresh_trigger};
use crate::format;
use crate::live;
use crate::state::{
    ActivityFilter, ClaimFilter, GroupBy, NewThreadDraft, SessionRow, StateFilter, Tab,
    ThreadGroup, ThreadRow, UiState, open_new_thread,
};

/// Pulse strip, live lease strip, then threads beside the activity feed.
#[component]
pub fn OverviewView(state: Signal<UiState>, now: Signal<Instant>) -> Element {
    let now = *now.read();
    let (groups, leases, composer_open, has_boards) = {
        let ui = state.read();
        (
            ui.thread_groups(now),
            ui.session_rows(now),
            ui.composer_open,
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
    let count = groups
        .iter()
        .fold(0_usize, |sum, group| sum.saturating_add(group.rows.len()));
    rsx! {
        PulseStrip { state }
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
                ThreadToolbar { state, count }
                if composer_open {
                    NewThreadPanel { state }
                }
                if count == 0 {
                    div { class: "empty", "No threads match these filters." }
                } else {
                    for group in groups {
                        ThreadGroupView {
                            key: "{group.key.clone().unwrap_or_default()}",
                            state,
                            group,
                            now_ms,
                        }
                    }
                }
            }
            ActivityPanel { state, now_ms }
        }
    }
}

/// Compact workspace pulse: one clickable card per headline count.
#[component]
fn PulseStrip(state: Signal<UiState>) -> Element {
    let kpi = state.read().kpi_summary();
    let unclaimed = format!("{} unclaimed", kpi.unclaimed_threads);
    let automations = if kpi.pending_approvals > 0 {
        format!("{} pending approval", kpi.pending_approvals)
    } else {
        "hooks and schedules".to_owned()
    };
    let projects = format!("{} / {}", kpi.active_projects, kpi.total_projects);
    let projects_sub = if kpi.projects_count_open_threads {
        "with open work"
    } else {
        "with live leases"
    };
    let attention_tone = if kpi.attention > 0 { "hot" } else { "" };
    let attention_sub = if kpi.attention > 0 {
        "waiting on a human"
    } else {
        "all clear"
    };
    let leases_tone = if kpi.active_leases > 0 { "live" } else { "" };
    let automations_tone = if kpi.pending_approvals > 0 {
        "warn"
    } else {
        ""
    };
    rsx! {
        section { class: "pulse",
            KpiCard {
                label: "Active leases",
                value: kpi.active_leases.to_string(),
                sub: "open Sessions".to_owned(),
                tone: leases_tone,
                onclick: move |_| state.write().tab = Tab::Sessions,
            }
            KpiCard {
                label: "Open threads",
                value: kpi.open_threads.to_string(),
                sub: unclaimed,
                tone: "",
                onclick: move |_| {
                    let changed = {
                        let mut ui = state.write();
                        ui.set_claim_filter(ClaimFilter::All);
                        ui.set_state_filter(StateFilter::Open)
                    };
                    if changed {
                        refresh_now(state);
                    }
                },
            }
            KpiCard {
                label: "Needs attention",
                value: kpi.attention.to_string(),
                sub: attention_sub.to_owned(),
                tone: attention_tone,
                onclick: move |_| state.write().tab = Tab::Attention,
            }
            KpiCard {
                label: "Automations",
                value: kpi.automations_active.to_string(),
                sub: automations,
                tone: automations_tone,
                onclick: move |_| state.write().tab = Tab::Automations,
            }
            KpiCard {
                label: "Projects",
                value: projects,
                sub: projects_sub.to_owned(),
                tone: "",
                onclick: move |_| state.write().set_group_by(GroupBy::Project),
            }
        }
    }
}

/// One pulse card.
#[component]
fn KpiCard(
    label: &'static str,
    value: String,
    sub: String,
    tone: &'static str,
    onclick: EventHandler<MouseEvent>,
) -> Element {
    rsx! {
        button { class: "kpi {tone}", onclick: move |event| onclick.call(event),
            span { class: "kpi-label", "{label}" }
            span { class: "kpi-value", "{value}" }
            span { class: "kpi-sub", "{sub}" }
        }
    }
}

/// State, claim, and grouping chips, the row count, and the composer toggle.
#[component]
fn ThreadToolbar(state: Signal<UiState>, count: usize) -> Element {
    let (state_filter, claim_filter, group_by, composer_open, loaded, total) = {
        let ui = state.read();
        (
            ui.state_filter,
            ui.claim_filter,
            ui.group_by,
            ui.composer_open,
            ui.snapshot.threads.len(),
            ui.thread_total(),
        )
    };
    let noun = if count == 1 { "thread" } else { "threads" };
    // The daemon applies the project and state filters before its limit; say so when the
    // limit still cut the list.
    let truncated = u64::try_from(loaded).unwrap_or(u64::MAX) < total;
    rsx! {
        div { class: "filters toolbar",
            for filter in StateFilter::ALL {
                button {
                    key: "state-{filter.label()}",
                    class: if filter == state_filter { "chip on" } else { "chip" },
                    onclick: move |_| {
                        if state.write().set_state_filter(filter) {
                            refresh_now(state);
                        }
                    },
                    "{filter.label()}"
                }
            }
            span { class: "sep" }
            for filter in ClaimFilter::ALL {
                button {
                    key: "claim-{filter.label()}",
                    class: if filter == claim_filter { "chip on" } else { "chip" },
                    onclick: move |_| state.write().set_claim_filter(filter),
                    "{filter.label()}"
                }
            }
            span { class: "sep" }
            for grouping in GroupBy::ALL {
                button {
                    key: "group-{grouping.label()}",
                    class: if grouping == group_by { "chip on" } else { "chip" },
                    onclick: move |_| state.write().set_group_by(grouping),
                    "{grouping.label()}"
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
            button {
                class: if composer_open { "btn small primary" } else { "btn small" },
                onclick: move |_| {
                    let mut ui = state.write();
                    ui.composer_open = !ui.composer_open;
                },
                "+ New thread"
            }
        }
    }
}

/// Inline composer that opens a thread in any project.
#[component]
fn NewThreadPanel(state: Signal<UiState>) -> Element {
    let (projects, initial) = {
        let ui = state.read();
        let projects: Vec<String> = ui
            .snapshot
            .boards
            .iter()
            .map(|board| board.name.clone())
            .collect();
        (
            projects,
            ui.default_new_thread_project().unwrap_or_default(),
        )
    };
    let mut draft = use_signal(|| NewThreadDraft {
        project: initial,
        ..NewThreadDraft::default()
    });
    let mut busy = use_signal(|| false);
    let mut error = use_signal(|| None::<String>);
    let current = draft.read().clone();
    let working = *busy.read();
    let failure = error.read().clone();
    let blank = current.title.trim().is_empty();

    let submit = move |_| {
        if *busy.peek() {
            return;
        }
        let request = match draft.peek().request() {
            Ok(request) => request,
            Err(message) => {
                error.set(Some(message));
                return;
            }
        };
        busy.set(true);
        error.set(None);
        let client = app_client();
        let trigger = refresh_trigger();
        spawn(async move {
            let board = request.board.clone();
            match live::fetch(client, move |client| open_new_thread(client, &request)).await {
                Ok(thread) => {
                    busy.set(false);
                    draft.set(NewThreadDraft {
                        project: board.clone(),
                        ..NewThreadDraft::default()
                    });
                    {
                        let mut ui = state.write();
                        ui.composer_open = false;
                        ui.notice = Some(format!(
                            "Opened {board}#{} in #{}: {}",
                            thread.number, thread.channel_name, thread.title
                        ));
                    }
                    trigger.request();
                }
                Err(failure) => {
                    error.set(Some(failure.to_string()));
                    busy.set(false);
                }
            }
        });
    };

    rsx! {
        div { class: "composer",
            div { class: "composer-grid",
                label { class: "field",
                    span { "Project" }
                    select {
                        disabled: working,
                        onchange: move |event: Event<FormData>| draft.write().project = event.value(),
                        for name in projects {
                            option {
                                key: "{name}",
                                value: "{name}",
                                selected: name == current.project,
                                "{name}"
                            }
                        }
                    }
                }
                label { class: "field grow",
                    span { "Title" }
                    input {
                        r#type: "text",
                        placeholder: "What needs doing?",
                        value: "{current.title}",
                        disabled: working,
                        oninput: move |event: Event<FormData>| draft.write().title = event.value(),
                    }
                }
                label { class: "field",
                    span { "Channel" }
                    input {
                        r#type: "text",
                        placeholder: "default",
                        value: "{current.channel}",
                        disabled: working,
                        oninput: move |event: Event<FormData>| draft.write().channel = event.value(),
                    }
                }
                label { class: "field",
                    span { "Labels" }
                    input {
                        r#type: "text",
                        placeholder: "bug, ui",
                        value: "{current.labels}",
                        disabled: working,
                        oninput: move |event: Event<FormData>| draft.write().labels = event.value(),
                    }
                }
            }
            div { class: "reply-bar",
                span { class: "grow",
                    if let Some(message) = failure {
                        span { class: "error-text", "{message}" }
                    } else {
                        "A blank channel uses the project's default channel."
                    }
                }
                button {
                    class: "btn small",
                    disabled: working,
                    onclick: move |_| state.write().composer_open = false,
                    "Cancel"
                }
                button {
                    class: "btn small primary",
                    disabled: working || blank,
                    onclick: submit,
                    if working { "Opening…" } else { "Open thread" }
                }
            }
        }
    }
}

/// One group of thread rows, with a subheader when the list is grouped.
#[component]
fn ThreadGroupView(state: Signal<UiState>, group: ThreadGroup, now_ms: i64) -> Element {
    let size = group.rows.len();
    rsx! {
        div { class: "thread-group",
            if group.key.is_some() {
                div { class: "group-head",
                    span { class: "group-name", "{group.label}" }
                    span { class: "count", "{size}" }
                }
            }
            div { class: "rows",
                for row in group.rows {
                    ThreadRowView { key: "{row.board}-{row.number}", state, row, now_ms }
                }
            }
        }
    }
}

/// Live activity heading, category pills, and the feed.
#[component]
fn ActivityPanel(state: Signal<UiState>, now_ms: i64) -> Element {
    let (activity, filter) = {
        let ui = state.read();
        (
            ui.visible_activity()
                .into_iter()
                .cloned()
                .collect::<Vec<FleetEvent>>(),
            ui.activity_filter,
        )
    };
    let empty = match filter {
        ActivityFilter::All => "No activity yet.".to_owned(),
        other => format!("No {} activity yet.", other.label()),
    };
    rsx! {
        aside { class: "activity-col",
            div { class: "section-title", "Live activity" }
            div { class: "pill-filters",
                for option in ActivityFilter::ALL {
                    button {
                        key: "{option.label()}",
                        class: if option == filter { "pill-filter on" } else { "pill-filter" },
                        onclick: move |_| state.write().set_activity_filter(option),
                        "{option.label()}"
                    }
                }
            }
            if activity.is_empty() {
                div { class: "empty small", "{empty}" }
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
