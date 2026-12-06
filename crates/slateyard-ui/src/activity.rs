//! Live activity feed with its own event cursor.
//!
//! The feed never shares a cursor with [`crate::state::UiSnapshot::cursor`]. The snapshot
//! cursor only says "something changed, reload"; the feed cursor says "every event up to here
//! is already in the feed". After every wakeup [`drain_activity`] reads all events strictly
//! after the feed cursor in ascending batches, so a burst of events or a reconnect never
//! leaves a gap in the feed.
//!
//! The feed leaves out internal plumbing ([`FEED_EXCLUDED_KINDS`]). When exactly one project
//! is selected it reads that project's events only ([`ActivityFeed::scope`]), so a quiet
//! project still shows its own history. A drain that caught up moves the cursor to the
//! daemon's cursor, so filtered-out events never hold the cursor back.

use slateyard_api::FleetEvent;
use slateyard_client::{ClientError, ListEventsParams, SlateyardClient};
use slateyard_model::EventSeq;

/// Most events the feed keeps, newest first.
pub const FEED_CAPACITY: usize = 200;

/// Internal plumbing events the feed never shows.
pub const FEED_EXCLUDED_KINDS: &[&str] = &["effect.enqueued", "effect.updated", "lease.renewed"];

/// Size of the newest-events page read when the feed starts (or restarts).
pub const FEED_INITIAL_LIMIT: u32 = 80;

/// Size of one ascending catch-up batch.
pub const FEED_BATCH_LIMIT: u32 = 200;

/// Most catch-up batches one drain reads before handing control back. A drain that stops at
/// this cap reports [`ActivityDelta::more`], and the caller drains again right away.
pub const FEED_MAX_BATCHES: usize = 10;

/// Events read by one [`drain_activity`] call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActivityDelta {
    /// New events in ascending `seq` order.
    pub events: Vec<FleetEvent>,
    /// Feed cursor after consuming `events`: the last consumed `seq`, or the daemon cursor
    /// when a fresh feed found no events.
    pub cursor: EventSeq,
    /// Whether this delta replaces the feed (first load, or the daemon's log moved behind
    /// the feed cursor, for example after a restore).
    pub reset: bool,
    /// Whether the batch cap stopped the drain before it caught up.
    pub more: bool,
    /// Project the events were read for, or `None` for every project.
    pub scope: Option<String>,
}

fn params(scope: Option<&str>, since: Option<EventSeq>, limit: u32) -> ListEventsParams {
    ListEventsParams {
        board: scope.map(str::to_owned),
        exclude_kinds: FEED_EXCLUDED_KINDS
            .iter()
            .map(|kind| (*kind).to_owned())
            .collect(),
        since,
        limit: Some(limit),
        ..ListEventsParams::default()
    }
}

/// Read every event after `since` (or the newest page when `since` is `None`) for `scope`
/// (one project, or `None` for every project).
///
/// With a cursor, the drain reads ascending batches of [`FEED_BATCH_LIMIT`] until a batch
/// comes back short, at most [`FEED_MAX_BATCHES`] times. Each batch resumes strictly after
/// the last event of the previous one, so no event is skipped or read twice. A short batch
/// means every matching event up to the daemon's cursor has been read, so the cursor moves
/// there even when the newest events were filtered out.
///
/// # Errors
/// Returns the first client error. The caller keeps its old cursor, so the next drain reads
/// the same events again and the feed's dedupe drops the repeats.
pub fn drain_activity(
    client: &SlateyardClient,
    since: Option<EventSeq>,
    scope: Option<&str>,
) -> Result<ActivityDelta, ClientError> {
    let Some(mut cursor) = since else {
        return initial_page(client, scope);
    };
    let mut events = Vec::new();
    let mut more = false;
    for batch_index in 0..FEED_MAX_BATCHES {
        let page = client.list_events(params(scope, Some(cursor), FEED_BATCH_LIMIT))?;
        if batch_index == 0 && page.events.is_empty() && page.cursor < cursor {
            // The daemon's log is behind the feed (a restored backup or a new database):
            // the old cursor would hide every new event, so start over.
            return initial_page(client, scope);
        }
        let short = page.events.len() < batch_len(FEED_BATCH_LIMIT);
        for event in page.events {
            if event.event.seq > cursor {
                cursor = event.event.seq;
                events.push(event);
            }
        }
        if short {
            cursor = cursor.max(page.cursor);
            break;
        }
        more = batch_index.saturating_add(1) == FEED_MAX_BATCHES;
    }
    Ok(ActivityDelta {
        events,
        cursor,
        reset: false,
        more,
        scope: scope.map(str::to_owned),
    })
}

/// The newest page of events, reordered ascending.
fn initial_page(
    client: &SlateyardClient,
    scope: Option<&str>,
) -> Result<ActivityDelta, ClientError> {
    let page = client.list_events(params(scope, None, FEED_INITIAL_LIMIT))?;
    let mut events = page.events;
    events.sort_by_key(|event| event.event.seq);
    let cursor = events
        .last()
        .map_or(page.cursor, |event| event.event.seq.max(page.cursor));
    Ok(ActivityDelta {
        events,
        cursor,
        reset: true,
        more: false,
        scope: scope.map(str::to_owned),
    })
}

fn batch_len(limit: u32) -> usize {
    usize::try_from(limit).unwrap_or(usize::MAX)
}

/// The activity feed: recent events newest first, plus the cursor of the last consumed one.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ActivityFeed {
    /// Recent events, newest first, at most [`FEED_CAPACITY`], unique by `seq`.
    pub events: Vec<FleetEvent>,
    /// Every event up to this sequence number has been consumed. `None` until the first load.
    pub feed_cursor: Option<EventSeq>,
    /// Project the feed reads, or `None` for every project.
    pub scope: Option<String>,
}

impl ActivityFeed {
    /// Switch the feed to `scope`. A different scope empties the feed so the next drain
    /// starts over with that scope's newest page. Returns whether the scope changed.
    pub fn set_scope(&mut self, scope: Option<String>) -> bool {
        if self.scope == scope {
            return false;
        }
        self.scope = scope;
        self.events.clear();
        self.feed_cursor = None;
        true
    }

    /// Merge a drained delta. A delta read for another scope (the selection changed while
    /// it was in flight) is dropped. Returns how many new events were added.
    pub fn apply(&mut self, delta: ActivityDelta) -> usize {
        if delta.scope != self.scope {
            return 0;
        }
        if delta.reset {
            self.events.clear();
            self.feed_cursor = None;
        }
        let added = self.merge(delta.events);
        self.feed_cursor = Some(
            self.feed_cursor
                .map_or(delta.cursor, |cursor| cursor.max(delta.cursor)),
        );
        added
    }

    /// Merge events (any order), dropping ones already present, keeping the newest
    /// [`FEED_CAPACITY`]. Returns how many new events were added.
    pub fn merge(&mut self, events: impl IntoIterator<Item = FleetEvent>) -> usize {
        let mut added = 0_usize;
        for event in events {
            let seq = event.event.seq;
            if self.events.iter().any(|known| known.event.seq == seq) {
                continue;
            }
            self.events.push(event);
            added = added.saturating_add(1);
        }
        self.events
            .sort_by_key(|event| std::cmp::Reverse(event.event.seq));
        self.events.truncate(FEED_CAPACITY);
        added
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use slateyard_model::BoardEvent;

    use super::*;

    fn event(seq: u64) -> FleetEvent {
        FleetEvent {
            board: Some("alpha".to_owned()),
            event: BoardEvent {
                seq: EventSeq::new(seq),
                event_version: 1,
                kind: "card.posted".to_owned(),
                board_id: None,
                channel_name: None,
                thread_number: None,
                actor: "a".to_owned(),
                entity_id: format!("E-{seq}"),
                causal_id: None,
                payload: json!({}),
                created_at_ms: 1,
            },
        }
    }

    fn seqs(feed: &ActivityFeed) -> Vec<u64> {
        feed.events
            .iter()
            .map(|event| event.event.seq.get())
            .collect()
    }

    #[test]
    fn merge_dedupes_orders_newest_first_and_caps() {
        let mut feed = ActivityFeed::default();
        assert_eq!(feed.merge([event(2), event(1), event(3)]), 3);
        assert_eq!(seqs(&feed), [3, 2, 1]);
        assert_eq!(feed.merge([event(3), event(4)]), 1);
        assert_eq!(seqs(&feed), [4, 3, 2, 1]);

        let burst = (5..=300).map(event);
        feed.merge(burst);
        assert_eq!(feed.events.len(), FEED_CAPACITY);
        assert_eq!(feed.events.first().map(|e| e.event.seq.get()), Some(300));
        assert_eq!(feed.events.last().map(|e| e.event.seq.get()), Some(101));
    }

    #[test]
    fn apply_advances_cursor_monotonically_and_resets() {
        let mut feed = ActivityFeed::default();
        feed.apply(ActivityDelta {
            events: vec![event(1), event(2)],
            cursor: EventSeq::new(2),
            reset: true,
            more: false,
            scope: None,
        });
        assert_eq!(feed.feed_cursor, Some(EventSeq::new(2)));
        feed.apply(ActivityDelta {
            events: Vec::new(),
            cursor: EventSeq::new(1),
            reset: false,
            more: false,
            scope: None,
        });
        assert_eq!(feed.feed_cursor, Some(EventSeq::new(2)));
        feed.apply(ActivityDelta {
            events: vec![event(9)],
            cursor: EventSeq::new(9),
            reset: true,
            more: false,
            scope: None,
        });
        assert_eq!(seqs(&feed), [9]);
        assert_eq!(feed.feed_cursor, Some(EventSeq::new(9)));
    }
}
