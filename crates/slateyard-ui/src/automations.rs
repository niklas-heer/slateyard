//! Display-independent logic of the Automations view: starter catalog status, the action a
//! hook or schedule button performs, and dry-run previews.

use slateyard_client::{AddHookParams, AddScheduleParams, ScriptRun};
use slateyard_model::{
    APPROVAL_PENDING, Hook, ProposedMutation, STARTER_AUTOMATIONS, Schedule, ScheduleMode,
    ScheduleSpec, StarterAutomation, StarterKind,
};

/// Whether a starter automation is set up as a workspace hook or schedule.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StarterStatus {
    /// A manual script: run it by hand, nothing to enable.
    Manual,
    /// At least one live workspace hook or schedule runs it, and none waits for approval.
    Active,
    /// A workspace registration waits for an operator to approve it.
    PendingApproval,
    /// Registered, but every registration is disabled or paused.
    Paused,
    /// No hook or schedule runs it yet.
    NotEnabled,
}

impl StarterStatus {
    /// Badge text and CSS modifier.
    #[must_use]
    pub const fn badge(self) -> (&'static str, &'static str) {
        match self {
            Self::Manual => ("manual", "badge-muted"),
            Self::Active => ("active", "badge-done"),
            Self::PendingApproval => ("pending approval", "badge-warn"),
            Self::Paused => ("paused", "badge-muted"),
            Self::NotEnabled => ("not enabled", "badge-muted"),
        }
    }
}

/// Badge text for a starter kind.
#[must_use]
pub const fn starter_kind_label(kind: StarterKind) -> &'static str {
    match kind {
        StarterKind::Manual => "Manual",
        StarterKind::Hook => "Hook",
        StarterKind::Schedule => "Schedule",
    }
}

/// Registration of a starter automation, by the workspace hooks or schedules that pin it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StarterTrigger {
    /// Manual script; nothing to register.
    None,
    /// The workspace hook its button acts on, if any.
    Hook(Option<Hook>),
    /// The workspace schedule its button acts on, if any.
    Schedule(Option<Schedule>),
}

impl StarterTrigger {
    /// Name and scope of the registration the card's button acts on, such as
    /// `std-result_gate (workspace)`.
    #[must_use]
    pub fn target_label(&self) -> Option<String> {
        let (name, board) = match self {
            Self::None | Self::Hook(None) | Self::Schedule(None) => return None,
            Self::Hook(Some(hook)) => (&hook.name, hook.board.as_deref()),
            Self::Schedule(Some(schedule)) => (&schedule.name, schedule.board.as_deref()),
        };
        Some(format!("{name} ({})", board.unwrap_or("workspace")))
    }
}

/// One catalog card of the Automations view.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StarterCard {
    /// Catalog entry.
    pub starter: StarterAutomation,
    /// Current status.
    pub status: StarterStatus,
    /// The registered trigger, for hook and schedule templates.
    pub trigger: StarterTrigger,
    /// Whether a dry-run preview can run (scripts that need no lease proof or event).
    pub previewable: bool,
    /// Whether a committed run is safe from the UI (read-only digests).
    pub runnable: bool,
}

/// Whether `starter` can be previewed with a dry run from the UI.
#[must_use]
pub const fn previewable(starter: &StarterAutomation) -> bool {
    matches!(starter.kind, StarterKind::Schedule)
}

/// Whether `starter` can be run for real from the UI: only read-only digests.
#[must_use]
pub fn runnable(starter: &StarterAutomation) -> bool {
    starter.schedule_mode == Some(ScheduleMode::WorkspaceDigest)
}

/// Status of one registration.
fn registration_status(enabled: bool, approval: &str) -> StarterStatus {
    if approval == APPROVAL_PENDING {
        StarterStatus::PendingApproval
    } else if enabled {
        StarterStatus::Active
    } else {
        StarterStatus::Paused
    }
}

/// Display priority of a status: a pending approval needs the operator first, then a live
/// registration, then a paused one.
const fn priority(status: StarterStatus) -> u8 {
    match status {
        StarterStatus::PendingApproval => 0,
        StarterStatus::Active => 1,
        StarterStatus::Paused => 2,
        StarterStatus::Manual | StarterStatus::NotEnabled => 3,
    }
}

/// The registration a starter card shows and acts on: the one whose status ranks highest,
/// so the button always targets what the badge describes.
fn pick<T: Clone>(
    registrations: impl Iterator<Item = (StarterStatus, T)>,
) -> (StarterStatus, Option<T>) {
    registrations
        .min_by_key(|(status, _)| priority(*status))
        .map_or((StarterStatus::NotEnabled, None), |(status, target)| {
            (status, Some(target))
        })
}

/// Status of one starter given the registered hooks and schedules.
#[must_use]
pub fn starter_card(
    starter: StarterAutomation,
    hooks: &[Hook],
    schedules: &[Schedule],
) -> StarterCard {
    let (status, trigger) = match starter.kind {
        StarterKind::Manual => (StarterStatus::Manual, StarterTrigger::None),
        // Only workspace registrations count: a project-local hook running the same script
        // is not the workspace starter.
        StarterKind::Hook => {
            let (status, target) = pick(
                hooks
                    .iter()
                    .filter(|hook| hook.board.is_none() && hook.script_name == starter.name)
                    .map(|hook| {
                        (
                            registration_status(hook.enabled, &hook.approval_status),
                            hook,
                        )
                    }),
            );
            (status, StarterTrigger::Hook(target.cloned()))
        }
        StarterKind::Schedule => {
            let (status, target) = pick(
                schedules
                    .iter()
                    .filter(|schedule| {
                        schedule.board.is_none()
                            && schedule.script_name.as_deref() == Some(starter.name)
                    })
                    .map(|schedule| {
                        (
                            registration_status(schedule.enabled, &schedule.approval_status),
                            schedule,
                        )
                    }),
            );
            (status, StarterTrigger::Schedule(target.cloned()))
        }
    };
    StarterCard {
        previewable: previewable(&starter),
        runnable: runnable(&starter),
        starter,
        status,
        trigger,
    }
}

/// Catalog cards for every built-in starter, in catalog order.
#[must_use]
pub fn starter_cards(hooks: &[Hook], schedules: &[Schedule]) -> Vec<StarterCard> {
    STARTER_AUTOMATIONS
        .iter()
        .map(|starter| starter_card(*starter, hooks, schedules))
        .collect()
}

/// Name a starter registers under: the package name with dots turned into dashes
/// (`std.result_gate` becomes `std-result_gate`).
#[must_use]
pub fn starter_registration_name(starter: &StarterAutomation) -> String {
    starter.name.replace('.', "-")
}

/// Parameters that register a hook template as a workspace hook.
#[must_use]
pub fn starter_hook_params(starter: &StarterAutomation) -> Option<AddHookParams> {
    let event_kind = starter.event_kind?;
    Some(AddHookParams {
        board: None,
        name: starter_registration_name(starter),
        script_name: starter.name.to_owned(),
        script_revision: None,
        event_kind: event_kind.to_owned(),
        channel_filter: None,
        board_filter: Vec::new(),
        card_type_filter: starter.card_type_filter.map(str::to_owned),
        label_filter: None,
    })
}

/// Parameters that register a schedule template as a workspace schedule.
#[must_use]
pub fn starter_schedule_params(starter: &StarterAutomation) -> Option<AddScheduleParams> {
    let cron = starter.cron?;
    Some(AddScheduleParams {
        board: None,
        name: starter_registration_name(starter),
        every_secs: None,
        cron: Some(cron.to_owned()),
        timezone: Some("local".to_owned()),
        script_name: Some(starter.name.to_owned()),
        script_revision: None,
        mode: starter.schedule_mode,
    })
}

/// What the toggle button of a hook or schedule does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TriggerAction {
    /// Button label.
    pub label: &'static str,
    /// Value passed to `set_hook_enabled` or `set_schedule_enabled`.
    pub enable: bool,
    /// Whether the button approves a pending proposal (needs an operator).
    pub approves: bool,
}

/// Toggle action of a hook.
#[must_use]
pub fn hook_action(hook: &Hook) -> TriggerAction {
    toggle(hook.enabled, &hook.approval_status, "Enable", "Disable")
}

/// Toggle action of a schedule.
#[must_use]
pub fn schedule_action(schedule: &Schedule) -> TriggerAction {
    toggle(
        schedule.enabled,
        &schedule.approval_status,
        "Resume",
        "Pause",
    )
}

fn toggle(enabled: bool, approval: &str, on: &'static str, off: &'static str) -> TriggerAction {
    if approval == APPROVAL_PENDING {
        TriggerAction {
            label: "Approve",
            enable: true,
            approves: true,
        }
    } else if enabled {
        TriggerAction {
            label: off,
            enable: false,
            approves: false,
        }
    } else {
        TriggerAction {
            label: on,
            enable: true,
            approves: false,
        }
    }
}

/// Human cadence of a schedule, such as `every 15m 00s` or `cron 0 9 * * * (local)`.
#[must_use]
pub fn cadence(spec: &ScheduleSpec) -> String {
    match spec {
        ScheduleSpec::Every { seconds } => {
            format!(
                "every {}",
                crate::format::duration_ms(seconds.saturating_mul(1_000))
            )
        }
        ScheduleSpec::Cron { expr, timezone } => format!("cron {expr} ({timezone})"),
    }
}

/// One-line description of a proposed mutation.
#[must_use]
pub fn describe_mutation(mutation: &ProposedMutation) -> String {
    match mutation {
        ProposedMutation::PostCard {
            thread, card_type, ..
        } => format!("post a {card_type} card on #{thread}"),
        ProposedMutation::AddLabel { thread, label } => format!("label #{thread} {label}"),
        ProposedMutation::RemoveLabel { thread, label } => {
            format!("remove label {label} from #{thread}")
        }
        ProposedMutation::RenewLease { thread, .. } => format!("renew the lease on #{thread}"),
        ProposedMutation::ReleaseLease { thread, done, .. } => {
            if *done {
                format!("release #{thread} as done")
            } else {
                format!("release the lease on #{thread}")
            }
        }
    }
}

/// Result of a Preview or Run from the Automations view.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AutomationPreview {
    /// Package address that ran.
    pub script: String,
    /// Revision that ran.
    pub revision: u32,
    /// Project the run used as its context.
    pub board: String,
    /// Whether this was a dry run that wrote nothing.
    pub dry_run: bool,
    /// Proposed (or committed) mutations, described.
    pub mutations: Vec<String>,
    /// Mutations committed (zero for a dry run).
    pub mutations_applied: u32,
    /// Pretty-printed JSON result of the script.
    pub result: String,
}

impl AutomationPreview {
    /// Build the preview from a script run on `board`.
    #[must_use]
    pub fn from_run(board: &str, run: &ScriptRun) -> Self {
        Self {
            script: run.name.clone(),
            revision: run.revision,
            board: board.to_owned(),
            dry_run: run.dry_run,
            mutations: run.plan.mutations.iter().map(describe_mutation).collect(),
            mutations_applied: run.mutations_applied,
            result: pretty_json(&run.plan.result),
        }
    }
}

/// Pretty-print JSON, falling back to compact text.
#[must_use]
pub fn pretty_json(value: &serde_json::Value) -> String {
    serde_json::to_string_pretty(value).unwrap_or_else(|_| value.to_string())
}

/// The leading `--` comment block of a Lua source as readable prose.
///
/// Returns `None` when the source does not open with one. Blank lines before the block are
/// skipped; a blank comment line keeps its paragraph break; the block ends at the first line
/// that is not a line comment.
#[must_use]
pub fn doc_summary(source: &str) -> Option<String> {
    let mut lines: Vec<&str> = Vec::new();
    for line in source.lines().map(str::trim) {
        if lines.is_empty() && line.is_empty() {
            continue;
        }
        let Some(comment) = line.strip_prefix("--") else {
            break;
        };
        // A block comment (`--[[`) is not a line comment.
        if comment.starts_with("[[") || comment.starts_with("[=") {
            break;
        }
        let comment = comment.trim_start_matches('-');
        lines.push(comment.strip_prefix(' ').unwrap_or(comment).trim_end());
    }
    let summary = lines.join("\n").trim().to_owned();
    (!summary.is_empty()).then_some(summary)
}

/// Fields of the inspector's Run function form.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RunForm {
    /// Project to run against; empty picks the default project.
    pub project: String,
    /// JSON arguments; blank means `{}`.
    pub args: String,
    /// Inline parse or run error.
    pub error: Option<String>,
    /// Whether a run is in flight.
    pub running: bool,
}

/// Parse the Run function form's JSON arguments. Blank input is `{}`.
///
/// # Errors
/// Returns a short message naming the line and column of invalid JSON.
pub fn parse_run_args(text: &str) -> Result<serde_json::Value, String> {
    if text.trim().is_empty() {
        return Ok(serde_json::json!({}));
    }
    serde_json::from_str(text).map_err(|error| {
        format!(
            "Arguments must be JSON (line {}, column {}): {error}",
            error.line(),
            error.column()
        )
    })
}

/// The project a function runs against: a project-local package always runs in its own
/// project; a workspace package runs in the project picked in the form, else `fallback`.
#[must_use]
pub fn run_target(
    package_board: Option<&str>,
    picked: &str,
    fallback: Option<&str>,
) -> Option<String> {
    let picked = picked.trim();
    package_board
        .or_else(|| (!picked.is_empty()).then_some(picked))
        .or(fallback)
        .map(str::to_owned)
}

#[cfg(test)]
mod tests {
    use slateyard_model::{APPROVAL_APPROVED, ThreadNumber};

    use super::*;

    #[test]
    fn toggles_cover_pending_enabled_and_paused() {
        let approve = toggle(false, APPROVAL_PENDING, "Enable", "Disable");
        assert_eq!(approve.label, "Approve");
        assert!(approve.enable && approve.approves);
        let off = toggle(true, APPROVAL_APPROVED, "Resume", "Pause");
        assert_eq!(off.label, "Pause");
        assert!(!off.enable);
        let on = toggle(false, APPROVAL_APPROVED, "Resume", "Pause");
        assert_eq!(on.label, "Resume");
        assert!(on.enable && !on.approves);
    }

    #[test]
    fn starter_params_follow_the_catalog() {
        let gate = STARTER_AUTOMATIONS
            .iter()
            .find(|starter| starter.name == "std.review_flag")
            .copied()
            .unwrap();
        let hook = starter_hook_params(&gate).unwrap();
        assert_eq!(hook.name, "std-review_flag");
        assert_eq!(hook.event_kind, "card.posted");
        assert_eq!(hook.card_type_filter.as_deref(), Some("result"));
        assert!(hook.board.is_none());
        assert!(starter_schedule_params(&gate).is_none());

        let digest = STARTER_AUTOMATIONS
            .iter()
            .find(|starter| starter.name == "std.maintenance_digest")
            .copied()
            .unwrap();
        let schedule = starter_schedule_params(&digest).unwrap();
        assert_eq!(schedule.cron.as_deref(), Some("0 8 * * 1"));
        assert_eq!(schedule.mode, Some(ScheduleMode::WorkspaceDigest));
        assert!(runnable(&digest) && previewable(&digest));
    }

    #[test]
    fn run_form_parses_arguments_and_picks_a_project() {
        assert_eq!(parse_run_args("  "), Ok(serde_json::json!({})));
        assert_eq!(
            parse_run_args(r#"{"thread": 4}"#),
            Ok(serde_json::json!({"thread": 4}))
        );
        let error = parse_run_args("{thread: 4}").unwrap_err();
        assert!(
            error.starts_with("Arguments must be JSON (line 1, column 2)"),
            "{error}"
        );
        assert_eq!(
            run_target(Some("api"), "web", Some("x")),
            Some("api".to_owned())
        );
        assert_eq!(run_target(None, " web ", Some("x")), Some("web".to_owned()));
        assert_eq!(run_target(None, "", Some("x")), Some("x".to_owned()));
        assert_eq!(run_target(None, "", None), None);
    }

    #[test]
    fn mutations_and_cadence_read_naturally() {
        let thread = ThreadNumber::new(4).unwrap();
        assert_eq!(
            describe_mutation(&ProposedMutation::AddLabel {
                thread,
                label: "stale".to_owned()
            }),
            "label #4 stale"
        );
        assert_eq!(
            cadence(&ScheduleSpec::Every { seconds: 900 }),
            "every 15m 00s"
        );
        assert_eq!(
            cadence(&ScheduleSpec::Cron {
                expr: "0 9 * * *".to_owned(),
                timezone: "UTC".to_owned()
            }),
            "cron 0 9 * * * (UTC)"
        );
    }
}
