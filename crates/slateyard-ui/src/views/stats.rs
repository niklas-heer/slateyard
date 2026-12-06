//! Stats view: headline KPIs, a daily activity chart, project and actor breakdowns, the card
//! type mix, and automation reliability, all scoped to the shared project chips. Pure
//! HTML and CSS: bars are sized `div`s with native `title` tooltips.

use dioxus::prelude::*;
use slateyard_model::{ActorStats, DailyActivity, NamedCount, ProjectStats, WorkspaceStats};

use super::refresh_now;
use crate::format;
use crate::state::UiState;
use crate::stats::{
    self, Headline, daily_peak, day_tooltip, duration_secs, project_activity, rate_label, share,
    short_date,
};

/// Daily series in legend order: CSS class, legend label, and value.
const SERIES: [(&str, &str); 4] = [
    ("s-threads", "threads opened"),
    ("s-cards", "cards posted"),
    ("s-leases", "leases completed"),
    ("s-auto", "automation runs"),
];

const fn series_values(day: &DailyActivity) -> [u64; 4] {
    [
        day.threads_opened,
        day.cards_posted,
        day.leases_completed,
        day.automation_runs,
    ]
}

/// Statistics of the selected projects.
#[component]
pub fn StatsView(state: Signal<UiState>) -> Element {
    let (data, scope) = {
        let ui = state.read();
        let scope = if ui.project_filter.is_empty() {
            "all projects".to_owned()
        } else {
            ui.project_filter
                .iter()
                .cloned()
                .collect::<Vec<_>>()
                .join(", ")
        };
        (ui.stats().cloned(), scope)
    };
    let Some(data) = data else {
        return rsx! {
            div { class: "empty", "Statistics are not available from this daemon yet." }
        };
    };
    let empty = stats::is_empty(&data);
    rsx! {
        div { class: "section-head",
            div { class: "section-title", "Statistics" }
            span { class: "meta", "{scope} · all time, chart covers the last {data.days} days (UTC)" }
        }
        HeadlineCards { totals: data.totals }
        if empty {
            div { class: "empty small", "No activity yet. Open a thread or post a card to fill this page." }
        }
        DailyChart { daily: data.daily.clone() }
        div { class: "stats-cols",
            ProjectBreakdown { state, projects: data.projects.clone() }
            ActorBoard { actors: data.actors.clone() }
        }
        div { class: "stats-cols",
            CardTypeMix { card_types: data.card_types.clone() }
            AutomationPanel { data }
        }
    }
}

/// Four headline KPI cards.
#[component]
fn HeadlineCards(totals: slateyard_model::StatsTotals) -> Element {
    let headline = Headline::of(&totals);
    let completion = headline
        .lease_completion
        .map_or_else(|| "-".to_owned(), |value| format!("{value}%"));
    let success = headline.automation_success.map_or_else(
        || "no runs".to_owned(),
        |value| format!("{value}% succeeded"),
    );
    rsx! {
        section { class: "pulse stats-pulse",
            div { class: "kpi static",
                span { class: "kpi-label", "Threads" }
                span { class: "kpi-value", "{headline.threads_total}" }
                span { class: "kpi-sub", "{headline.threads_open} open · {headline.threads_done} done" }
            }
            div { class: "kpi static",
                span { class: "kpi-label", "Lease completion" }
                span { class: "kpi-value", "{completion}" }
                span { class: "kpi-sub", "{headline.leases_completed} completed · {headline.leases_expired} expired" }
            }
            div { class: "kpi static",
                span { class: "kpi-label", "Cards posted" }
                span { class: "kpi-value", "{headline.cards}" }
                span { class: "kpi-sub", "{totals.leases_active} leases active now" }
            }
            div { class: "kpi static",
                span { class: "kpi-label", "Automation impact" }
                span { class: "kpi-value", "{headline.automation_runs}" }
                span { class: "kpi-sub", "{headline.mutations} mutations · {success}" }
            }
        }
    }
}

/// Grouped vertical bars per day, one bar per series, sharing one scale.
#[component]
fn DailyChart(daily: Vec<DailyActivity>) -> Element {
    let peak = daily_peak(&daily);
    rsx! {
        section { class: "stats-panel",
            div { class: "panel-head",
                div { class: "subsection-title", "Daily activity" }
                div { class: "legend",
                    for (class, label) in SERIES {
                        span { key: "{class}", class: "legend-item",
                            span { class: "swatch {class}" }
                            "{label}"
                        }
                    }
                }
            }
            div { class: "chart",
                for day in daily {
                    div { key: "{day.date}", class: "chart-day", title: "{day_tooltip(&day)}",
                        div { class: "chart-bars",
                            for ((class, label), value) in SERIES.into_iter().zip(series_values(&day)) {
                                div {
                                    key: "{class}",
                                    class: "chart-bar {class}",
                                    style: "height: {share(value, peak)}%",
                                    title: "{day.date}: {value} {label}",
                                }
                            }
                        }
                        div { class: "chart-label", "{short_date(&day.date)}" }
                    }
                }
            }
        }
    }
}

/// One row per project with a proportional activity bar; clicking toggles its chip.
#[component]
fn ProjectBreakdown(state: Signal<UiState>, projects: Vec<ProjectStats>) -> Element {
    let peak = projects.iter().map(project_activity).max().unwrap_or(0);
    let now_ms = format::now_utc_ms();
    let selected = state.read().project_filter.clone();
    rsx! {
        section { class: "stats-panel",
            div { class: "subsection-title", "Projects" }
            if projects.is_empty() {
                div { class: "empty small", "No projects in this selection." }
            }
            for project in projects {
                ProjectRow {
                    key: "{project.board}",
                    state,
                    on: selected.contains(&project.board),
                    width: share(project_activity(&project), peak),
                    age: project.last_activity_ms.map_or_else(
                        || "never".to_owned(),
                        |at| format::age(at, now_ms),
                    ),
                    project,
                }
            }
        }
    }
}

/// One project row.
#[component]
fn ProjectRow(
    state: Signal<UiState>,
    project: ProjectStats,
    on: bool,
    width: u64,
    age: String,
) -> Element {
    let name = project.board.clone();
    let title = if on {
        format!("Remove {name} from the project filter")
    } else {
        format!("Filter every view to {name}")
    };
    rsx! {
        button {
            class: if on { "stat-row project-row on" } else { "stat-row project-row" },
            title: "{title}",
            onclick: move |_| {
                state.write().toggle_project(&name);
                refresh_now(state);
            },
            div { class: "stat-row-head",
                span { class: "scope project", "{project.board}" }
                span { class: "when", "active {age}" }
            }
            div { class: "bar-track",
                div { class: "bar-fill", style: "width: {width}%" }
            }
            div { class: "stat-row-meta",
                span { "{project.threads_open} open" }
                span { "{project.threads_done} done" }
                span { "{project.cards_total} cards" }
                span { class: "ok-text", "{project.leases_completed} completed" }
                span { class: "warn-text", "{project.leases_expired} expired" }
            }
        }
    }
}

/// Actor leaderboard.
#[component]
fn ActorBoard(actors: Vec<ActorStats>) -> Element {
    rsx! {
        section { class: "stats-panel",
            div { class: "subsection-title", "Agents and people" }
            if actors.is_empty() {
                div { class: "empty small", "Nobody has claimed or posted yet." }
            } else {
                table { class: "leaderboard",
                    thead {
                        tr {
                            th { "Actor" }
                            th { class: "num-col", "Completed" }
                            th { class: "num-col", "Expired" }
                            th { class: "num-col", "Rate" }
                            th { class: "num-col", "Avg lease" }
                            th { class: "num-col", "Cards" }
                        }
                    }
                    tbody {
                        for actor in actors {
                            tr { key: "{actor.actor}",
                                td { class: "actor", "{actor.actor}" }
                                td { class: "num-col ok-text", "{actor.leases_completed}" }
                                td { class: "num-col warn-text", "{actor.leases_expired}" }
                                td { class: "num-col",
                                    "{rate_label(actor.leases_completed, actor.leases_completed.saturating_add(actor.leases_expired))}"
                                }
                                td { class: "num-col",
                                    "{actor.avg_lease_secs.map_or_else(|| \"-\".to_owned(), duration_secs)}"
                                }
                                td { class: "num-col", "{actor.cards_posted}" }
                            }
                        }
                    }
                }
            }
        }
    }
}

/// Horizontal bars of cards per card type.
#[component]
fn CardTypeMix(card_types: Vec<NamedCount>) -> Element {
    let peak = card_types
        .iter()
        .map(|named| named.count)
        .max()
        .unwrap_or(0);
    let total: u64 = card_types
        .iter()
        .fold(0, |sum, named| sum.saturating_add(named.count));
    rsx! {
        section { class: "stats-panel",
            div { class: "subsection-title", "Card type mix" }
            if card_types.is_empty() {
                div { class: "empty small", "No cards yet." }
            }
            for named in card_types {
                div { key: "{named.name}", class: "hbar", title: "{named.count} of {total} cards",
                    span { class: "hbar-label mono", "{named.name}" }
                    div { class: "bar-track",
                        div { class: "bar-fill s-cards", style: "width: {share(named.count, peak)}%" }
                    }
                    span { class: "hbar-value", "{named.count} · {rate_label(named.count, total)}" }
                }
            }
        }
    }
}

/// Automation reliability and the scripts hooks and schedules run most.
#[component]
fn AutomationPanel(data: WorkspaceStats) -> Element {
    let totals = data.totals;
    let rows = [
        (
            "Hooks",
            totals.hook_runs_succeeded,
            totals.hook_runs_failed,
            totals.hook_runs_skipped,
        ),
        (
            "Schedules",
            totals.schedule_runs_succeeded,
            totals.schedule_runs_failed,
            totals.schedule_runs_skipped,
        ),
    ];
    let peak = data
        .top_scripts
        .iter()
        .map(|script| script.runs_succeeded.saturating_add(script.runs_failed))
        .max()
        .unwrap_or(0);
    rsx! {
        section { class: "stats-panel",
            div { class: "subsection-title", "Automation reliability" }
            div { class: "meta",
                span { "{totals.hooks_active} hooks and {totals.schedules_active} schedules active" }
                span { "· {totals.scripts_published} script revisions published" }
                span { "· {totals.automation_mutations_applied} mutations applied" }
            }
            for (label, succeeded, failed, skipped) in rows {
                div {
                    key: "{label}",
                    class: "hbar",
                    title: "{succeeded} succeeded, {failed} failed, {skipped} skipped",
                    span { class: "hbar-label", "{label}" }
                    div { class: "bar-track split-track",
                        div {
                            class: "bar-fill s-ok",
                            style: "width: {share(succeeded, succeeded.saturating_add(failed).saturating_add(skipped))}%",
                        }
                        div {
                            class: "bar-fill s-fail",
                            style: "width: {share(failed, succeeded.saturating_add(failed).saturating_add(skipped))}%",
                        }
                    }
                    span { class: "hbar-value", "{rate_label(succeeded, succeeded.saturating_add(failed))} ok" }
                }
            }
            div { class: "subsection-title", "Top scripts" }
            if data.top_scripts.is_empty() {
                div { class: "empty small", "No hook or schedule has run a script yet." }
            }
            for script in data.top_scripts {
                div {
                    key: "{script.script_name}",
                    class: "hbar",
                    title: "{script.runs_succeeded} succeeded, {script.runs_failed} failed, {script.mutations_applied} mutations applied",
                    span { class: "hbar-label mono", "{script.script_name}" }
                    div { class: "bar-track split-track",
                        div {
                            class: "bar-fill s-ok",
                            style: "width: {share(script.runs_succeeded, peak)}%",
                        }
                        div {
                            class: "bar-fill s-fail",
                            style: "width: {share(script.runs_failed, peak)}%",
                        }
                    }
                    span { class: "hbar-value", "{script.mutations_applied} mutations" }
                }
            }
        }
    }
}
