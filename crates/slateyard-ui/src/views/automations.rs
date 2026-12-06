//! Automations view: the built-in starter catalog, every hook and schedule with approval and
//! circuit-breaker state, and the function and script library with its revision inspector
//! and a form to run (or dry-run) any runnable package with JSON arguments.

use dioxus::prelude::*;
use serde_json::json;
use slateyard_client::{RunScriptParams, SlateyardClient};
use slateyard_model::{
    APPROVAL_PENDING, Hook, HookRun, STD_SCRIPT_PREFIX, Schedule, ScheduleRun, ScriptKind,
    ScriptPackage, StarterKind,
};

use super::widgets::ScopeBadge;
use super::{app_client, refresh_trigger};
use crate::automations::{
    self, AutomationPreview, RunForm, StarterCard, StarterStatus, StarterTrigger, TriggerAction,
};
use crate::format;
use crate::live;
use crate::state::{ScriptKey, UiState};

/// Most runs listed under one hook or schedule: enough for a full fan-out slot across every
/// project.
const RECENT_RUNS: usize = 15;

/// Starter catalog, triggers, and script library.
#[component]
pub fn AutomationsView(state: Signal<UiState>) -> Element {
    let page = {
        let ui = state.read();
        let hooks: Vec<(Hook, Vec<HookRun>)> = ui
            .visible_hooks()
            .into_iter()
            .map(|hook| {
                let runs = ui
                    .snapshot
                    .runs_for_hook(&hook.id)
                    .take(RECENT_RUNS)
                    .cloned()
                    .collect();
                (hook.clone(), runs)
            })
            .collect();
        let schedules: Vec<(Schedule, Vec<ScheduleRun>)> = ui
            .visible_schedules()
            .into_iter()
            .map(|schedule| {
                let runs = ui
                    .snapshot
                    .runs_for_schedule(&schedule.id)
                    .take(RECENT_RUNS)
                    .cloned()
                    .collect();
                (schedule.clone(), runs)
            })
            .collect();
        AutomationsPage {
            starters: ui.starter_cards(),
            hooks,
            schedules,
            scripts: ui.visible_scripts().into_iter().cloned().collect(),
            selected: ui.selected_script.clone(),
            detail: ui.script_detail.clone(),
            preview: ui.preview_result.clone(),
            pending: ui.pending_approval_count(),
            context: ui.context_project(),
            projects: ui
                .snapshot
                .boards
                .iter()
                .map(|board| board.name.clone())
                .collect(),
            form: ui.run_form.clone(),
        }
    };
    // A run of the inspected package shows its result inside the inspector instead.
    let inspected = page.detail.as_ref().map(|detail| detail.package.address());
    let (top_preview, inspector_preview) = match page.preview.clone() {
        Some(preview) if inspected.as_ref() == Some(&preview.script) => (None, Some(preview)),
        other => (other, None),
    };
    let context_label = page
        .context
        .clone()
        .unwrap_or_else(|| "no project yet".to_owned());
    rsx! {
        if page.pending > 0 {
            div { class: "callout warn",
                span { class: "msg",
                    "Agents proposed hooks or schedules that wait for you. Approving needs the operator (the daemon's local user)."
                }
                span { class: "count hot", "{page.pending}" }
            }
        }
        section {
            div { class: "section-head",
                div { class: "section-title", "Recommended automations" }
                span { class: "meta", "Previews and runs use project {context_label}" }
            }
            div { class: "starter-grid",
                for card in page.starters {
                    StarterCardView { key: "{card.starter.name}", state, card }
                }
            }
        }
        if let Some(preview) = top_preview {
            PreviewBox { state, preview }
        }
        section {
            div { class: "section-title", "Triggers" }
            div { class: "trigger-cols",
                div {
                    div { class: "subsection-title", "Hooks" }
                    if page.hooks.is_empty() {
                        div { class: "empty small", "No hooks in these projects." }
                    } else {
                        div { class: "list",
                            for (hook, runs) in page.hooks {
                                HookItem { key: "{hook.id}", state, hook, runs }
                            }
                        }
                    }
                }
                div {
                    div { class: "subsection-title", "Schedules" }
                    if page.schedules.is_empty() {
                        div { class: "empty small", "No schedules in these projects." }
                    } else {
                        div { class: "list",
                            for (schedule, runs) in page.schedules {
                                ScheduleItem { key: "{schedule.id}", state, schedule, runs }
                            }
                        }
                    }
                }
            }
        }
        section {
            div { class: "section-title", "Functions & Script Library" }
            div { class: "split",
                div {
                    if page.scripts.is_empty() {
                        div { class: "empty small", "No packages match." }
                    } else {
                        div { class: "list",
                            for package in page.scripts {
                                PackageItem {
                                    key: "{package.id}",
                                    state,
                                    on: page.selected.as_ref() == Some(&ScriptKey::of(&package)),
                                    package,
                                }
                            }
                        }
                    }
                }
                Inspector {
                    state,
                    selected: page.selected,
                    detail: page.detail,
                    preview: inspector_preview,
                    projects: page.projects,
                    context: page.context,
                    form: page.form,
                }
            }
        }
    }
}

/// Data the Automations view renders, read in one borrow of the state.
struct AutomationsPage {
    starters: Vec<StarterCard>,
    hooks: Vec<(Hook, Vec<HookRun>)>,
    schedules: Vec<(Schedule, Vec<ScheduleRun>)>,
    scripts: Vec<ScriptPackage>,
    selected: Option<ScriptKey>,
    detail: Option<slateyard_client::ScriptDetail>,
    preview: Option<AutomationPreview>,
    pending: usize,
    context: Option<String>,
    projects: Vec<String>,
    form: RunForm,
}

/// One starter catalog card with its status and actions.
#[component]
fn StarterCardView(state: Signal<UiState>, card: StarterCard) -> Element {
    let starter = card.starter;
    let (status_text, status_class) = card.status.badge();
    let kind = automations::starter_kind_label(starter.kind);
    let toggle = starter_toggle(&card);
    let recommended = match (starter.event_kind, starter.card_type_filter, starter.cron) {
        (Some(event), Some(card_type), _) => format!("on {event} ({card_type} cards)"),
        (Some(event), None, _) => format!("on {event}"),
        (None, _, Some(cron)) => format!("cron {cron}"),
        (None, _, None) => "run by an agent with its lease".to_owned(),
    };
    let target = card.trigger.target_label();
    let card_for_toggle = card.clone();
    let name = starter.name;
    rsx! {
        div { class: "starter-card",
            div { class: "starter-head",
                span { class: "mono starter-name", "{starter.name}" }
                span { class: "badge badge-open", "{kind}" }
                span { class: "badge {status_class}", "{status_text}" }
            }
            div { class: "starter-title", "{starter.title}" }
            div { class: "starter-desc", "{starter.description}" }
            div { class: "meta", "{recommended}" }
            if let Some(target) = target {
                div { class: "meta", "registered as {target}" }
            }
            div { class: "actions",
                if let Some((label, enable)) = toggle {
                    button {
                        class: if enable { "btn small primary" } else { "btn small" },
                        onclick: move |_| apply_starter(state, card_for_toggle.clone(), enable),
                        "{label}"
                    }
                }
                if card.previewable {
                    button {
                        class: "btn small",
                        title: "Dry run: shows the proposed plan and writes nothing",
                        onclick: move |_| run_script(state, None, name.to_owned(), true),
                        "Preview"
                    }
                }
                if card.runnable {
                    button {
                        class: "btn small",
                        title: "Read-only digest: commits no changes",
                        onclick: move |_| run_script(state, None, name.to_owned(), false),
                        "Run"
                    }
                }
            }
        }
    }
}

/// Label and target of a starter's enable button, if it has one.
fn starter_toggle(card: &StarterCard) -> Option<(&'static str, bool)> {
    let pausable = card.starter.kind == StarterKind::Schedule;
    match card.status {
        StarterStatus::Manual => None,
        StarterStatus::NotEnabled => Some(("Enable", true)),
        StarterStatus::PendingApproval => Some(("Approve", true)),
        StarterStatus::Paused => Some((if pausable { "Resume" } else { "Enable" }, true)),
        StarterStatus::Active => Some((if pausable { "Pause" } else { "Disable" }, false)),
    }
}

/// Register a starter (as a workspace hook or schedule) or toggle its registration.
fn apply_starter(mut state: Signal<UiState>, card: StarterCard, enable: bool) {
    let client = app_client();
    let trigger = refresh_trigger();
    let starter = card.starter;
    spawn(async move {
        let result = live::fetch(client, move |client| match card.trigger {
            StarterTrigger::None => Ok("nothing to enable".to_owned()),
            StarterTrigger::Hook(Some(hook)) => client
                .set_hook_enabled(hook.board.as_deref(), &hook.name, enable)
                .map(|hook| hook_outcome(&hook)),
            StarterTrigger::Hook(None) => automations::starter_hook_params(&starter).map_or_else(
                || Ok("no hook template".to_owned()),
                |params| client.add_hook(params).map(|hook| hook_outcome(&hook)),
            ),
            StarterTrigger::Schedule(Some(schedule)) => client
                .set_schedule_enabled(schedule.board.as_deref(), &schedule.name, enable)
                .map(|schedule| schedule_outcome(&schedule)),
            StarterTrigger::Schedule(None) => automations::starter_schedule_params(&starter)
                .map_or_else(
                    || Ok("no schedule template".to_owned()),
                    |params| {
                        client
                            .add_schedule(params)
                            .map(|schedule| schedule_outcome(&schedule))
                    },
                ),
        })
        .await;
        state.write().notice = Some(match result {
            Ok(outcome) => format!("{}: {outcome}", starter.name),
            Err(error) => format!("{}: {error}", starter.name),
        });
        trigger.request();
    });
}

fn hook_outcome(hook: &Hook) -> String {
    if hook.approval_status == APPROVAL_PENDING {
        format!("hook {} waits for operator approval", hook.name)
    } else if hook.enabled {
        format!("hook {} is enabled", hook.name)
    } else {
        format!("hook {} is disabled", hook.name)
    }
}

fn schedule_outcome(schedule: &Schedule) -> String {
    if schedule.approval_status == APPROVAL_PENDING {
        format!("schedule {} waits for operator approval", schedule.name)
    } else if schedule.enabled {
        format!("schedule {} is running", schedule.name)
    } else {
        format!("schedule {} is paused", schedule.name)
    }
}

/// Run (or dry-run) a package in a project context and show the result in the preview box.
/// `board` is the package's own project for a local package, else the context project.
fn run_script(mut state: Signal<UiState>, board: Option<String>, address: String, dry_run: bool) {
    let Some(board) = board.or_else(|| state.peek().context_project()) else {
        state.write().notice = Some("Register a project before running a script.".to_owned());
        return;
    };
    let client: SlateyardClient = app_client();
    let trigger = refresh_trigger();
    spawn(async move {
        let params = RunScriptParams {
            board: board.clone(),
            name: address.clone(),
            revision: None,
            args: json!({}),
            proof: None,
            dry_run,
        };
        let result = live::fetch(client, move |client| client.run_script(params)).await;
        let mut ui = state.write();
        match result {
            Ok(run) => ui.preview_result = Some(AutomationPreview::from_run(&board, &run)),
            Err(error) => ui.notice = Some(format!("{address} on {board}: {error}")),
        }
        drop(ui);
        if !dry_run {
            trigger.request();
        }
    });
}

/// Result of the last Preview or Run.
#[component]
fn PreviewBox(state: Signal<UiState>, preview: AutomationPreview) -> Element {
    let mode = if preview.dry_run {
        "dry run, nothing written"
    } else {
        "committed"
    };
    rsx! {
        section { class: "preview-box",
            div { class: "preview-head",
                span { class: "mono", "{preview.script}@{preview.revision}" }
                span { class: "scope project", "{preview.board}" }
                span { class: if preview.dry_run { "badge badge-open" } else { "badge badge-done" }, "{mode}" }
                div { class: "spacer" }
                button { class: "btn small", onclick: move |_| state.write().preview_result = None, "Close" }
            }
            div { class: "subsection-title", "Mutations" }
            if preview.mutations.is_empty() {
                div { class: "meta", "No mutations proposed." }
            } else {
                ul { class: "mutations",
                    for (index, mutation) in preview.mutations.iter().enumerate() {
                        li { key: "{index}", "{mutation}" }
                    }
                }
            }
            if !preview.dry_run {
                div { class: "meta", "{preview.mutations_applied} mutations applied" }
            }
            div { class: "subsection-title", "Result" }
            pre { class: "json", "{preview.result}" }
        }
    }
}

/// Toggle a hook (`board: None` for a workspace hook).
fn toggle_hook(mut state: Signal<UiState>, board: Option<String>, name: String, enable: bool) {
    let client = app_client();
    let trigger = refresh_trigger();
    spawn(async move {
        let lookup = name.clone();
        let result = live::fetch(client, move |client| {
            client.set_hook_enabled(board.as_deref(), &lookup, enable)
        })
        .await;
        state.write().notice = Some(match result {
            Ok(hook) => hook_outcome(&hook),
            Err(error) => format!("hook {name}: {error}"),
        });
        trigger.request();
    });
}

/// Toggle a schedule (`board: None` for a workspace schedule).
fn toggle_schedule(mut state: Signal<UiState>, board: Option<String>, name: String, enable: bool) {
    let client = app_client();
    let trigger = refresh_trigger();
    spawn(async move {
        let lookup = name.clone();
        let result = live::fetch(client, move |client| {
            client.set_schedule_enabled(board.as_deref(), &lookup, enable)
        })
        .await;
        state.write().notice = Some(match result {
            Ok(schedule) => schedule_outcome(&schedule),
            Err(error) => format!("schedule {name}: {error}"),
        });
        trigger.request();
    });
}

/// Approval badge of a hook or schedule.
#[component]
fn ApprovalBadge(status: String) -> Element {
    let class = if status == APPROVAL_PENDING {
        "badge badge-warn"
    } else {
        "badge badge-done"
    };
    rsx! {
        span { class: "{class}", "{status}" }
    }
}

/// The toggle button of a hook or schedule.
#[component]
fn ActionButton(action: TriggerAction, onclick: EventHandler<MouseEvent>) -> Element {
    let class = if action.approves {
        "btn small primary"
    } else {
        "btn small"
    };
    let title = if action.approves {
        "Approve and enable (operator only)"
    } else {
        ""
    };
    rsx! {
        button { class: "{class}", title: "{title}", onclick: move |event| onclick.call(event), "{action.label}" }
    }
}

/// One hook with its filters, pinned revision, approval, breaker state, and recent runs.
#[component]
fn HookItem(state: Signal<UiState>, hook: Hook, runs: Vec<HookRun>) -> Element {
    let digest = format::short_hash(&hook.script_digest).to_owned();
    let action = automations::hook_action(&hook);
    let board = hook.board.clone();
    let name = hook.name.clone();
    rsx! {
        div { class: "list-item static",
            div { class: "item-head",
                ScopeBadge { board: hook.board.clone() }
                span { class: "mono strong", "{hook.name}" }
                ApprovalBadge { status: hook.approval_status.clone() }
                if !hook.enabled && hook.approval_status != APPROVAL_PENDING {
                    span { class: "badge badge-muted", "disabled" }
                }
                div { class: "spacer" }
                ActionButton {
                    action,
                    onclick: move |_| toggle_hook(state, board.clone(), name.clone(), action.enable),
                }
            }
            div { class: "meta",
                span { class: "badge badge-open", "{hook.event_kind}" }
                if let Some(card_type) = &hook.card_type_filter {
                    span { class: "pill neutral", "card {card_type}" }
                }
                if let Some(label) = &hook.label_filter {
                    span { class: "pill neutral", "label {label}" }
                }
                if let Some(channel) = &hook.channel_filter {
                    span { "#{channel}" }
                }
                if !hook.board_filter.is_empty() {
                    span { "only {hook.board_filter.join(\", \")}" }
                }
                span { class: "mono", title: "{hook.script_digest}", "{hook.script_name}@{hook.script_revision} · {digest}" }
                span { "by {hook.approved_by}" }
            }
            if let Some(reason) = &hook.disabled_reason {
                div { class: "breaker", "Circuit breaker tripped: {reason}" }
            }
            RunList { runs: runs.iter().map(HookRunLine::from).collect::<Vec<_>>() }
        }
    }
}

/// One schedule with cadence, mode, pinned revision, approval, breaker state, runs, and the
/// latest digest output.
#[component]
fn ScheduleItem(state: Signal<UiState>, schedule: Schedule, runs: Vec<ScheduleRun>) -> Element {
    let action = automations::schedule_action(&schedule);
    let board = schedule.board.clone();
    let name = schedule.name.clone();
    let now_ms = format::now_utc_ms();
    let next = if schedule.enabled {
        format::until(schedule.next_run_at_ms, now_ms)
    } else {
        "not scheduled".to_owned()
    };
    let output = runs
        .iter()
        .find_map(|run| run.output.as_ref())
        .map(automations::pretty_json);
    let script = match (&schedule.script_name, schedule.script_revision) {
        (Some(name), Some(revision)) => format!("{name}@{revision}"),
        (Some(name), None) => name.clone(),
        (None, _) => "no script".to_owned(),
    };
    rsx! {
        div { class: "list-item static",
            div { class: "item-head",
                ScopeBadge { board: schedule.board.clone() }
                span { class: "mono strong", "{schedule.name}" }
                ApprovalBadge { status: schedule.approval_status.clone() }
                if !schedule.enabled && schedule.approval_status != APPROVAL_PENDING {
                    span { class: "badge badge-muted", "paused" }
                }
                div { class: "spacer" }
                ActionButton {
                    action,
                    onclick: move |_| toggle_schedule(state, board.clone(), name.clone(), action.enable),
                }
            }
            div { class: "meta",
                span { class: "mono", "{automations::cadence(&schedule.spec)}" }
                span { class: "badge badge-open", "{schedule.mode.as_str()}" }
                span { class: "mono", "{script}" }
                span { "next {next}" }
                if let Some(status) = &schedule.last_run_status {
                    span { class: "badge {format::hook_run_class(status)}", "last {status}" }
                }
            }
            if let Some(error) = &schedule.last_error {
                div { class: "run", span { class: "err", "{error}" } }
            }
            if let Some(reason) = &schedule.disabled_reason {
                div { class: "breaker", "Circuit breaker tripped: {reason}" }
            }
            RunList { runs: runs.iter().map(HookRunLine::from).collect::<Vec<_>>() }
            if let Some(output) = output {
                details { class: "digest",
                    summary { "Latest output" }
                    pre { class: "json", "{output}" }
                }
            }
        }
    }
}

/// One run line shared by hooks and schedules.
#[derive(Debug, Clone, PartialEq, Eq)]
struct HookRunLine {
    id: String,
    status: String,
    seq: String,
    board: Option<String>,
    mutations: u32,
    error: Option<String>,
}

impl From<&HookRun> for HookRunLine {
    fn from(run: &HookRun) -> Self {
        Self {
            id: run.id.to_string(),
            status: run.status.clone(),
            seq: run.event_seq.to_string(),
            board: run.board.clone(),
            mutations: run.mutations_applied,
            error: run.error.clone(),
        }
    }
}

impl From<&ScheduleRun> for HookRunLine {
    fn from(run: &ScheduleRun) -> Self {
        Self {
            id: run.id.to_string(),
            status: run.status.clone(),
            seq: run.event_seq.to_string(),
            board: run.board.clone(),
            mutations: run.mutations_applied,
            error: run.error.clone(),
        }
    }
}

/// Recent runs of a hook or schedule.
#[component]
fn RunList(runs: Vec<HookRunLine>) -> Element {
    if runs.is_empty() {
        return rsx! {
            div { class: "run", "No runs yet." }
        };
    }
    rsx! {
        div { class: "runs",
            for run in runs {
                div { key: "{run.id}", class: "run",
                    span { class: "badge {format::hook_run_class(&run.status)}", "{run.status}" }
                    span { class: "mono", "event #{run.seq}" }
                    if let Some(board) = &run.board {
                        span { class: "scope project", "{board}" }
                    }
                    span { "{run.mutations} mutations" }
                    if let Some(error) = &run.error {
                        span { class: "err", "{error}" }
                    }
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
    let key = ScriptKey::of(&package);
    let address = package.address();
    let builtin = package.board.is_none() && package.name.starts_with(STD_SCRIPT_PREFIX);
    let class = match (on, builtin) {
        (true, _) => "list-item on",
        (false, true) => "list-item builtin",
        (false, false) => "list-item",
    };
    rsx! {
        div {
            class: "{class}",
            onclick: move |_| inspect_script(state, key.clone()),
            span { class: "pkg-name",
                ScopeBadge { board: package.board.clone() }
                span { class: "mono", "{address}" }
            }
            span { class: "meta",
                if builtin {
                    span { class: "badge badge-question", "built-in" }
                }
                span { class: "badge badge-muted", "{kind_label(package.kind)}" }
                span { class: "mono", "@{package.latest_revision}" }
            }
        }
    }
}

/// Load the latest revision of a package into the inspector.
fn inspect_script(mut state: Signal<UiState>, key: ScriptKey) {
    {
        let mut ui = state.write();
        ui.selected_script = Some(key.clone());
        ui.script_detail = None;
        ui.run_form = RunForm::default();
    }
    let client = app_client();
    spawn(async move {
        let board = key.board.clone();
        let address = match &key.board {
            Some(_) => format!("{}{}", slateyard_model::LOCAL_SCRIPT_PREFIX, key.name),
            None => key.name.clone(),
        };
        let lookup = address.clone();
        let result = live::fetch(client, move |client| {
            client.get_script(board.as_deref(), &lookup, None)
        })
        .await;
        let mut ui = state.write();
        if ui.selected_script.as_ref() != Some(&key) {
            return;
        }
        match result {
            Ok(detail) => ui.script_detail = Some(detail),
            Err(error) => ui.notice = Some(format!("Cannot load {address}: {error}")),
        }
    });
}

/// Run (or dry-run) the inspected function with the form's JSON arguments. Errors stay
/// inline in the form; the result opens in the inspector's result panel.
fn run_function(
    mut state: Signal<UiState>,
    package_board: Option<&str>,
    address: String,
    dry_run: bool,
) {
    let (form, fallback) = {
        let ui = state.peek();
        (ui.run_form.clone(), ui.context_project())
    };
    let args = match automations::parse_run_args(&form.args) {
        Ok(args) => args,
        Err(message) => {
            state.write().run_form.error = Some(message);
            return;
        }
    };
    let Some(board) = automations::run_target(package_board, &form.project, fallback.as_deref())
    else {
        state.write().run_form.error =
            Some("Register a project before running a function.".to_owned());
        return;
    };
    {
        let mut ui = state.write();
        ui.run_form.error = None;
        ui.run_form.running = true;
    }
    let client: SlateyardClient = app_client();
    let trigger = refresh_trigger();
    spawn(async move {
        let params = RunScriptParams {
            board: board.clone(),
            name: address.clone(),
            revision: None,
            args,
            proof: None,
            dry_run,
        };
        let result = live::fetch(client, move |client| client.run_script(params)).await;
        let mut ui = state.write();
        ui.run_form.running = false;
        match result {
            Ok(run) => ui.preview_result = Some(AutomationPreview::from_run(&board, &run)),
            Err(error) => ui.run_form.error = Some(format!("{address} on {board}: {error}")),
        }
        drop(ui);
        if !dry_run {
            trigger.request();
        }
    });
}

/// The inspector's Run function form: target project, JSON arguments, Dry run and Run.
#[component]
fn RunFunctionForm(
    state: Signal<UiState>,
    package_board: Option<String>,
    address: String,
    projects: Vec<String>,
    context: Option<String>,
    form: RunForm,
) -> Element {
    let default_label = context.map_or_else(
        || "default project (none yet)".to_owned(),
        |name| format!("default ({name})"),
    );
    let busy = form.running;
    let dry_board = package_board.clone();
    let dry_address = address.clone();
    let fixed = package_board.clone();
    let run_board = package_board;
    rsx! {
        div { class: "run-form",
            div { class: "subsection-title", "Run function" }
            div { class: "run-form-grid",
                label { class: "field",
                    span { "Project" }
                    if let Some(own) = fixed {
                        span { class: "scope project", title: "A project-local function runs in its own project", "{own}" }
                    } else {
                        select {
                            disabled: busy,
                            onchange: move |event: Event<FormData>| state.write().run_form.project = event.value(),
                            option { value: "", selected: form.project.is_empty(), "{default_label}" }
                            for name in projects {
                                option {
                                    key: "{name}",
                                    value: "{name}",
                                    selected: name == form.project,
                                    "{name}"
                                }
                            }
                        }
                    }
                }
                label { class: "field",
                    span { "Arguments (JSON)" }
                    textarea {
                        class: "args",
                        placeholder: "{{}}",
                        value: "{form.args}",
                        disabled: busy,
                        oninput: move |event: Event<FormData>| {
                            let mut ui = state.write();
                            ui.run_form.args = event.value();
                            ui.run_form.error = None;
                        },
                    }
                }
            }
            div { class: "actions",
                button {
                    class: "btn small",
                    disabled: busy,
                    title: "Run the function and check its plan, but commit nothing",
                    onclick: move |_| run_function(state, dry_board.as_deref(), dry_address.clone(), true),
                    "Dry run"
                }
                button {
                    class: "btn small primary",
                    disabled: busy,
                    title: "Run the function and commit its mutations atomically",
                    onclick: move |_| run_function(state, run_board.as_deref(), address.clone(), false),
                    if busy { "Running…" } else { "Run" }
                }
                if let Some(error) = &form.error {
                    span { class: "error-text", "{error}" }
                }
            }
        }
    }
}

/// Immutable revision source, digest, and locked dependencies of the inspected package, its
/// leading doc comment as a summary, and (for a runnable package) the Run function form.
#[component]
fn Inspector(
    state: Signal<UiState>,
    selected: Option<ScriptKey>,
    detail: Option<slateyard_client::ScriptDetail>,
    preview: Option<AutomationPreview>,
    projects: Vec<String>,
    context: Option<String>,
    form: RunForm,
) -> Element {
    let Some(detail) = detail else {
        return rsx! {
            div { class: "inspector",
                if selected.is_some() {
                    div { class: "empty small", "Loading revision…" }
                } else {
                    div { class: "empty small", "Pick a package to inspect its immutable source." }
                }
            }
        };
    };
    let runnable = detail.revision.kind == ScriptKind::Runnable;
    let address = detail.package.address();
    let board = detail.package.board.clone();
    let summary = automations::doc_summary(&detail.revision.source);
    rsx! {
        div { class: "inspector",
            div { class: "item-head",
                h2 { "{address}@{detail.revision.revision}" }
            }
            if let Some(summary) = summary {
                div { class: "doc-summary", "{summary}" }
            }
            div { class: "meta",
                ScopeBadge { board: detail.package.board.clone() }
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
            if runnable {
                RunFunctionForm {
                    state,
                    package_board: board,
                    address,
                    projects,
                    context,
                    form,
                }
            }
            if let Some(preview) = preview {
                PreviewBox { state, preview }
            }
            pre { class: "source", "{detail.revision.source}" }
        }
    }
}
