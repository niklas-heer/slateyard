//! Small shared view pieces.

use dioxus::prelude::*;
use slateyard_model::ThreadState;

use crate::format;
use crate::state::Countdown;

/// Draining lease countdown bar (amber below 3 minutes, red below 1 minute).
#[component]
pub fn LeaseBar(countdown: Countdown) -> Element {
    let class = countdown.urgency().css_class();
    let percent = countdown.percent();
    let text = format::duration_ms(countdown.remaining_ms);
    rsx! {
        div { class: "lease",
            div { class: "lease-track",
                div { class: "lease-fill {class}", style: "width: {percent}%" }
            }
            span { class: "lease-time {class}", "{text}" }
        }
    }
}

/// Thread lifecycle badge.
#[component]
pub fn StateBadge(state: ThreadState) -> Element {
    let (text, class) = format::thread_state_badge(state);
    rsx! {
        span { class: "badge {class}", "{text}" }
    }
}

/// Label pills.
#[component]
pub fn Labels(labels: Vec<String>) -> Element {
    rsx! {
        for label in labels {
            span { key: "{label}", class: "label", "{label}" }
        }
    }
}
