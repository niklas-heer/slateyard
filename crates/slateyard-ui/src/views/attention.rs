//! Attention view: one queue of items waiting on a human, narrowed by the shared project
//! chips. Workspace items stay visible under every filter.

use dioxus::prelude::*;
use slateyard_api::AttentionItem;

use super::widgets::{ScopeBadge, ThreadLink};
use crate::format;
use crate::state::{Tab, UiState};

/// Attention queue across the selected projects and the workspace.
#[component]
pub fn AttentionView(state: Signal<UiState>) -> Element {
    let (items, pending) = {
        let ui = state.read();
        (
            ui.visible_attention()
                .into_iter()
                .cloned()
                .collect::<Vec<_>>(),
            ui.pending_approval_count(),
        )
    };
    let now_ms = format::now_utc_ms();
    let callout = if pending == 1 {
        "1 hook or schedule waits for operator approval.".to_owned()
    } else {
        format!("{pending} hooks or schedules wait for operator approval.")
    };
    rsx! {
        if pending > 0 {
            div { class: "callout warn",
                span { class: "msg", "{callout}" }
                button {
                    class: "btn small",
                    onclick: move |_| state.write().tab = Tab::Automations,
                    "Review in Automations"
                }
            }
        }
        if items.is_empty() {
            div { class: "empty", "Nothing waiting on you." }
        } else {
            div { class: "rows",
                for (index, item) in items.into_iter().enumerate() {
                    AttentionRow { key: "{index}", state, item, now_ms }
                }
            }
        }
    }
}

/// One attention item with its scope and a link to its thread.
#[component]
fn AttentionRow(state: Signal<UiState>, item: AttentionItem, now_ms: i64) -> Element {
    let (kind, class) = format::attention_badge(&item.kind);
    let age = format::age(item.created_at_ms, now_ms);
    // A thread link needs the project the thread lives on.
    let link = item.board.clone().zip(item.thread);
    let approval = item.kind == "approval_pending";
    rsx! {
        div { class: "attention-item",
            div {
                span { class: "badge {class}", "{kind}" }
            }
            div {
                div { "{item.summary}" }
                div { class: "meta",
                    ScopeBadge { board: item.board.clone() }
                    if let Some((board, number)) = link {
                        ThreadLink { state, board, number }
                    }
                    if approval {
                        button {
                            class: "btn small primary",
                            onclick: move |_| state.write().tab = Tab::Automations,
                            "Review and approve"
                        }
                    }
                }
            }
            div { class: "when", "{age}" }
        }
    }
}
