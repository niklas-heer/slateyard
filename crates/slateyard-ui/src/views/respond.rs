//! Answering without leaving the current view: the Quick-Respond popup, the floating toasts
//! for questions and approval requests that arrive while the app is open, and the shared
//! reply and approve actions the Attention and Thread views use too.

use dioxus::prelude::*;
use slateyard_api::AttentionItem;
use slateyard_client::PostCardParams;

use super::{app_client, refresh_trigger};
use crate::live;
use crate::state::{QuickReply, Reaction, ReplyAction, Tab, UiState};

/// Post a reply `note` and, when a T3 Code session holds the thread, forward it to the
/// waiting agent (best effort: a session that is not running is ignored). Closes the
/// popup for that thread on success; shows the error in the popup (or as a notice) on failure.
pub fn post_reply(mut state: Signal<UiState>, reply: QuickReply) {
    let client = app_client();
    let trigger = refresh_trigger();
    let label = format!("{}#{}", reply.board, reply.thread);
    let (board, thread) = (reply.board.clone(), reply.thread);
    if let Some(popup) = state.write().respond.as_mut()
        && popup.board == board
        && popup.thread == thread
    {
        popup.sending = true;
        popup.error = None;
    }
    let params = PostCardParams {
        board: reply.board.clone(),
        thread: reply.thread,
        card_type: "note".to_owned(),
        data: reply.data,
        proof: None,
    };
    let forward = reply.forward;
    spawn(async move {
        let result = live::fetch(client, move |client| {
            client.post_card(params)?;
            Ok(forward.is_some_and(|message| {
                client
                    .send_session_message(&reply.board, reply.thread, &message)
                    .is_ok()
            }))
        })
        .await;
        let mut ui = state.write();
        let for_this = ui
            .respond
            .as_ref()
            .is_some_and(|popup| popup.board == board && popup.thread == thread);
        match result {
            Ok(forwarded) => {
                if for_this {
                    ui.respond = None;
                }
                ui.notice = Some(if forwarded {
                    format!("Replied on {label} and woke its T3 Code agent.")
                } else {
                    format!("Replied on {label}.")
                });
            }
            Err(error) => {
                let message = format!("Reply on {label} failed: {error}");
                match ui.respond.as_mut() {
                    Some(popup) if for_this => {
                        popup.sending = false;
                        popup.error = Some(message);
                    }
                    _ => ui.notice = Some(message),
                }
            }
        }
        drop(ui);
        trigger.request();
    });
}

/// Build a reply to the question on `board#thread` from `to` and post it, or report why not.
pub fn reply_with(
    mut state: Signal<UiState>,
    board: &str,
    thread: slateyard_model::ThreadNumber,
    to: Option<&str>,
    action: &ReplyAction,
) {
    let built = state.read().quick_reply(board, thread, to, action);
    match built {
        Ok(reply) => post_reply(state, reply),
        Err(message) => {
            let mut ui = state.write();
            if let Some(popup) = ui.respond.as_mut() {
                popup.error = Some(message);
            } else {
                ui.notice = Some(message);
            }
        }
    }
}

/// Approve the hook or schedule an `approval_pending` item names (operator only). Without a
/// named target, open the Automations view instead.
pub fn approve(mut state: Signal<UiState>, item: AttentionItem) {
    let (Some(kind), Some(name)) = (item.target_kind.clone(), item.target_name.clone()) else {
        state.write().tab = Tab::Automations;
        return;
    };
    state
        .write()
        .dismiss_toast(&crate::state::attention_key(&item));
    let client = app_client();
    let trigger = refresh_trigger();
    let board = item.board;
    spawn(async move {
        let lookup = name.clone();
        let what = kind.clone();
        let result = live::fetch(client, move |client| {
            if what == "schedule" {
                client
                    .set_schedule_enabled(board.as_deref(), &lookup, true)
                    .map(drop)
            } else {
                client
                    .set_hook_enabled(board.as_deref(), &lookup, true)
                    .map(drop)
            }
        })
        .await;
        state.write().notice = Some(match result {
            Ok(()) => format!("Approved {kind} {name}."),
            Err(error) => format!("Approving {kind} {name} failed: {error}"),
        });
        trigger.request();
    });
}

/// Modal popup for answering one question: its choices, the standard reactions, or free text.
#[component]
pub fn RespondModal(state: Signal<UiState>) -> Element {
    let Some(popup) = state.read().respond.clone() else {
        return rsx! {};
    };
    let label = popup.label();
    let asker = popup.actor.clone().unwrap_or_else(|| "someone".to_owned());
    let forwards = state.read().has_t3_session(&popup.board, popup.thread);
    let board = popup.board.clone();
    let thread = popup.thread;
    let to = popup.actor.clone();
    let busy = popup.sending;
    let empty = popup.draft.trim().is_empty();
    let send_board = board.clone();
    let send_to = to.clone();
    let open_board = board.clone();
    rsx! {
        div {
            class: "modal-backdrop",
            onclick: move |_| state.write().respond = None,
            div {
                class: "modal",
                onclick: move |event: Event<MouseData>| event.stop_propagation(),
                div { class: "modal-head",
                    span { class: "ref-badge", "{label}" }
                    span { class: "meta", "{asker} asks" }
                    div { class: "spacer" }
                    button {
                        class: "btn small",
                        title: "Close",
                        onclick: move |_| state.write().respond = None,
                        "×"
                    }
                }
                div { class: "modal-question", "{popup.summary}" }
                if !popup.choices.is_empty() {
                    div { class: "subsection-title", "Their choices" }
                    div { class: "choice-row",
                        for choice in popup.choices.clone() {
                            ChoiceButton {
                                key: "{choice}",
                                state,
                                board: board.clone(),
                                thread,
                                to: to.clone(),
                                action: ReplyAction::Choice(choice.clone()),
                                label: choice,
                                primary: true,
                                disabled: busy,
                            }
                        }
                    }
                }
                div { class: "subsection-title", "Quick decision" }
                div { class: "choice-row",
                    for reaction in Reaction::ALL {
                        ChoiceButton {
                            key: "{reaction.key()}",
                            state,
                            board: board.clone(),
                            thread,
                            to: to.clone(),
                            action: ReplyAction::Reaction(reaction),
                            label: reaction.label().to_owned(),
                            primary: false,
                            disabled: busy,
                        }
                    }
                }
                div { class: "reply modal-reply",
                    textarea {
                        placeholder: "Or write a reply…",
                        value: "{popup.draft}",
                        disabled: busy,
                        oninput: move |event: Event<FormData>| {
                            if let Some(popup) = state.write().respond.as_mut() {
                                popup.draft = event.value();
                            }
                        },
                    }
                    div { class: "reply-bar",
                        span { class: "grow",
                            if let Some(error) = &popup.error {
                                span { class: "error-text", "{error}" }
                            } else if forwards {
                                "Posts a note and wakes the T3 Code agent holding the thread."
                            } else {
                                "Posts a note card on the thread."
                            }
                        }
                        button {
                            class: "link ref",
                            onclick: move |_| {
                                let mut ui = state.write();
                                ui.respond = None;
                                ui.open_thread(&open_board, thread);
                                drop(ui);
                                refresh_trigger().request();
                            },
                            "Open thread"
                        }
                        button {
                            class: "btn primary",
                            disabled: busy || empty,
                            onclick: move |_| {
                                let draft = state
                                    .read()
                                    .respond
                                    .as_ref()
                                    .map(|popup| popup.draft.clone())
                                    .unwrap_or_default();
                                reply_with(
                                    state,
                                    &send_board,
                                    thread,
                                    send_to.as_deref(),
                                    &ReplyAction::Custom(draft),
                                );
                            },
                            if busy { "Sending…" } else { "Send reply" }
                        }
                    }
                }
            }
        }
    }
}

/// One choice or reaction button that posts its reply at once.
#[component]
pub fn ChoiceButton(
    state: Signal<UiState>,
    board: String,
    thread: slateyard_model::ThreadNumber,
    to: Option<String>,
    action: ReplyAction,
    label: String,
    primary: bool,
    disabled: bool,
) -> Element {
    rsx! {
        button {
            class: if primary { "btn small primary choice" } else { "btn small choice" },
            disabled,
            onclick: move |event: Event<MouseData>| {
                event.stop_propagation();
                reply_with(state, &board, thread, to.as_deref(), &action);
            },
            "{label}"
        }
    }
}

/// Floating notices for questions and approval requests that arrived while the app was open.
#[component]
pub fn Toasts(state: Signal<UiState>) -> Element {
    let toasts = state.read().toasts.clone();
    if toasts.is_empty() {
        return rsx! {};
    }
    rsx! {
        div { class: "toasts",
            for toast in toasts {
                div { key: "{toast.key}", class: "toast",
                    div { class: "toast-title", "{toast.notice.title}" }
                    div { class: "toast-body", "{toast.notice.body}" }
                    div { class: "actions",
                        if toast.is_approval() {
                            button {
                                class: "btn small primary",
                                title: "Approve and enable (operator only)",
                                onclick: {
                                    let item = toast.item.clone();
                                    move |_| approve(state, item.clone())
                                },
                                "Approve"
                            }
                            button {
                                class: "btn small",
                                onclick: {
                                    let key = toast.key.clone();
                                    move |_| {
                                        let mut ui = state.write();
                                        ui.dismiss_toast(&key);
                                        ui.tab = Tab::Automations;
                                    }
                                },
                                "Review"
                            }
                        } else {
                            button {
                                class: "btn small primary",
                                onclick: {
                                    let item = toast.item.clone();
                                    move |_| {
                                        state.write().open_respond(&item);
                                    }
                                },
                                "Respond"
                            }
                        }
                        button {
                            class: "btn small",
                            onclick: {
                                let key = toast.key;
                                move |_| state.write().dismiss_toast(&key)
                            },
                            "Dismiss"
                        }
                    }
                }
            }
        }
    }
}
