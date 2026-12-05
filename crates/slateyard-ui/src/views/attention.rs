//! Attention view: one queue of items waiting on a human.

use dioxus::prelude::*;
use slateyard_api::AttentionItem;

use super::refresh_now;
use crate::format;
use crate::state::UiState;

/// Unified attention queue.
#[component]
pub fn AttentionView(state: Signal<UiState>) -> Element {
    let items = state.read().snapshot.attention.clone();
    if items.is_empty() {
        return rsx! {
            div { class: "empty", "Nothing waiting on you." }
        };
    }
    let now_ms = format::now_utc_ms();
    rsx! {
        div { class: "rows",
            for (index, item) in items.into_iter().enumerate() {
                AttentionRow { key: "{index}", state, item, now_ms }
            }
        }
    }
}

/// One attention item with a link to its thread.
#[component]
fn AttentionRow(state: Signal<UiState>, item: AttentionItem, now_ms: i64) -> Element {
    let (kind, class) = format::attention_badge(&item.kind);
    let age = format::age(item.created_at_ms, now_ms);
    let board = item.board.clone();
    rsx! {
        div { class: "attention-item",
            div {
                span { class: "badge {class}", "{kind}" }
            }
            div {
                div { "{item.summary}" }
                div { class: "meta",
                    span { "{item.board}" }
                    if let Some(number) = item.thread {
                        button {
                            class: "link",
                            onclick: move |_| {
                                state.write().open_thread(&board, number);
                                refresh_now(state);
                            },
                            "#{number}"
                        }
                    }
                }
            }
            div { class: "when", "{age}" }
        }
    }
}
