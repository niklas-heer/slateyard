//! Thread view: header with Cancel or Reopen, attempt history, typed card timeline, and the human reply box.

use std::time::Instant;

use dioxus::prelude::*;
use serde_json::json;
use slateyard_client::PostCardParams;
use slateyard_model::{Card, LeaseAttempt, Thread, ThreadNumber};

use super::respond::ChoiceButton;
use super::widgets::{Labels, LeaseBar, OpenLink, StateBadge};
use super::{AppConfig, app_client, refresh_trigger};
use crate::cards::{self, CardView};
use crate::format;
use crate::live;
use crate::state::{Countdown, Reaction, ReplyAction, Tab, ThreadAction, ThreadRef, UiState};

/// Selected thread with its timeline.
#[component]
pub fn ThreadView(state: Signal<UiState>, now: Signal<Instant>) -> Element {
    let now = *now.read();
    let (selected, page) = {
        let ui = state.read();
        let page = ui.selected_detail().map(|detail| {
            let countdown = detail
                .thread
                .active_lease
                .as_ref()
                .map(|lease| ui.countdown(lease, now));
            (
                detail.thread.clone(),
                countdown,
                detail.cards.clone(),
                detail.attempts.clone(),
            )
        });
        (ui.selected_thread.clone(), page)
    };
    let Some(selected) = selected else {
        return rsx! {
            BackBar { state }
            div { class: "empty", "Pick a thread on the Overview to see its timeline." }
        };
    };
    let Some((thread, countdown, cards, attempts)) = page else {
        let label = selected.label();
        return rsx! {
            BackBar { state }
            div { class: "empty", "Loading {label}…" }
        };
    };
    let now_ms = format::now_utc_ms();
    let board = selected.board.clone();
    let number = selected.number;
    rsx! {
        BackBar { state }
        ThreadHeader { state, target: selected, thread, countdown, attempts }
        div { class: "section-title", "Timeline" }
        if cards.is_empty() {
            div { class: "empty", "No cards yet." }
        } else {
            div { class: "timeline",
                for card in cards {
                    CardItem {
                        key: "{card.id}",
                        state,
                        board: board.clone(),
                        number,
                        card,
                        now_ms,
                    }
                }
            }
        }
        ReplyBox { board, thread: number }
    }
}

/// Back to the Overview, keeping every filter as it was.
#[component]
fn BackBar(state: Signal<UiState>) -> Element {
    rsx! {
        div { class: "back-bar",
            button {
                class: "btn small",
                onclick: move |_| state.write().tab = Tab::Overview,
                "<- Overview"
            }
        }
    }
}

/// Project reference, title, state, labels, lease, worktree, and attempt history.
#[component]
fn ThreadHeader(
    state: Signal<UiState>,
    target: ThreadRef,
    thread: Thread,
    countdown: Option<Countdown>,
    attempts: Vec<LeaseAttempt>,
) -> Element {
    let lease = thread.active_lease.clone();
    let worktree = lease.as_ref().and_then(|lease| lease.worktree.clone());
    let link = lease
        .as_ref()
        .and_then(|lease| lease.session.as_ref())
        .and_then(|session| session.link.clone());
    let label = target.label();
    let action = ThreadAction::for_state(thread.state);
    let blocked = action.blocked(&thread);
    rsx! {
        section { class: "thread-head",
            h1 {
                span { class: "ref-badge", "{label}" }
                span { "{thread.title}" }
            }
            div { class: "meta",
                StateBadge { state: thread.state }
                span { "#{thread.channel_name}" }
                Labels { labels: thread.labels }
                div { class: "spacer" }
                ThreadActionButton { state, target, action, blocked }
            }
            if let (Some(lease), Some(countdown)) = (lease, countdown) {
                div { class: "kv",
                    span { class: "k", "holder" }
                    span { class: "v", "{lease.actor} · epoch {lease.epoch}" }
                    span { class: "k", "lease" }
                    LeaseBar { countdown }
                    if let Some(link) = link {
                        span { class: "k", "session" }
                        span { class: "v",
                            OpenLink { state, link, label: "Open in T3 Code".to_owned() }
                        }
                    }
                    if let Some(worktree) = worktree {
                        span { class: "k", "branch" }
                        span { class: "v", "{worktree.branch}" }
                        span { class: "k", "worktree" }
                        span { class: "v", "{worktree.path}" }
                    }
                }
            }
            if !attempts.is_empty() {
                div { class: "attempts",
                    for attempt in attempts {
                        AttemptChip { key: "{attempt.attempt_id}", attempt }
                    }
                }
            }
        }
    }
}

/// Cancel or Reopen button. `blocked` disables it and explains why in the tooltip. The
/// outcome shows as a notice, and a refusal reloads too, so the button catches up with
/// whatever changed on the daemon.
#[component]
fn ThreadActionButton(
    state: Signal<UiState>,
    target: ThreadRef,
    action: ThreadAction,
    blocked: Option<String>,
) -> Element {
    // Remembers which thread is busy: the component stays mounted when another opens.
    let mut pending = use_signal(|| None::<ThreadRef>);
    let busy = pending.read().as_ref() == Some(&target);
    let disabled = busy || blocked.is_some();
    let title = blocked.unwrap_or_else(|| action.hint().to_owned());

    let submit = move |_| {
        if pending.peek().as_ref() == Some(&target) {
            return;
        }
        pending.set(Some(target.clone()));
        state.write().notice = None;
        let client = app_client();
        let trigger = refresh_trigger();
        let target = target.clone();
        spawn(async move {
            let call_target = target.clone();
            let result = live::fetch(client, move |client| action.run(client, &call_target)).await;
            state.write().notice = Some(action.notice(&target, &result));
            trigger.request();
            if pending.peek().as_ref() == Some(&target) {
                pending.set(None);
            }
        });
    };

    rsx! {
        button {
            class: "btn small",
            disabled,
            title: "{title}",
            onclick: submit,
            if busy { "{action.busy_label()}" } else { "{action.label()}" }
        }
    }
}

/// One attempt in the history strip.
#[component]
fn AttemptChip(attempt: LeaseAttempt) -> Element {
    let (text, class) = format::disposition_badge(attempt.disposition);
    rsx! {
        span { class: "attempt", title: "{attempt.attempt_id}",
            span { class: "mono", "e{attempt.epoch}" }
            span { "{attempt.actor}" }
            span { class: "badge {class}", "{text}" }
        }
    }
}

/// One typed card with its specialized renderer. A card addressed to someone shows
/// `actor -> addressee` in its head.
#[component]
fn CardItem(
    state: Signal<UiState>,
    board: String,
    number: ThreadNumber,
    card: Card,
    now_ms: i64,
) -> Element {
    let view = cards::card_view(&card.card_type, &card.data);
    let age = format::age(card.created_at_ms, now_ms);
    let addressee = cards::addressee(&view).map(str::to_owned);
    let kind_class = match &view {
        CardView::Note { .. } => "note",
        CardView::Status { .. } => "status",
        CardView::Result { tests_failed, .. } if cards::has_failures(*tests_failed) => {
            "result failing"
        }
        CardView::Result { .. } => "result",
        CardView::Question { .. } => "question",
        CardView::Handoff { .. } => "handoff",
        CardView::PolicyDenied { .. } => "denied",
        CardView::Json { .. } => "custom",
    };
    rsx! {
        article { class: "card {kind_class}",
            div { class: "card-head",
                span { class: "card-type", "{card.card_type}" }
                span { class: "actor", "{card.actor}" }
                if let Some(to) = addressee {
                    span { class: "mention", "-> {to}" }
                }
                span { "· {age}" }
            }
            CardBody { state, board, number, asker: card.actor, view }
        }
    }
}

/// Body renderer for each [`CardView`]. A question offers its choices and the standard
/// reactions as one-click replies addressed to `asker`.
#[component]
fn CardBody(
    state: Signal<UiState>,
    board: String,
    number: ThreadNumber,
    asker: String,
    view: CardView,
) -> Element {
    match view {
        CardView::Note { text, reaction, .. } => rsx! {
            if let Some(reaction) = reaction {
                div { class: "pills",
                    span { class: "badge badge-done reaction", "{reaction}" }
                }
            }
            div { class: "card-body", "{text}" }
        },
        CardView::Status { state, detail } => rsx! {
            div { class: "pills",
                span { class: "badge badge-open", "{state}" }
            }
            if let Some(detail) = detail {
                div { class: "card-body", "{detail}" }
            }
        },
        CardView::Result {
            commit,
            tests_passed,
            tests_failed,
            summary,
        } => {
            let short = format::short_hash(&commit).to_owned();
            rsx! {
                div { class: "pills",
                    span { class: "pill neutral", title: "{commit}", "{short}" }
                    if let Some(passed) = tests_passed {
                        span { class: "pill pass", "{passed} passed" }
                    }
                    if let Some(failed) = tests_failed {
                        span {
                            class: if failed > 0 { "pill fail" } else { "pill neutral" },
                            "{failed} failed"
                        }
                    }
                }
                if let Some(summary) = summary {
                    div { class: "card-body", "{summary}" }
                }
            }
        }
        CardView::Question {
            text,
            context,
            choices,
            ..
        } => rsx! {
            div { class: "pills",
                span { class: "badge badge-question", "needs an answer" }
            }
            div { class: "card-body", "{text}" }
            if let Some(context) = context {
                div { class: "card-context", "{context}" }
            }
            div { class: "choice-row",
                for choice in choices {
                    ChoiceButton {
                        key: "c-{choice}",
                        state,
                        board: board.clone(),
                        thread: number,
                        to: Some(asker.clone()),
                        action: ReplyAction::Choice(choice.clone()),
                        label: choice,
                        primary: true,
                        disabled: false,
                    }
                }
                for reaction in Reaction::ALL {
                    ChoiceButton {
                        key: "r-{reaction.key()}",
                        state,
                        board: board.clone(),
                        thread: number,
                        to: Some(asker.clone()),
                        action: ReplyAction::Reaction(reaction),
                        label: reaction.label().to_owned(),
                        primary: false,
                        disabled: false,
                    }
                }
            }
        },
        CardView::Handoff {
            summary,
            branch,
            commit,
        } => rsx! {
            div { class: "pills",
                if let Some(branch) = branch {
                    span { class: "pill neutral", "{branch}" }
                }
                if let Some(commit) = commit {
                    span { class: "pill neutral", title: "{commit}", "{format::short_hash(&commit)}" }
                }
            }
            div { class: "card-body", "{summary}" }
        },
        CardView::PolicyDenied {
            alias,
            operation_id,
            reason,
        } => {
            let alias = alias.unwrap_or_else(|| "unknown alias".to_owned());
            let operation = operation_id.unwrap_or_else(|| "unknown".to_owned());
            let reason = reason.unwrap_or_else(|| "No reason given.".to_owned());
            rsx! {
                div { class: "pills",
                    span { class: "badge badge-danger", "policy denied" }
                    span { class: "pill fail", "{alias}" }
                    span { class: "pill neutral", "op {operation}" }
                }
                div { class: "card-body", "{reason}" }
            }
        }
        CardView::Json { pretty } => rsx! {
            pre { class: "json", "{pretty}" }
        },
    }
}

/// Human reply box. Posts an unguarded `note` card without a lease proof, so it never
/// touches or renews the holder's lease.
#[component]
fn ReplyBox(board: String, thread: ThreadNumber) -> Element {
    let actor = use_context::<AppConfig>()
        .actor
        .unwrap_or_else(|| "the operator".to_owned());
    let mut draft = use_signal(String::new);
    let mut posting = use_signal(|| false);
    let mut error = use_signal(|| None::<String>);
    let text = draft.read().clone();
    let busy = *posting.read();
    let failure = error.read().clone();
    let empty = text.trim().is_empty();

    let submit = move |_| {
        let body = draft.peek().trim().to_owned();
        if body.is_empty() || *posting.peek() {
            return;
        }
        posting.set(true);
        error.set(None);
        let client = app_client();
        let trigger = refresh_trigger();
        let params = PostCardParams {
            board: board.clone(),
            thread,
            card_type: "note".to_owned(),
            data: json!({ "text": body }),
            proof: None,
        };
        spawn(async move {
            match live::fetch(client, move |client| client.post_card(params)).await {
                Ok(_) => {
                    draft.set(String::new());
                    trigger.request();
                }
                Err(failure) => error.set(Some(failure.to_string())),
            }
            posting.set(false);
        });
    };

    rsx! {
        div { class: "reply",
            textarea {
                placeholder: "Reply as {actor}…",
                value: "{text}",
                disabled: busy,
                oninput: move |event: Event<FormData>| draft.set(event.value()),
            }
            div { class: "reply-bar",
                span { class: "grow",
                    if let Some(message) = failure {
                        span { class: "error-text", "{message}" }
                    } else {
                        "Posts a note card. Replies never touch the holder's lease."
                    }
                }
                button {
                    class: "btn primary",
                    disabled: busy || empty,
                    onclick: submit,
                    if busy { "Posting…" } else { "Post note" }
                }
            }
        }
    }
}
