//! Dioxus views. Each view renders rows prepared by [`crate::state`] and sends user actions
//! to the daemon; none of them writes board state locally.

mod attention;
mod automations;
mod overview;
mod respond;
mod sessions;
mod stats;
mod thread;
mod widgets;

use std::cell::RefCell;
use std::rc::Rc;
use std::time::Instant;

use dioxus::prelude::*;
use slateyard_client::SlateyardClient;
use tokio::sync::mpsc;

use crate::activity::drain_activity;
use crate::live::{self, WaitOutcome};
use crate::notify;
use crate::state::{Connection, ProjectIndicator, Tab, ThreadRef, UiState, load_snapshot};

/// Root-owned refresh channel so refreshes survive child tab unmounts.
#[derive(Clone)]
struct RefreshTrigger(mpsc::UnboundedSender<()>);

impl RefreshTrigger {
    /// Ask the root task to reload. Safe to call from spawned tasks.
    fn request(&self) {
        let _ = self.0.send(());
    }
}

/// The root refresh trigger. Take it in the component (or event handler) before spawning a
/// task that needs to refresh after its daemon call.
fn refresh_trigger() -> RefreshTrigger {
    consume_context::<RefreshTrigger>()
}

/// Launch-time configuration shared with every component through Dioxus context.
#[derive(Debug, Clone)]
pub struct AppConfig {
    /// Client for the local daemon (auto-starts it when nothing is listening).
    pub client: SlateyardClient,
    /// Project from `--board` / `--project`, preselected in the project chips.
    pub initial_project: Option<String>,
    /// Starting tab from `--tab` (defaults to Overview).
    pub initial_tab: Tab,
    /// Starting thread from `--thread` (`project#number`), if any.
    pub initial_thread: Option<ThreadRef>,
    /// Explicit actor label, or `None` to act as the daemon's operator.
    pub actor: Option<String>,
}

/// Client from the app context.
fn app_client() -> SlateyardClient {
    consume_context::<AppConfig>().client
}

/// Load a fresh snapshot and apply it if no newer refresh started meanwhile.
/// Returns `false` when the daemon could not be read.
#[expect(
    clippy::future_not_send,
    reason = "Dioxus signals are single-threaded; this future runs on the UI's local executor"
)]
async fn refresh(client: SlateyardClient, mut state: Signal<UiState>) -> bool {
    let (generation, request) = {
        let mut ui = state.write();
        (ui.begin_refresh(), ui.snapshot_request())
    };
    match live::fetch(client, move |client| load_snapshot(client, &request)).await {
        Ok(snapshot) => {
            let notices = {
                let mut ui = state.write();
                ui.apply_snapshot(generation, snapshot, Instant::now());
                ui.take_desktop_notices()
            };
            for notice in &notices {
                notify::send(notice);
            }
            true
        }
        Err(error) => {
            state
                .write()
                .apply_refresh_error(generation, error.to_string());
            false
        }
    }
}

/// Drain every event after the activity feed's own cursor into the feed.
///
/// Each drain reads a bounded number of batches; while the daemon still has more, drain again
/// before going back to the long poll, so a burst never leaves a gap in the feed. Returns
/// `false` when the daemon could not be read (the feed cursor stays put and the next drain
/// re-reads the same events, which the feed dedupes).
#[expect(
    clippy::future_not_send,
    reason = "Dioxus signals are single-threaded; this future runs on the UI's local executor"
)]
async fn sync_activity(client: SlateyardClient, mut state: Signal<UiState>) -> bool {
    loop {
        let (since, scope) = {
            let ui = state.peek();
            (ui.activity.feed_cursor, ui.activity.scope.clone())
        };
        match live::fetch(client.clone(), move |client| {
            drain_activity(client, since, scope.as_deref())
        })
        .await
        {
            Ok(delta) => {
                let more = delta.more;
                state.write().activity.apply(delta);
                if !more {
                    return true;
                }
            }
            Err(_) => return false,
        }
    }
}

/// Ask the root `App` task to reload the snapshot immediately.
///
/// Using a root-owned channel instead of `spawn` inside a child component guarantees that
/// switching tabs (which unmounts the clicking view) never cancels the in-flight reload.
fn refresh_now(_state: Signal<UiState>) {
    refresh_trigger().request();
}

/// Drain the activity feed; after a failed drain, back off before the next long poll. The
/// poll waits from the feed cursor too, so it wakes at once and the drain retries without
/// skipping the events it missed.
#[expect(
    clippy::future_not_send,
    reason = "Dioxus signals are single-threaded; this future runs on the UI's local executor"
)]
async fn sync_activity_or_back_off(client: SlateyardClient, state: Signal<UiState>) {
    if !sync_activity(client, state).await {
        tokio::time::sleep(live::RETRY_DELAY).await;
    }
}

/// Keep the snapshot and activity feed current: reload, then long-poll for the next event and
/// reload again. Reconnects after failures. No polling happens while the workspace is quiet.
#[expect(
    clippy::future_not_send,
    reason = "Dioxus signals are single-threaded; this future runs on the UI's local executor"
)]
async fn live_loop(client: SlateyardClient, mut state: Signal<UiState>) {
    loop {
        if refresh(client.clone(), state).await {
            sync_activity_or_back_off(client.clone(), state).await;
            loop {
                let cursor = state.peek().wait_cursor();
                let result = live::fetch(client.clone(), move |client| {
                    client.wait_event(live::wait_params(cursor))
                })
                .await;
                match live::classify_wait(&result) {
                    WaitOutcome::Changed(_) => {
                        if !refresh(client.clone(), state).await {
                            break;
                        }
                        sync_activity_or_back_off(client.clone(), state).await;
                    }
                    WaitOutcome::Idle => {}
                    WaitOutcome::Failed(message) => {
                        state.write().set_disconnected(message);
                        break;
                    }
                }
            }
        }
        tokio::time::sleep(live::RETRY_DELAY).await;
    }
}

/// Root component.
#[component]
pub fn App() -> Element {
    let config = use_context::<AppConfig>();
    let initial_project = config.initial_project.clone();
    let initial_tab = config.initial_tab;
    let initial_thread = config.initial_thread.clone();
    let state = use_signal(move || {
        let mut ui = UiState::new(initial_project, Instant::now());
        ui.tab = initial_tab;
        if let Some(target) = initial_thread {
            ui.open_thread(&target.board, target.number);
        }
        ui
    });
    let mut now = use_signal(Instant::now);
    let refresh_rx = use_hook(|| {
        let (tx, rx) = mpsc::unbounded_channel();
        provide_context(RefreshTrigger(tx));
        Rc::new(RefCell::new(Some(rx)))
    });

    let live_client = config.client.clone();
    use_future(move || live_loop(live_client.clone(), state));
    let trigger_client = config.client;
    use_future(move || {
        let client = trigger_client.clone();
        let rx = refresh_rx.borrow_mut().take();
        async move {
            let Some(mut rx) = rx else {
                return;
            };
            while rx.recv().await.is_some() {
                while rx.try_recv().is_ok() {}
                if refresh(client.clone(), state).await {
                    // A changed project selection resets the feed; fill it right away.
                    sync_activity(client.clone(), state).await;
                }
            }
        }
    });
    use_future(move || async move {
        loop {
            tokio::time::sleep(live::TICK).await;
            now.set(Instant::now());
        }
    });

    let tab = state.read().tab;
    rsx! {
        div { class: "app",
            TopBar { state }
            Tabs { state }
            ProjectChips { state }
            Banners { state }
            main { class: "content",
                match tab {
                    Tab::Overview => rsx! { overview::OverviewView { state, now } },
                    Tab::Thread => rsx! { thread::ThreadView { state, now } },
                    Tab::Attention => rsx! { attention::AttentionView { state } },
                    Tab::Sessions => rsx! { sessions::SessionsView { state, now } },
                    Tab::Automations => rsx! { automations::AutomationsView { state } },
                    Tab::Stats => rsx! { stats::StatsView { state } },
                }
            }
            respond::Toasts { state }
            respond::RespondModal { state }
        }
    }
}

/// Brand, unified search, and connection indicator.
#[component]
fn TopBar(state: Signal<UiState>) -> Element {
    let (query, dot, label, notify_on) = {
        let ui = state.read();
        let dot = match ui.connection {
            Connection::Connected => "dot ok",
            Connection::Failed(_) => "dot bad",
            Connection::Connecting => "dot",
        };
        (
            ui.search_query.clone(),
            dot,
            ui.connection_label(),
            ui.notifications_enabled,
        )
    };
    let notify_title = if notify_on {
        "Desktop notifications for new questions and approvals are on"
    } else {
        "Desktop notifications are off (toasts still show)"
    };
    let has_query = !query.is_empty();
    rsx! {
        header { class: "topbar",
            div { class: "brand", "Slate" span { "yard" } }
            div { class: "search",
                input {
                    r#type: "search",
                    placeholder: "Search threads, activity, sessions, automations",
                    value: "{query}",
                    oninput: move |event: Event<FormData>| state.write().search_query = event.value(),
                }
                if has_query {
                    button {
                        class: "search-clear",
                        title: "Clear search",
                        onclick: move |_| state.write().search_query.clear(),
                        "×"
                    }
                }
            }
            div { class: "spacer" }
            button {
                class: if notify_on { "chip on notify" } else { "chip notify" },
                title: "{notify_title}",
                onclick: move |_| {
                    let mut ui = state.write();
                    let enabled = !ui.notifications_enabled;
                    ui.set_notifications(enabled);
                },
                if notify_on { "Notify on" } else { "Notify off" }
            }
            div { class: "conn",
                span { class: "{dot}" }
                span { class: "mono", "{label}" }
            }
        }
    }
}

/// Shared multi-select project chips. `All projects` is active when no chip is selected.
/// Each chip shows a live dot while the project holds an active lease, and an open-thread
/// pill when the loaded thread list can count that project's open threads.
#[component]
fn ProjectChips(state: Signal<UiState>) -> Element {
    let (projects, all) = {
        let ui = state.read();
        (ui.project_indicators(), ui.project_filter.is_empty())
    };
    rsx! {
        div { class: "project-strip",
            span { class: "strip-label", "Projects" }
            button {
                class: if all { "chip on" } else { "chip" },
                onclick: move |_| {
                    state.write().clear_project_filter();
                    refresh_now(state);
                },
                "All projects"
            }
            for indicator in projects {
                ProjectChip { key: "{indicator.name}", state, indicator }
            }
        }
    }
}

/// One toggleable project chip with its live indicators.
#[component]
fn ProjectChip(state: Signal<UiState>, indicator: ProjectIndicator) -> Element {
    let toggled = indicator.name.clone();
    let live = indicator.live();
    let leases = indicator.leases;
    let lease_noun = if leases == 1 { "lease" } else { "leases" };
    let open = indicator.open_badge();
    rsx! {
        button {
            class: if indicator.selected { "chip project on" } else { "chip project" },
            onclick: move |_| {
                state.write().toggle_project(&toggled);
                refresh_now(state);
            },
            if live {
                span { class: "live-dot", title: "{leases} active {lease_noun}" }
            }
            "{indicator.name}"
            if let Some(count) = open {
                span { class: "chip-count", title: "{count} open", "{count}" }
            }
        }
    }
}

/// Primary tabs with live badge counts.
#[component]
fn Tabs(state: Signal<UiState>) -> Element {
    let items: Vec<(Tab, String, Option<usize>, bool)> = {
        let ui = state.read();
        Tab::ALL
            .iter()
            .map(|&tab| (tab, ui.tab_label(tab), ui.tab_badge(tab), ui.tab == tab))
            .collect()
    };
    rsx! {
        nav { class: "tabs",
            for (tab, label, badge, active) in items {
                button {
                    key: "{tab.label()}",
                    class: if active { "tab active" } else { "tab" },
                    onclick: move |_| state.write().tab = tab,
                    "{label}"
                    if let Some(count) = badge {
                        span {
                            class: if matches!(tab, Tab::Attention | Tab::Automations) && count > 0 { "count hot" } else { "count" },
                            "{count}"
                        }
                    }
                }
            }
        }
    }
}

/// Connection error banner with Retry, plus transient action notices.
#[component]
fn Banners(state: Signal<UiState>) -> Element {
    let (failure, notice) = {
        let ui = state.read();
        let failure = match &ui.connection {
            Connection::Failed(message) => Some(message.clone()),
            Connection::Connecting | Connection::Connected => None,
        };
        (failure, ui.notice.clone())
    };
    rsx! {
        if let Some(message) = failure {
            div { class: "banner",
                span { class: "msg", "Cannot reach the Slateyard daemon: {message}" }
                button {
                    class: "btn",
                    onclick: move |_| {
                        state.write().connection = Connection::Connecting;
                        refresh_now(state);
                    },
                    "Retry"
                }
            }
        }
        if let Some(message) = notice {
            div { class: "notice",
                span { class: "msg", "{message}" }
                button { class: "btn small", onclick: move |_| state.write().notice = None, "Dismiss" }
            }
        }
    }
}
