//! Display-independent numbers for the Stats tab: headline KPIs, rates, and bar sizes.

use slateyard_model::{DailyActivity, StatsTotals, WorkspaceStats};

use crate::format;

/// Days of daily activity the Stats tab loads.
pub const STATS_DAYS: u32 = 14;

/// Smallest bar share (percent) a non-zero value gets, so it stays visible.
const MIN_VISIBLE_SHARE: u64 = 2;

/// `part` as a whole percentage of `whole`, or `None` when `whole` is zero.
#[must_use]
pub const fn percent(part: u64, whole: u64) -> Option<u64> {
    part.saturating_mul(100).checked_div(whole)
}

/// Bar length of `value` as a percentage of `max` (`0..=100`). A non-zero value never
/// shrinks below a sliver, so it stays visible next to much larger bars.
#[must_use]
pub fn share(value: u64, max: u64) -> u64 {
    if value == 0 {
        return 0;
    }
    percent(value, max).map_or(100, |share| share.clamp(MIN_VISIBLE_SHARE, 100))
}

/// `42%`, or `-` when there is nothing to rate.
#[must_use]
pub fn rate_label(part: u64, whole: u64) -> String {
    percent(part, whole).map_or_else(|| "-".to_owned(), |value| format!("{value}%"))
}

/// Axis label of a `YYYY-MM-DD` date: `MM-DD`.
#[must_use]
pub fn short_date(date: &str) -> String {
    date.split_once('-')
        .map_or_else(|| date.to_owned(), |(_, rest)| rest.to_owned())
}

/// A compact duration for whole seconds, such as `4m 10s`.
#[must_use]
pub fn duration_secs(secs: u64) -> String {
    format::duration_ms(secs.saturating_mul(1_000))
}

/// Headline numbers of the Stats tab.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Headline {
    /// Every thread.
    pub threads_total: u64,
    /// Open threads.
    pub threads_open: u64,
    /// Done threads.
    pub threads_done: u64,
    /// Completed leases out of completed plus expired, in percent.
    pub lease_completion: Option<u64>,
    /// Completed leases.
    pub leases_completed: u64,
    /// Expired leases.
    pub leases_expired: u64,
    /// Cards posted.
    pub cards: u64,
    /// Hook and schedule runs that succeeded or failed.
    pub automation_runs: u64,
    /// Mutations those runs committed.
    pub mutations: u64,
    /// Succeeded runs out of succeeded plus failed, in percent.
    pub automation_success: Option<u64>,
}

impl Headline {
    /// Headline numbers of `totals`.
    #[must_use]
    pub const fn of(totals: &StatsTotals) -> Self {
        let succeeded = totals
            .hook_runs_succeeded
            .saturating_add(totals.schedule_runs_succeeded);
        let failed = totals
            .hook_runs_failed
            .saturating_add(totals.schedule_runs_failed);
        let runs = succeeded.saturating_add(failed);
        Self {
            threads_total: totals
                .threads_open
                .saturating_add(totals.threads_done)
                .saturating_add(totals.threads_cancelled),
            threads_open: totals.threads_open,
            threads_done: totals.threads_done,
            lease_completion: percent(
                totals.leases_completed,
                totals
                    .leases_completed
                    .saturating_add(totals.leases_expired),
            ),
            leases_completed: totals.leases_completed,
            leases_expired: totals.leases_expired,
            cards: totals.cards_total,
            automation_runs: runs,
            mutations: totals.automation_mutations_applied,
            automation_success: percent(succeeded, runs),
        }
    }
}

/// Largest single-series value of the daily chart, for a shared scale.
#[must_use]
pub fn daily_peak(daily: &[DailyActivity]) -> u64 {
    daily
        .iter()
        .flat_map(|day| {
            [
                day.threads_opened,
                day.cards_posted,
                day.leases_completed,
                day.automation_runs,
            ]
        })
        .max()
        .unwrap_or(0)
}

/// Native tooltip of one day of the chart.
#[must_use]
pub fn day_tooltip(day: &DailyActivity) -> String {
    format!(
        "{}: {} threads opened, {} cards, {} leases completed, {} automation runs",
        day.date, day.threads_opened, day.cards_posted, day.leases_completed, day.automation_runs
    )
}

/// Activity weight of a project, for its proportional bar.
#[must_use]
pub const fn project_activity(project: &slateyard_model::ProjectStats) -> u64 {
    project
        .cards_total
        .saturating_add(project.leases_completed)
        .saturating_add(project.leases_expired)
        .saturating_add(project.threads_open)
        .saturating_add(project.threads_done)
}

/// Whether the statistics hold any activity at all.
#[must_use]
pub fn is_empty(stats: &WorkspaceStats) -> bool {
    stats.totals == StatsTotals::default() && stats.daily.iter().all(|day| day.total() == 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rates_and_shares_handle_zero() {
        assert_eq!(percent(1, 0), None);
        assert_eq!(percent(3, 4), Some(75));
        assert_eq!(rate_label(0, 0), "-");
        assert_eq!(share(0, 10), 0);
        assert_eq!(share(1, 1_000), MIN_VISIBLE_SHARE);
        assert_eq!(share(5, 10), 50);
        assert_eq!(share(5, 0), 100);
        assert_eq!(short_date("2026-12-06"), "12-06");
        assert_eq!(duration_secs(250), "4m 10s");
    }

    #[test]
    fn headline_combines_hooks_and_schedules() {
        let totals = StatsTotals {
            threads_open: 2,
            threads_done: 3,
            threads_cancelled: 1,
            leases_completed: 3,
            leases_expired: 1,
            hook_runs_succeeded: 3,
            schedule_runs_succeeded: 1,
            hook_runs_failed: 1,
            automation_mutations_applied: 7,
            ..StatsTotals::default()
        };
        let headline = Headline::of(&totals);
        assert_eq!(headline.threads_total, 6);
        assert_eq!(headline.lease_completion, Some(75));
        assert_eq!(headline.automation_runs, 5);
        assert_eq!(headline.automation_success, Some(80));
        assert_eq!(Headline::of(&StatsTotals::default()).lease_completion, None);
    }
}
