//! Human-readable and JSON rendering.

use std::fmt::Write as _;

use serde::Serialize;
use slateyard_api::{
    ActiveThreadStatus, ApiError, AttentionItem, DoctorCheck, FleetEvent, FleetThread, Response,
};
use slateyard_model::{
    APPROVAL_PENDING, Board, BoardEvent, Card, CardSchema, Channel, ErrorCode, EventSeq, Hook,
    HookRun, LatchrunAliasRecord, LatchrunExecResult, LatchrunSessionInfo, LeaseAttempt,
    LeaseProof, RunnerKind, Schedule, ScheduleMode, ScheduleRun, ScheduleSpec, ScriptPackage,
    ScriptPlan, ScriptRevision, SessionHandle, SessionState, Thread, ThreadNumber, WorkspaceStats,
    WorktreeBinding,
};

use crate::duration::format_millis;
use crate::error::CliError;

/// Serialize a value as one line of JSON.
pub fn to_json(value: &impl Serialize) -> Result<String, CliError> {
    serde_json::to_string(value)
        .map_err(|error| CliError::new(ErrorCode::Internal, format!("cannot encode JSON: {error}")))
}

/// `{"code": ..., "message": ..., "details": ...}`.
pub fn error_json(error: &ApiError) -> String {
    serde_json::json!({
        "code": error.code,
        "message": error.message,
        "details": error.details,
    })
    .to_string()
}

/// Human-readable error with its stable code and any details.
pub fn error_text(error: &ApiError) -> String {
    let mut text = format!(
        "error[{}]: {}",
        code_name(error.code),
        clean_block(&error.message, "  ")
    );
    if let Some(details) = &error.details {
        // Writing into a `String` cannot fail.
        let _ = write!(text, "\ndetails: {}", compact(details));
    }
    text
}

fn code_name(code: ErrorCode) -> String {
    wire_name(&code)
}

/// The `snake_case` wire spelling of a unit enum variant.
fn wire_name(value: &impl Serialize) -> String {
    match serde_json::to_value(value) {
        Ok(serde_json::Value::String(name)) => name,
        _ => "unknown".to_owned(),
    }
}

/// Escape control characters so text written by agents cannot drive the terminal.
fn clean(text: &str) -> String {
    text.chars()
        .map(|character| {
            if character.is_control() {
                character.escape_default().to_string()
            } else {
                character.to_string()
            }
        })
        .collect()
}

/// Like [`clean`], but keep line breaks and indent continuation lines.
fn clean_block(text: &str, indent: &str) -> String {
    text.lines()
        .map(clean)
        .collect::<Vec<_>>()
        .join(&format!("\n{indent}"))
}

fn compact(value: &serde_json::Value) -> String {
    clean(&value.to_string())
}

fn table(headers: &[&str], rows: &[Vec<String>]) -> String {
    let mut widths: Vec<usize> = headers
        .iter()
        .map(|header| header.chars().count())
        .collect();
    for row in rows {
        for (width, cell) in widths.iter_mut().zip(row) {
            *width = (*width).max(cell.chars().count());
        }
    }
    let header: Vec<String> = headers.iter().map(|header| (*header).to_owned()).collect();
    std::iter::once(&header)
        .chain(rows)
        .map(|row| {
            let line: Vec<String> = row
                .iter()
                .zip(&widths)
                .map(|(cell, &width)| format!("{cell:<width$}"))
                .collect();
            line.join("  ").trim_end().to_owned()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn table_or(empty: &str, headers: &[&str], rows: &[Vec<String>]) -> String {
    if rows.is_empty() {
        empty.to_owned()
    } else {
        table(headers, rows)
    }
}

fn dash(value: Option<String>) -> String {
    value.unwrap_or_else(|| "-".to_owned())
}

/// Human-readable rendering of a successful response.
pub fn response_text(response: &Response) -> String {
    match response {
        Response::Pong {
            instance_id,
            cursor,
        } => format!(
            "daemon running (instance {}, event cursor {cursor})",
            clean(instance_id.as_str())
        ),
        Response::Board {
            board,
            default_channel,
        } => format!(
            "board {} ready (default channel {})",
            clean(&board.name),
            clean(&default_channel.name)
        ),
        Response::Boards { boards } => boards_text(boards),
        Response::Channel { channel } => format!("channel {} ready", clean(&channel.name)),
        Response::Channels { channels } => channels_text(channels),
        Response::Schema { schema } => format!(
            "registered {} revision {} ({})",
            clean(&schema.card_type),
            schema.revision,
            clean(schema.id.as_str())
        ),
        Response::Schemas { schemas } => schemas_text(schemas),
        // Only the number, so `id=$(slateyard thread new ...)` works.
        // An existing thread returned for `--key` prints the same way, so scripts need no branch.
        Response::Thread { thread, .. } => thread.number.to_string(),
        Response::Threads { threads, cursor } => {
            format!("{}\ncursor: {cursor}", threads_text(threads))
        }
        Response::ThreadDetail {
            thread,
            cards,
            attempts,
            cursor,
        } => format!("{}\ncursor: {cursor}", detail_text(thread, cards, attempts)),
        Response::CardPosted {
            card,
            renewed,
            remaining_ms,
        } => posted_text(card, *renewed, *remaining_ms),
        Response::Claimed {
            thread,
            actor,
            proof,
            remaining_ms,
            worktree,
            session,
            ..
        } => claimed_text(
            *thread,
            actor,
            proof,
            *remaining_ms,
            worktree.as_ref(),
            session.as_ref(),
        ),
        Response::Renewed {
            thread,
            remaining_ms,
            ..
        } => format!(
            "renewed thread {thread}: {} remaining",
            format_millis(*remaining_ms)
        ),
        Response::Released { thread, state } => {
            format!("released thread {thread} (state: {})", state.as_str())
        }
        Response::Status {
            cursor,
            active,
            attention,
            latchrun_sessions,
        } => status_response_text(*cursor, active, attention, latchrun_sessions),
        Response::Attach { .. } | Response::SessionMessageSent { .. } => {
            session_response_text(response)
        }
        Response::Event { event } => event_text(event),
        Response::Doctor { .. } | Response::BackupComplete { .. } | Response::ShuttingDown => {
            daemon_response_text(response)
        }
        Response::ScriptChecked { .. }
        | Response::ScriptPublished { .. }
        | Response::Scripts { .. }
        | Response::ScriptDetail { .. }
        | Response::ScriptRan { .. }
        | Response::Hook { .. }
        | Response::Hooks { .. }
        | Response::HookRemoved { .. } => script_response_text(response),
        Response::LatchrunAlias { .. }
        | Response::LatchrunAliases { .. }
        | Response::LatchrunAliasRemoved { .. }
        | Response::LatchrunSessions { .. }
        | Response::LatchrunExecuted { .. } => latchrun_response_text(response),
        Response::Schedule { .. }
        | Response::Schedules { .. }
        | Response::FleetThreads { .. }
        | Response::Events { .. } => fleet_response_text(response),
        Response::WorkspaceStats { stats } => stats_text(stats),
    }
}

/// Text for the daemon maintenance responses; other responses are rendered by
/// [`response_text`].
fn daemon_response_text(response: &Response) -> String {
    match response {
        Response::Doctor { checks } => doctor_text(checks),
        Response::BackupComplete { destination } => {
            format!("backup written to {}", clean(destination))
        }
        Response::ShuttingDown => "daemon shutting down".to_owned(),
        _ => String::new(),
    }
}

/// Text for the runner session responses; other responses are rendered by [`response_text`].
fn session_response_text(response: &Response) -> String {
    match response {
        Response::Attach { thread, attach } => format!(
            "thread {thread}: {} {}",
            clean(&attach.program),
            clean(&attach.args.join(" "))
        ),
        Response::SessionMessageSent { thread, session_id } => format!(
            "sent message to thread {thread} (session {})",
            clean(session_id)
        ),
        _ => String::new(),
    }
}

/// Text for the script and hook responses; other responses are rendered by [`response_text`].
fn script_response_text(response: &Response) -> String {
    match response {
        Response::ScriptChecked {
            name,
            digest,
            dependencies,
            ..
        } => format!(
            "{} passes every publish check\ndigest: {}\nrequires: {}",
            clean(name),
            clean(digest),
            if dependencies.is_empty() {
                "-".to_owned()
            } else {
                dependencies
                    .iter()
                    .map(|name| clean(name))
                    .collect::<Vec<_>>()
                    .join(", ")
            }
        ),
        Response::ScriptPublished { revision, board } => published_text(revision, board.as_deref()),
        Response::Scripts { scripts } => scripts_text(scripts),
        Response::ScriptDetail { package, revision } => script_detail_text(package, revision),
        Response::ScriptRan {
            name,
            revision,
            plan,
            cards_posted,
            dry_run: true,
            ..
        } => dry_run_text(name, *revision, plan, cards_posted),
        Response::ScriptRan {
            name,
            revision,
            plan,
            cards_posted,
            ..
        } => ran_text(name, *revision, plan, cards_posted),
        Response::Hook { hook } => hook_text(hook),
        Response::Hooks { hooks, recent_runs } => hooks_text(hooks, recent_runs),
        Response::HookRemoved { name } => format!("removed hook {}", clean(name)),
        _ => String::new(),
    }
}

/// Text for the schedule and fleet responses; other responses are rendered by
/// [`response_text`].
fn fleet_response_text(response: &Response) -> String {
    match response {
        Response::Schedule { schedule } => schedule_text(schedule),
        Response::Schedules {
            schedules,
            recent_runs,
        } => schedules_text(schedules, recent_runs),
        Response::FleetThreads {
            threads,
            total,
            cursor,
        } => {
            format!(
                "{}\nshowing {} of {total}\ncursor: {cursor}",
                fleet_threads_text(threads),
                threads.len()
            )
        }
        Response::Events { events, cursor } => {
            format!("{}\ncursor: {cursor}", fleet_events_text(events))
        }
        _ => String::new(),
    }
}

/// Text for the Latchrun responses; other responses are rendered by [`response_text`].
fn latchrun_response_text(response: &Response) -> String {
    match response {
        Response::LatchrunAlias { alias } => format!(
            "alias {} runs {} in Latchrun session {} (approved by {})",
            clean(&alias.name),
            argv_text(&alias.argv),
            clean(&alias.session),
            clean(&alias.approved_by)
        ),
        Response::LatchrunAliases { aliases } => aliases_text(aliases),
        Response::LatchrunAliasRemoved { name } => format!("removed alias {}", clean(name)),
        Response::LatchrunSessions { sessions } => latchrun_sessions_text(sessions),
        Response::LatchrunExecuted {
            alias,
            operation_id,
            outcome,
            policy_denied_card,
        } => exec_text(alias, operation_id, outcome, policy_denied_card.as_ref()),
        _ => String::new(),
    }
}

fn status_response_text(
    cursor: EventSeq,
    active: &[ActiveThreadStatus],
    attention: &[AttentionItem],
    sessions: &[LatchrunSessionInfo],
) -> String {
    format!(
        "{}{}\ncursor: {cursor}",
        status_text(active, attention),
        status_sessions_text(sessions)
    )
}

fn argv_text(argv: &[String]) -> String {
    clean(&argv.join(" "))
}

fn aliases_text(aliases: &[LatchrunAliasRecord]) -> String {
    let rows: Vec<_> = aliases
        .iter()
        .map(|alias| {
            vec![
                clean(&alias.name),
                clean(&alias.session),
                dash(alias.worktree_root_prefix.as_deref().map(clean)),
                argv_text(&alias.argv),
            ]
        })
        .collect();
    table_or(
        "no Latchrun aliases",
        &["NAME", "SESSION", "WORKTREE ROOT", "COMMAND"],
        &rows,
    )
}

fn latchrun_sessions_text(sessions: &[LatchrunSessionInfo]) -> String {
    let rows: Vec<_> = sessions
        .iter()
        .map(|session| {
            vec![
                clean(&session.name),
                clean(&session.state),
                if session.unattended { "yes" } else { "no" }.to_owned(),
                clean(&session.command_scope),
                dash(session.cache_expires_at.as_deref().map(clean)),
            ]
        })
        .collect();
    table_or(
        "no Latchrun sessions",
        &["SESSION", "STATE", "UNATTENDED", "SCOPE", "CACHE EXPIRES"],
        &rows,
    )
}

fn status_sessions_text(sessions: &[LatchrunSessionInfo]) -> String {
    if sessions.is_empty() {
        return String::new();
    }
    format!(
        "\n\nLatchrun sessions:\n{}",
        latchrun_sessions_text(sessions)
    )
}

fn exec_text(
    alias: &str,
    operation_id: &str,
    outcome: &LatchrunExecResult,
    denied: Option<&Card>,
) -> String {
    let result = match outcome {
        LatchrunExecResult::Completed { exit_code } => format!("exited with status {exit_code}"),
        LatchrunExecResult::PolicyDenied { reason } => {
            format!("refused by Latchrun policy: {}", clean(reason))
        }
        LatchrunExecResult::UnknownOutcome { reason } => format!(
            "outcome unknown, check Latchrun before retrying: {}",
            clean(reason)
        ),
    };
    let mut text = format!(
        "{} (operation {}) {result}",
        clean(alias),
        clean(operation_id)
    );
    if let Some(card) = denied {
        let _ = write!(
            text,
            "\nposted policy_denied card on thread {}",
            card.thread_number
        );
    }
    text
}

fn dependencies_text(revision: &ScriptRevision) -> String {
    if revision.dependencies.is_empty() {
        return "-".to_owned();
    }
    revision
        .dependencies
        .iter()
        .map(|dependency| format!("{}@{}", clean(&dependency.name), dependency.revision))
        .collect::<Vec<_>>()
        .join(", ")
}

fn published_text(revision: &ScriptRevision, board: Option<&str>) -> String {
    format!(
        "published {} revision {} ({}) for {}\ndigest: {}\nrequires: {}",
        clean(&revision.name),
        revision.revision,
        revision.kind.as_str(),
        owner_text(board),
        clean(&revision.digest),
        dependencies_text(revision)
    )
}

fn scripts_text(scripts: &[ScriptPackage]) -> String {
    let rows: Vec<_> = scripts
        .iter()
        .map(|package| {
            vec![
                clean(&package.address()),
                scope_text(package.board.as_deref()),
                package.kind.as_str().to_owned(),
                package.latest_revision.to_string(),
            ]
        })
        .collect();
    table_or("no scripts", &["NAME", "SCOPE", "KIND", "LATEST"], &rows)
}

fn script_detail_text(package: &ScriptPackage, revision: &ScriptRevision) -> String {
    format!(
        "{} revision {} of {} ({}) by {}\ndigest: {}\nrequires: {}\n\n{}",
        clean(&package.address()),
        revision.revision,
        package.latest_revision,
        package.kind.as_str(),
        clean(&revision.author),
        clean(&revision.digest),
        dependencies_text(revision),
        clean_block(&revision.source.replace('\t', "    "), "")
    )
}

fn dry_run_text(name: &str, revision: u32, plan: &ScriptPlan, cards: &[Card]) -> String {
    let mut text = format!(
        "dry run of {}@{revision}: {} change(s) proposed, nothing written",
        clean(name),
        plan.mutations.len()
    );
    for mutation in &plan.mutations {
        let _ = write!(
            text,
            "\n  {}",
            serde_json::to_value(mutation).map_or_else(|_| "?".to_owned(), |value| compact(&value))
        );
    }
    debug_assert!(cards.is_empty(), "a dry run posts no cards");
    let _ = write!(text, "\nresult: {}", compact(&plan.result));
    text
}

fn ran_text(name: &str, revision: u32, plan: &ScriptPlan, cards: &[Card]) -> String {
    let mut text = format!(
        "ran {}@{revision}: {} change(s) committed, {} card(s) posted",
        clean(name),
        plan.mutations.len(),
        cards.len()
    );
    for card in cards {
        let _ = write!(
            text,
            "\n  [{}] on thread {}  {}",
            clean(&card.card_type),
            card.thread_number,
            card_body(&card.data)
        );
    }
    let _ = write!(text, "\nresult: {}", compact(&plan.result));
    text
}

/// The event filters of a hook, or `None` when it takes every event of its kind.
fn hook_filters(hook: &Hook) -> Option<String> {
    let mut filters = Vec::new();
    if !hook.board_filter.is_empty() {
        let projects: Vec<_> = hook.board_filter.iter().map(|name| clean(name)).collect();
        filters.push(format!("projects {}", projects.join(",")));
    }
    if let Some(channel) = &hook.channel_filter {
        filters.push(format!("channel {}", clean(channel)));
    }
    if let Some(card_type) = &hook.card_type_filter {
        filters.push(format!("card type {}", clean(card_type)));
    }
    if let Some(label) = &hook.label_filter {
        filters.push(format!("label {}", clean(label)));
    }
    (!filters.is_empty()).then(|| filters.join("; "))
}

/// Whether a hook or schedule runs: `on`, `paused`, `pending approval`, or the reason the
/// circuit breaker gave.
fn automation_state(
    enabled: bool,
    approval_status: &str,
    disabled_reason: Option<&str>,
    off: &str,
) -> String {
    if approval_status == APPROVAL_PENDING {
        "pending approval".to_owned()
    } else if enabled {
        "on".to_owned()
    } else {
        disabled_reason.map_or_else(|| off.to_owned(), clean)
    }
}

fn hook_text(hook: &Hook) -> String {
    let filters = hook_filters(hook)
        .map(|filters| format!(" ({filters})"))
        .unwrap_or_default();
    let state = if hook.approval_status == APPROVAL_PENDING {
        format!(
            "proposed by {}; waits for an operator to run `slateyard hook enable {}{}`",
            clean(&hook.approved_by),
            clean(&hook.name),
            if hook.board.is_some() {
                " --project-only"
            } else {
                ""
            }
        )
    } else if hook.enabled {
        format!("approved by {}", clean(&hook.approved_by))
    } else {
        format!(
            "disabled: {}",
            hook.disabled_reason
                .as_deref()
                .map_or_else(|| "by hand".to_owned(), clean)
        )
    };
    format!(
        "hook {} for {} runs {}@{} on {}{filters} ({state})",
        clean(&hook.name),
        owner_text(hook.board.as_deref()),
        clean(&hook.script_name),
        hook.script_revision,
        clean(&hook.event_kind),
    )
}

fn hooks_text(hooks: &[Hook], runs: &[HookRun]) -> String {
    let rows: Vec<_> = hooks
        .iter()
        .map(|hook| {
            vec![
                scope_text(hook.board.as_deref()),
                clean(&hook.name),
                clean(&hook.event_kind),
                dash(hook_filters(hook)),
                format!("{}@{}", clean(&hook.script_name), hook.script_revision),
                automation_state(
                    hook.enabled,
                    &hook.approval_status,
                    hook.disabled_reason.as_deref(),
                    "disabled",
                ),
            ]
        })
        .collect();
    let mut text = table_or(
        "no hooks",
        &["SCOPE", "NAME", "EVENT", "FILTERS", "SCRIPT", "STATE"],
        &rows,
    );
    if !runs.is_empty() {
        let rows: Vec<_> = runs
            .iter()
            .map(|run| {
                let hook = hooks
                    .iter()
                    .find(|hook| hook.id == run.hook_id)
                    .map_or_else(|| clean(run.hook_id.as_str()), |hook| clean(&hook.name));
                vec![
                    hook,
                    run.event_seq.to_string(),
                    clean(&run.status),
                    run.mutations_applied.to_string(),
                    dash(run.error.as_deref().map(clean)),
                ]
            })
            .collect();
        let _ = write!(
            text,
            "\n\nrecent runs:\n{}",
            table(&["HOOK", "EVENT", "STATUS", "CHANGES", "ERROR"], &rows)
        );
    }
    text
}

/// Confirmation after adding or removing a label.
pub fn labels_text(thread: &Thread) -> String {
    let labels = if thread.labels.is_empty() {
        "-".to_owned()
    } else {
        clean(&thread.labels.join(", "))
    };
    format!("thread {} labels: {labels}", thread.number)
}

/// Confirmation after cancelling or reopening a thread.
pub fn thread_change_text(change: &str, thread: &Thread) -> String {
    format!("{change} #{} {}", thread.number, clean(&thread.title))
}

fn boards_text(boards: &[Board]) -> String {
    let rows: Vec<_> = boards
        .iter()
        .map(|board| {
            vec![
                clean(&board.name),
                clean(board.id.as_str()),
                dash(board.repo_root.as_deref().map(clean)),
            ]
        })
        .collect();
    table_or("no boards", &["NAME", "ID", "REPOSITORY"], &rows)
}

fn channels_text(channels: &[Channel]) -> String {
    let rows: Vec<_> = channels
        .iter()
        .map(|channel| {
            vec![
                clean(&channel.name),
                dash(
                    channel
                        .default_schema_id
                        .as_ref()
                        .map(|id| clean(id.as_str())),
                ),
            ]
        })
        .collect();
    table_or("no channels", &["NAME", "DEFAULT SCHEMA"], &rows)
}

fn schemas_text(schemas: &[CardSchema]) -> String {
    let rows: Vec<_> = schemas
        .iter()
        .map(|schema| {
            let scope = if schema.board_id.is_some() {
                "board"
            } else {
                "built-in"
            };
            vec![
                clean(&schema.card_type),
                schema.revision.to_string(),
                scope.to_owned(),
                clean(schema.id.as_str()),
            ]
        })
        .collect();
    table_or("no schemas", &["TYPE", "REVISION", "SCOPE", "ID"], &rows)
}

fn threads_text(threads: &[Thread]) -> String {
    let rows: Vec<_> = threads
        .iter()
        .map(|thread| {
            vec![
                thread.number.to_string(),
                thread.state.as_str().to_owned(),
                clean(&thread.channel_name),
                dash(
                    thread
                        .active_lease
                        .as_ref()
                        .map(|lease| clean(&lease.actor)),
                ),
                clean(&thread.title),
                clean(&thread.labels.join(",")),
            ]
        })
        .collect();
    table_or(
        "no threads",
        &["#", "STATE", "CHANNEL", "ACTOR", "TITLE", "LABELS"],
        &rows,
    )
}

fn detail_text(thread: &Thread, cards: &[Card], attempts: &[LeaseAttempt]) -> String {
    let mut lines = vec![
        format!("#{} {}", thread.number, clean(&thread.title)),
        format!(
            "state: {}   channel: {}   labels: {}",
            thread.state.as_str(),
            clean(&thread.channel_name),
            if thread.labels.is_empty() {
                "-".to_owned()
            } else {
                clean(&thread.labels.join(", "))
            }
        ),
    ];
    if let Some(key) = &thread.external_key {
        lines.push(format!("key: {}", clean(key)));
    }
    match &thread.active_lease {
        Some(lease) => {
            lines.push(format!(
                "lease: {} (epoch {}), {} remaining",
                clean(&lease.actor),
                lease.epoch,
                format_millis(lease.remaining_ms)
            ));
            if let Some(worktree) = &lease.worktree {
                lines.push(format!("worktree: {}", clean(&worktree.path)));
                lines.push(format!("branch: {}", clean(&worktree.branch)));
            }
            if let Some(session) = &lease.session {
                lines.push(format!(
                    "session: {} {}",
                    session.kind.as_str(),
                    clean(&session.session_id)
                ));
                if let Some(link) = &session.link {
                    lines.push(format!("link: {}", clean(link)));
                }
            }
        }
        None => lines.push("lease: none".to_owned()),
    }
    lines.push(format!("cards ({}):", cards.len()));
    for card in cards {
        lines.push(format!(
            "  [{}] {}  {}",
            clean(&card.card_type),
            clean(&card.actor),
            card_body(&card.data)
        ));
    }
    lines.push(format!("attempts ({}):", attempts.len()));
    for attempt in attempts {
        lines.push(format!(
            "  epoch {}  {}  {}  {}",
            attempt.epoch,
            clean(&attempt.actor),
            attempt.disposition.as_str(),
            clean(attempt.attempt_id.as_str())
        ));
    }
    lines.join("\n")
}

/// Show a lone `text` field as prose and everything else as JSON.
fn card_body(data: &serde_json::Value) -> String {
    data.as_object()
        .filter(|object| object.len() == 1)
        .and_then(|object| object.get("text"))
        .and_then(serde_json::Value::as_str)
        .map_or_else(|| compact(data), |text| clean_block(text, "      "))
}

fn posted_text(card: &Card, renewed: bool, remaining_ms: Option<u64>) -> String {
    let lease = match (renewed, remaining_ms) {
        (true, Some(remaining)) => {
            format!(" (lease renewed, {} remaining)", format_millis(remaining))
        }
        (true, None) => " (lease renewed)".to_owned(),
        (false, _) => String::new(),
    };
    format!(
        "posted {} card {} on thread {}{lease}",
        clean(&card.card_type),
        clean(card.id.as_str()),
        card.thread_number
    )
}

fn claimed_text(
    thread: ThreadNumber,
    actor: &str,
    proof: &LeaseProof,
    remaining_ms: u64,
    worktree: Option<&WorktreeBinding>,
    session: Option<&SessionHandle>,
) -> String {
    let mut lines = vec![
        format!("claimed thread {thread} as {}", clean(actor)),
        format!(
            "attempt: {} (epoch {})",
            clean(proof.attempt_id.as_str()),
            proof.epoch
        ),
        format!("lease: {} remaining", format_millis(remaining_ms)),
    ];
    if let Some(session) = session {
        let hint = if session.kind == RunnerKind::T3 {
            format!("steer it with `slateyard send {thread} <message>`")
        } else {
            format!("run `slateyard attach {thread}`")
        };
        lines.push(format!(
            "session: {} {} ({hint})",
            session.kind.as_str(),
            clean(&session.session_id)
        ));
        if let Some(link) = &session.link {
            lines.push(format!("link: {}", clean(link)));
        }
    }
    if let Some(worktree) = worktree {
        lines.push(format!("worktree: {}", clean(&worktree.path)));
        lines.push(format!("branch: {}", clean(&worktree.branch)));
        lines.push("proof: picked up automatically inside the worktree".to_owned());
        lines.push(format!(
            "finish: `slateyard script run std.finish --arg thread={thread} --arg commit=<sha>` \
             posts the result and releases the lease in one step"
        ));
    } else {
        // Without a worktree nothing stores the proof, so this is the caller's only copy.
        let json = serde_json::to_string(proof).unwrap_or_default();
        lines.push(format!("proof (keep it and pass it with --proof): {json}"));
    }
    lines.join("\n")
}

fn session_text(state: Option<&SessionState>) -> String {
    match state {
        None => "-".to_owned(),
        Some(SessionState::Alive) => "alive".to_owned(),
        Some(SessionState::Exited { code: Some(code) }) => format!("exited({code})"),
        Some(SessionState::Exited { code: None }) => "exited".to_owned(),
        Some(SessionState::Missing) => "missing".to_owned(),
        Some(SessionState::Unknown { reason }) => format!("unknown: {}", clean(reason)),
    }
}

fn status_text(active: &[ActiveThreadStatus], attention: &[AttentionItem]) -> String {
    let rows: Vec<_> = active
        .iter()
        .map(|item| {
            let lease = item.thread.active_lease.as_ref();
            vec![
                clean(&item.board),
                item.thread.number.to_string(),
                dash(lease.map(|lease| clean(&lease.actor))),
                dash(lease.map(|lease| format_millis(lease.remaining_ms))),
                session_text(item.session_state.as_ref()),
                dash(
                    lease
                        .and_then(|lease| lease.worktree.as_ref())
                        .map(|worktree| clean(&worktree.branch)),
                ),
                clean(&item.thread.title),
            ]
        })
        .collect();
    let mut text = table_or(
        "no active leases",
        &[
            "BOARD",
            "#",
            "ACTOR",
            "REMAINING",
            "SESSION",
            "BRANCH",
            "TITLE",
        ],
        &rows,
    );
    if !attention.is_empty() {
        let rows: Vec<_> = attention
            .iter()
            .map(|item| {
                vec![
                    scope_text(item.board.as_deref()),
                    dash(item.thread.map(|thread| thread.to_string())),
                    clean(&item.kind),
                    clean(&item.summary),
                ]
            })
            .collect();
        // Writing into a `String` cannot fail.
        let _ = write!(
            text,
            "\n\nneeds attention:\n{}",
            table(&["BOARD", "#", "KIND", "SUMMARY"], &rows)
        );
    }
    for item in active {
        let session = item
            .thread
            .active_lease
            .as_ref()
            .and_then(|lease| lease.session.as_ref());
        if let Some(link) = session.and_then(|session| session.link.as_deref()) {
            let _ = write!(
                text,
                "\n\nthread {} {} session: {}",
                item.thread.number,
                session.map_or("", |session| session.kind.as_str()),
                clean(link)
            );
        }
        if let Some(preview) = item
            .session_preview
            .as_deref()
            .filter(|tail| !tail.is_empty())
        {
            let source = if session.is_some_and(|session| session.kind == RunnerKind::T3) {
                "messages"
            } else {
                "terminal"
            };
            let _ = write!(
                text,
                "\n\nthread {} {source}:\n  {}",
                item.thread.number,
                clean_block(preview, "  ")
            );
        }
    }
    text
}

fn event_text(event: &BoardEvent) -> String {
    let mut text = format!(
        "seq {}  {}  by {}",
        event.seq,
        clean(&event.kind),
        clean(&event.actor)
    );
    if let Some(channel) = &event.channel_name {
        let _ = write!(text, "  channel {}", clean(channel));
    }
    if let Some(thread) = event.thread_number {
        let _ = write!(text, "  thread {thread}");
    }
    let _ = write!(text, "\npayload: {}", compact(&event.payload));
    text
}

fn spec_text(spec: &ScheduleSpec) -> String {
    match spec {
        ScheduleSpec::Every { seconds } => format!("every {seconds}s"),
        ScheduleSpec::Cron { expr, timezone } => {
            format!("cron \"{}\" ({})", clean(expr), clean(timezone))
        }
    }
}

/// The resolved owner of a new package, hook, or schedule: `the workspace` or
/// `project <name>`.
fn owner_text(board: Option<&str>) -> String {
    board.map_or_else(
        || "the workspace".to_owned(),
        |name| format!("project {}", clean(name)),
    )
}

fn scope_text(board: Option<&str>) -> String {
    board.map_or_else(|| "(workspace)".to_owned(), clean)
}

fn utc_text(ms: i64) -> String {
    jiff::Timestamp::from_millisecond(ms).map_or_else(
        |_| ms.to_string(),
        |time| time.strftime("%Y-%m-%dT%H:%M:%SZ").to_string(),
    )
}

fn schedule_script_text(schedule: &Schedule) -> Option<String> {
    schedule.script_name.as_deref().map(|name| {
        format!(
            "{}@{}",
            clean(name),
            schedule
                .script_revision
                .map_or_else(|| "?".to_owned(), |revision| revision.to_string())
        )
    })
}

/// How a schedule runs its script, for humans.
const fn mode_text(schedule: &Schedule) -> &'static str {
    match schedule.mode {
        ScheduleMode::Event => "event",
        ScheduleMode::ProjectFanout => "fan-out",
        ScheduleMode::WorkspaceDigest => "digest",
    }
}

fn schedule_text(schedule: &Schedule) -> String {
    let script = schedule_script_text(schedule)
        .map(|script| format!(", runs {script} as a {}", mode_text(schedule)))
        .unwrap_or_default();
    let state = match automation_state(
        schedule.enabled,
        &schedule.approval_status,
        schedule.disabled_reason.as_deref(),
        "paused",
    )
    .as_str()
    {
        "on" => String::new(),
        "pending approval" => format!(
            " (pending approval: an operator resumes it with `slateyard schedule resume {}{}`)",
            clean(&schedule.name),
            if schedule.board.is_none() {
                " --all"
            } else {
                ""
            }
        ),
        other => format!(" ({other})"),
    };
    format!(
        "schedule {} for {} fires {}{script}{state}; next {}",
        clean(&schedule.name),
        owner_text(schedule.board.as_deref()),
        spec_text(&schedule.spec),
        utc_text(schedule.next_run_at_ms)
    )
}

fn schedules_text(schedules: &[Schedule], runs: &[ScheduleRun]) -> String {
    let rows: Vec<_> = schedules
        .iter()
        .map(|schedule| {
            vec![
                scope_text(schedule.board.as_deref()),
                clean(&schedule.name),
                spec_text(&schedule.spec),
                dash(schedule_script_text(schedule)),
                if schedule.script_name.is_some() {
                    mode_text(schedule).to_owned()
                } else {
                    "-".to_owned()
                },
                automation_state(
                    schedule.enabled,
                    &schedule.approval_status,
                    schedule.disabled_reason.as_deref(),
                    "paused",
                ),
                utc_text(schedule.next_run_at_ms),
                dash(schedule.last_run_status.as_deref().map(clean)),
            ]
        })
        .collect();
    let mut text = table_or(
        "no schedules",
        &[
            "SCOPE", "NAME", "WHEN", "SCRIPT", "MODE", "STATE", "NEXT", "LAST",
        ],
        &rows,
    );
    if !runs.is_empty() {
        let rows: Vec<_> = runs
            .iter()
            .map(|run| {
                let schedule = schedules
                    .iter()
                    .find(|schedule| schedule.id == run.schedule_id)
                    .map_or_else(
                        || clean(run.schedule_id.as_str()),
                        |schedule| clean(&schedule.name),
                    );
                vec![
                    schedule,
                    dash(run.board.as_deref().map(clean)),
                    utc_text(run.tick_slot_ms),
                    run.event_seq.to_string(),
                    clean(&run.status),
                    run.mutations_applied.to_string(),
                    dash(run.error.as_deref().map(clean)),
                ]
            })
            .collect();
        let _ = write!(
            text,
            "\n\nrecent runs:\n{}",
            table(
                &[
                    "SCHEDULE", "PROJECT", "SLOT", "EVENT", "STATUS", "CHANGES", "ERROR"
                ],
                &rows
            )
        );
    }
    // The newest digest of each schedule (runs come newest first).
    let mut shown = Vec::new();
    for run in runs {
        let Some(output) = &run.output else {
            continue;
        };
        if shown.contains(&&run.schedule_id) {
            continue;
        }
        shown.push(&run.schedule_id);
        let name = schedules
            .iter()
            .find(|schedule| schedule.id == run.schedule_id)
            .map_or_else(
                || clean(run.schedule_id.as_str()),
                |schedule| clean(&schedule.name),
            );
        let _ = write!(
            text,
            "\n\nlatest output of {name} ({}):\n{}",
            utc_text(run.tick_slot_ms),
            serde_json::to_string_pretty(output)
                .map_or_else(|_| compact(output), |text| clean_block(&text, ""))
        );
    }
    text
}

/// `part` as a whole percentage of `whole`, or `-` when `whole` is zero.
fn percent(part: u64, whole: u64) -> String {
    part.saturating_mul(100)
        .checked_div(whole)
        .map_or_else(|| "-".to_owned(), |value| format!("{value}%"))
}

fn stats_text(stats: &WorkspaceStats) -> String {
    let totals = &stats.totals;
    let threads = totals
        .threads_open
        .saturating_add(totals.threads_done)
        .saturating_add(totals.threads_cancelled);
    let finished = totals
        .leases_completed
        .saturating_add(totals.leases_expired);
    let ok = totals
        .hook_runs_succeeded
        .saturating_add(totals.schedule_runs_succeeded);
    let failed = totals
        .hook_runs_failed
        .saturating_add(totals.schedule_runs_failed);
    let skipped = totals
        .hook_runs_skipped
        .saturating_add(totals.schedule_runs_skipped);
    let mut text = format!(
        "threads: {threads} ({} open, {} done, {} cancelled)\n\
         cards: {}\n\
         leases: {} active, {} completed, {} expired, {} released, {} invalidated \
         (completion {})\n\
         automations: {} hooks and {} schedules active; runs {ok} succeeded, {failed} failed, \
         {skipped} skipped (success {}); {} mutations applied; {} script revisions published",
        totals.threads_open,
        totals.threads_done,
        totals.threads_cancelled,
        totals.cards_total,
        totals.leases_active,
        totals.leases_completed,
        totals.leases_expired,
        totals.leases_released,
        totals.leases_invalidated,
        percent(totals.leases_completed, finished),
        totals.hooks_active,
        totals.schedules_active,
        percent(ok, ok.saturating_add(failed)),
        totals.automation_mutations_applied,
        totals.scripts_published,
    );
    let _ = write!(text, "\n\n{}", stats_tables(stats));
    text
}

/// The project, actor, card type, daily, and script sections of [`stats_text`].
fn stats_tables(stats: &WorkspaceStats) -> String {
    let projects: Vec<_> = stats
        .projects
        .iter()
        .map(|project| {
            vec![
                clean(&project.board),
                project.threads_open.to_string(),
                project.threads_done.to_string(),
                project.cards_total.to_string(),
                project.leases_completed.to_string(),
                project.leases_expired.to_string(),
            ]
        })
        .collect();
    let mut text = table_or(
        "no projects",
        &["PROJECT", "OPEN", "DONE", "CARDS", "COMPLETED", "EXPIRED"],
        &projects,
    );
    let actors: Vec<_> = stats
        .actors
        .iter()
        .map(|actor| {
            vec![
                clean(&actor.actor),
                actor.leases_completed.to_string(),
                actor.leases_expired.to_string(),
                actor.cards_posted.to_string(),
                dash(
                    actor
                        .avg_lease_secs
                        .map(|secs| format_millis(secs.saturating_mul(1_000))),
                ),
            ]
        })
        .collect();
    let _ = write!(
        text,
        "\n\n{}",
        table_or(
            "no actors",
            &["ACTOR", "COMPLETED", "EXPIRED", "CARDS", "AVG LEASE"],
            &actors,
        )
    );
    if !stats.card_types.is_empty() {
        let types: Vec<String> = stats
            .card_types
            .iter()
            .map(|named| format!("{} {}", clean(&named.name), named.count))
            .collect();
        let _ = write!(text, "\n\ncard types: {}", types.join(", "));
    }
    let daily: Vec<_> = stats
        .daily
        .iter()
        .map(|day| {
            vec![
                clean(&day.date),
                day.threads_opened.to_string(),
                day.cards_posted.to_string(),
                day.leases_completed.to_string(),
                day.automation_runs.to_string(),
            ]
        })
        .collect();
    let _ = write!(
        text,
        "\n\nlast {} days\n{}",
        stats.days,
        table(
            &["DATE", "THREADS", "CARDS", "COMPLETED", "AUTOMATION"],
            &daily,
        )
    );
    if !stats.top_scripts.is_empty() {
        let scripts: Vec<_> = stats
            .top_scripts
            .iter()
            .map(|script| {
                vec![
                    clean(&script.script_name),
                    script.runs_succeeded.to_string(),
                    script.runs_failed.to_string(),
                    script.mutations_applied.to_string(),
                ]
            })
            .collect();
        let _ = write!(
            text,
            "\n\n{}",
            table(&["SCRIPT", "SUCCEEDED", "FAILED", "MUTATIONS"], &scripts)
        );
    }
    text
}

fn fleet_threads_text(threads: &[FleetThread]) -> String {
    let rows: Vec<_> = threads
        .iter()
        .map(|item| {
            vec![
                clean(&item.board),
                item.thread.number.to_string(),
                item.thread.state.as_str().to_owned(),
                dash(
                    item.thread
                        .active_lease
                        .as_ref()
                        .map(|lease| clean(&lease.actor)),
                ),
                clean(&item.thread.title),
            ]
        })
        .collect();
    table_or(
        "no threads",
        &["BOARD", "#", "STATE", "ACTOR", "TITLE"],
        &rows,
    )
}

fn fleet_events_text(events: &[FleetEvent]) -> String {
    let rows: Vec<_> = events
        .iter()
        .map(|item| {
            vec![
                item.event.seq.to_string(),
                scope_text(item.board.as_deref()),
                clean(&item.event.kind),
                clean(&item.event.actor),
                dash(item.event.thread_number.map(|n| n.to_string())),
            ]
        })
        .collect();
    table_or(
        "no events",
        &["SEQ", "BOARD", "KIND", "ACTOR", "THREAD"],
        &rows,
    )
}

fn doctor_text(checks: &[DoctorCheck]) -> String {
    let rows: Vec<_> = checks
        .iter()
        .map(|check| {
            vec![
                if check.ok { "ok" } else { "FAIL" }.to_owned(),
                clean(&check.name),
                clean(&check.detail),
            ]
        })
        .collect();
    table_or("no checks reported", &["RESULT", "CHECK", "DETAIL"], &rows)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn control_characters_are_escaped() {
        assert_eq!(clean("a\u{1b}[31mb\n"), "a\\u{1b}[31mb\\n");
        assert_eq!(clean_block("one\r\ntwo\u{7}", "  "), "one\n  two\\u{7}");
    }

    #[test]
    fn tables_align_columns() {
        let rows = vec![
            vec!["1".to_owned(), "x".to_owned()],
            vec!["100".to_owned(), String::new()],
        ];
        assert_eq!(table(&["#", "T"], &rows), "#    T\n1    x\n100");
    }

    #[test]
    fn new_automations_name_their_resolved_owner() {
        assert_eq!(owner_text(None), "the workspace");
        assert_eq!(owner_text(Some("app")), "project app");
        let revision = ScriptRevision {
            id: slateyard_model::ScriptRevisionId::new("01J0000000000000000000000R")
                .expect("revision id"),
            script_id: slateyard_model::ScriptId::new("01J0000000000000000000000S")
                .expect("script id"),
            name: "local:notify".to_owned(),
            revision: 2,
            kind: slateyard_model::ScriptKind::Runnable,
            digest: "abc".to_owned(),
            source: String::new(),
            dependencies: Vec::new(),
            author: "agent".to_owned(),
            created_at_ms: 0,
        };
        assert!(
            published_text(&revision, Some("app"))
                .starts_with("published local:notify revision 2 (runnable) for project app\n")
        );
    }

    #[test]
    fn error_codes_use_wire_names() {
        assert_eq!(code_name(ErrorCode::LeaseHeld), "lease_held");
    }
}
