//! Scripts and Hooks view: published Lua packages, their immutable revisions, and hook runs.

use dioxus::prelude::*;
use slateyard_model::{Hook, HookRun, ScriptKind, ScriptPackage};

use super::app_client;
use crate::format;
use crate::live;
use crate::state::UiState;

/// Package list, revision inspector, and hooks with recent runs.
#[component]
pub fn ScriptsView(state: Signal<UiState>) -> Element {
    let (scripts, hooks, selected, detail) = {
        let ui = state.read();
        let hooks: Vec<(Hook, Vec<HookRun>)> = ui
            .snapshot
            .hooks
            .iter()
            .map(|hook| {
                (
                    hook.clone(),
                    ui.snapshot.runs_for_hook(&hook.id).cloned().collect(),
                )
            })
            .collect();
        (
            ui.snapshot.scripts.clone(),
            hooks,
            ui.selected_script.clone(),
            ui.script_detail.clone(),
        )
    };
    rsx! {
        div { class: "split",
            div {
                div { class: "section-title", "Packages" }
                if scripts.is_empty() {
                    div { class: "empty", "No packages published yet." }
                } else {
                    div { class: "list",
                        for package in scripts {
                            PackageItem {
                                key: "{package.name}",
                                state,
                                on: selected.as_deref() == Some(package.name.as_str()),
                                package,
                            }
                        }
                    }
                }
                div { class: "section-title", "Hooks" }
                if hooks.is_empty() {
                    div { class: "empty", "No hooks registered." }
                } else {
                    div { class: "list",
                        for (hook, runs) in hooks {
                            HookItem { key: "{hook.id}", hook, runs }
                        }
                    }
                }
            }
            div { class: "inspector",
                if let Some(detail) = detail {
                    h2 { "{detail.revision.name}@{detail.revision.revision}" }
                    div { class: "meta",
                        span { class: "badge badge-muted", "{kind_label(detail.revision.kind)}" }
                        span { "by {detail.revision.author}" }
                        span { "latest @{detail.package.latest_revision}" }
                    }
                    div { class: "kv",
                        span { class: "k", "digest" }
                        span { class: "v", "{detail.revision.digest}" }
                        span { class: "k", "requires" }
                        span { class: "v",
                            if detail.revision.dependencies.is_empty() {
                                "nothing"
                            }
                            for dependency in detail.revision.dependencies.iter() {
                                div { key: "{dependency.name}",
                                    "{dependency.name}@{dependency.revision} · {format::short_hash(&dependency.digest)}"
                                }
                            }
                        }
                    }
                    pre { class: "source", "{detail.revision.source}" }
                } else if selected.is_some() {
                    div { class: "empty", "Loading revision…" }
                } else {
                    div { class: "empty", "Pick a package to inspect its immutable source." }
                }
            }
        }
    }
}

const fn kind_label(kind: ScriptKind) -> &'static str {
    match kind {
        ScriptKind::Runnable => "Runnable",
        ScriptKind::Library => "Library",
    }
}

/// One package; clicking loads its latest revision.
#[component]
fn PackageItem(state: Signal<UiState>, package: ScriptPackage, on: bool) -> Element {
    let name = package.name.clone();
    rsx! {
        div {
            class: if on { "list-item on" } else { "list-item" },
            onclick: move |_| inspect_script(state, name.clone()),
            span { class: "mono", "{package.name}" }
            span { class: "meta",
                span { class: "badge badge-muted", "{kind_label(package.kind)}" }
                span { class: "mono", "@{package.latest_revision}" }
            }
        }
    }
}

/// Load the latest revision of `name` into the inspector.
fn inspect_script(mut state: Signal<UiState>, name: String) {
    let Some(board) = state.peek().selected_board.clone() else {
        return;
    };
    {
        let mut ui = state.write();
        ui.selected_script = Some(name.clone());
        ui.script_detail = None;
    }
    let client = app_client();
    spawn(async move {
        let lookup = name.clone();
        let result = live::fetch(client, move |client| {
            client.get_script(Some(&board), &lookup, None)
        })
        .await;
        let mut ui = state.write();
        if ui.selected_script.as_deref() != Some(name.as_str()) {
            return;
        }
        match result {
            Ok(detail) => ui.script_detail = Some(detail),
            Err(error) => ui.notice = Some(format!("Cannot load {name}: {error}")),
        }
    });
}

/// One hook with its pinned revision, approver, and recent runs.
#[component]
fn HookItem(hook: Hook, runs: Vec<HookRun>) -> Element {
    let digest = format::short_hash(&hook.script_digest).to_owned();
    rsx! {
        div { class: "list-item static",
            div {
                span { class: "mono", "{hook.name}" }
                if !hook.enabled {
                    span { class: "badge badge-muted", " disabled" }
                }
            }
            div { class: "meta",
                span { class: "badge badge-open", "{hook.event_kind}" }
                span { class: "mono", title: "{hook.script_digest}", "{hook.script_name}@{hook.script_revision} · {digest}" }
                if let Some(channel) = &hook.channel_filter {
                    span { "#{channel}" }
                }
                span { "approved by {hook.approved_by}" }
            }
            if runs.is_empty() {
                div { class: "run", "No runs yet." }
            } else {
                div { class: "runs",
                    for run in runs {
                        div { key: "{run.id}", class: "run",
                            span { class: "badge {format::hook_run_class(&run.status)}", "{run.status}" }
                            span { class: "mono", "event #{run.event_seq}" }
                            span { "{run.mutations_applied} mutations" }
                            if let Some(error) = &run.error {
                                span { class: "err", "{error}" }
                            }
                        }
                    }
                }
            }
        }
    }
}
