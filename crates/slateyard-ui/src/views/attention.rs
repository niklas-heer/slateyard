//! Attention view: one cross-board queue of items waiting on a human.

use dioxus::prelude::*;
use slateyard_api::AttentionItem;

use super::refresh_now;
use crate::format;
use crate::state::{AttentionScope, UiState};

/// Unified attention queue across all boards (or narrowed to the selected board).
#[component]
pub fn AttentionView(state: Signal<UiState>) -> Element {
    let (scope, items) = {
        let current = state.read();
        (
            current.attention_scope,
            current
                .visible_attention()
                .into_iter()
                .cloned()
                .collect::<Vec<_>>(),
        )
    };
    let now_ms = format::now_utc_ms();
    rsx! {
        div { class: "filters",
            div { class: "chips",
                for candidate in AttentionScope::ALL {
                    button {
                        key: "{candidate.label()}",
                        class: if scope == candidate { "chip on" } else { "chip" },
                        onclick: move |_| {
                            state.write().attention_scope = candidate;
                        },
                        "{candidate.label()}"
                    }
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

/// One attention item with its board label and a link to its thread.
#[component]
fn AttentionRow(state: Signal<UiState>, item: AttentionItem, now_ms: i64) -> Element {
    let (kind, class) = format::attention_badge(&item.kind);
    let age = format::age(item.created_at_ms, now_ms);
    let scope = item.board.clone().unwrap_or_else(|| "workspace".to_owned());
    // A thread link needs the project the thread lives on.
    let link = item.board.clone().zip(item.thread);
    rsx! {
        div { class: "attention-item",
            div {
                span { class: "badge {class}", "{kind}" }
            }
            div {
                div { "{item.summary}" }
                div { class: "meta",
                    span { class: "badge neutral", "{scope}" }
                    if let Some((board, number)) = link {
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
