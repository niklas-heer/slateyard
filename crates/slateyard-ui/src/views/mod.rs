//! Dioxus views. Each view renders rows prepared by [`crate::state`] and sends user actions
//! to the daemon; none of them writes board state locally.

mod attention;
mod board;
mod scripts;
mod sessions;
mod thread;
mod widgets;

use std::cell::RefCell;
use std::rc::Rc;
use std::time::Instant;

use dioxus::prelude::*;
use slateyard_client::SlateyardClient;
use tokio::sync::mpsc;

use crate::live::{self, WaitOutcome};
use crate::state::{Connection, Tab, UiState, load_snapshot};

/// Root-owned refresh channel so refreshes survive child tab unmounts.
#[derive(Clone)]
struct RefreshTrigger(mpsc::UnboundedSender<()>);

/// Launch-time configuration shared with every component through Dioxus context.
#[derive(Debug, Clone)]
pub struct AppConfig {
    /// Client for the local daemon (auto-starts it when nothing is listening).
    pub client: SlateyardClient,
    /// Board from `--board`, if any.
    pub initial_board: Option<String>,
    /// Actor label used for human replies.
    pub actor: String,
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
            state
                .write()
                .apply_snapshot(generation, snapshot, Instant::now());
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

/// Ask the root `App` task to reload the snapshot immediately.
///
/// Using a root-owned channel instead of `spawn` inside a child component guarantees that
/// switching tabs (which unmounts the clicking view) never cancels the in-flight reload.
fn refresh_now(_state: Signal<UiState>) {
    let trigger = consume_context::<RefreshTrigger>();
    let _ = trigger.0.send(());
}

/// Keep the snapshot current: reload, then long-poll for the next event and reload again.
/// Reconnects after failures. No polling happens while the board is quiet.
#[expect(
    clippy::future_not_send,
    reason = "Dioxus signals are single-threaded; this future runs on the UI's local executor"
)]
async fn live_loop(client: SlateyardClient, mut state: Signal<UiState>) {
    loop {
        if refresh(client.clone(), state).await {
            loop {
                let cursor = state.peek().snapshot.cursor;
                let result = live::fetch(client.clone(), move |client| {
                    client.wait_event(live::wait_params(cursor))
                })
                .await;
                match live::classify_wait(&result) {
                    WaitOutcome::Changed(_) => {
                        if !refresh(client.clone(), state).await {
                            break;
                        }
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
    let initial_board = config.initial_board.clone();
    let state = use_signal(move || UiState::new(initial_board, Instant::now()));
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
                refresh(client.clone(), state).await;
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
            Banners { state }
            main { class: "content",
                match tab {
                    Tab::Board => rsx! { board::BoardView { state, now } },
                    Tab::Thread => rsx! { thread::ThreadView { state, now } },
                    Tab::Attention => rsx! { attention::AttentionView { state } },
                    Tab::Sessions => rsx! { sessions::SessionsView { state, now } },
                    Tab::Scripts => rsx! { scripts::ScriptsView { state } },
                }
            }
        }
    }
}

/// Brand, board switcher, and connection indicator.
#[component]
fn TopBar(state: Signal<UiState>) -> Element {
    let (boards, selected, dot, label) = {
        let ui = state.read();
        let dot = match ui.connection {
            Connection::Connected => "dot ok",
            Connection::Failed(_) => "dot bad",
            Connection::Connecting => "dot",
        };
        (
            ui.snapshot
                .boards
                .iter()
                .map(|board| board.name.clone())
                .collect::<Vec<_>>(),
            ui.selected_board.clone().unwrap_or_default(),
            dot,
            ui.connection_label(),
        )
    };
    rsx! {
        header { class: "topbar",
            div { class: "brand", "Slate" span { "yard" } }
            select {
                class: "board-select",
                title: "Board",
                onchange: move |event: Event<FormData>| {
                    let name = event.value();
                    if !name.is_empty() {
                        state.write().select_board(&name);
                        refresh_now(state);
                    }
                },
                if boards.is_empty() {
                    option { value: "", "No boards yet" }
                }
                for name in boards {
                    option {
                        key: "{name}",
                        value: "{name}",
                        selected: name == selected,
                        "{name}"
                    }
                }
            }
            div { class: "spacer" }
            div { class: "conn",
                span { class: "{dot}" }
                span { class: "mono", "{label}" }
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
            .map(|&tab| {
                let label = match (tab, ui.selected_thread) {
                    (Tab::Thread, Some(number)) => format!("Thread #{number}"),
                    _ => tab.label().to_owned(),
                };
                (tab, label, ui.tab_badge(tab), ui.tab == tab)
            })
            .collect()
    };
    rsx! {
        nav { class: "tabs",
            for (tab, label, badge, active) in items {
                button {
                    key: "{label}",
                    class: if active { "tab active" } else { "tab" },
                    onclick: move |_| state.write().tab = tab,
                    "{label}"
                    if let Some(count) = badge {
                        span {
                            class: if tab == Tab::Attention && count > 0 { "count hot" } else { "count" },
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
