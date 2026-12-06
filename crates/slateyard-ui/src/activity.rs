//! Live activity feed with its own event cursor.
//!
//! The feed never shares a cursor with [`crate::state::UiSnapshot::cursor`]. The snapshot
//! cursor only says "something changed, reload"; the feed cursor says "every event up to here
//! is already in the feed". After every wakeup [`drain_activity`] reads all events strictly
//! after the feed cursor in ascending batches, so a burst of events or a reconnect never
//! leaves a gap in the feed.

use slateyard_api::FleetEvent;
use slateyard_client::{ClientError, ListEventsParams, SlateyardClient};
use slateyard_model::EventSeq;

/// Most events the feed keeps, newest first.
pub const FEED_CAPACITY: usize = 200;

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
}

/// Read every event after `since` (or the newest page when `since` is `None`).
///
/// With a cursor, the drain reads ascending batches of [`FEED_BATCH_LIMIT`] until a batch
/// comes back short, at most [`FEED_MAX_BATCHES`] times. Each batch resumes strictly after
/// the last event of the previous one, so no event is skipped or read twice.
///
/// # Errors
/// Returns the first client error. The caller keeps its old cursor, so the next drain reads
/// the same events again and the feed's dedupe drops the repeats.
pub fn drain_activity(
    client: &SlateyardClient,
    since: Option<EventSeq>,
) -> Result<ActivityDelta, ClientError> {
    let Some(mut cursor) = since else {
        return initial_page(client);
    };
    let mut events = Vec::new();
    let mut more = false;
    for batch_index in 0..FEED_MAX_BATCHES {
        let page = client.list_events(ListEventsParams {
            since: Some(cursor),
            limit: Some(FEED_BATCH_LIMIT),
            ..ListEventsParams::default()
        })?;
        if batch_index == 0 && page.events.is_empty() && page.cursor < cursor {
            // The daemon's log is behind the feed (a restored backup or a new database):
            // the old cursor would hide every new event, so start over.
            return initial_page(client);
        }
        let short = page.events.len() < batch_len(FEED_BATCH_LIMIT);
        for event in page.events {
            if event.event.seq > cursor {
                cursor = event.event.seq;
                events.push(event);
            }
        }
        if short {
            break;
        }
        more = batch_index.saturating_add(1) == FEED_MAX_BATCHES;
    }
    Ok(ActivityDelta {
        events,
        cursor,
        reset: false,
        more,
    })
}

/// The newest page of events, reordered ascending.
fn initial_page(client: &SlateyardClient) -> Result<ActivityDelta, ClientError> {
    let page = client.list_events(ListEventsParams {
        limit: Some(FEED_INITIAL_LIMIT),
        ..ListEventsParams::default()
    })?;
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
}

impl ActivityFeed {
    /// Merge a drained delta. Returns how many new events were added.
    pub fn apply(&mut self, delta: ActivityDelta) -> usize {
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
        });
        assert_eq!(feed.feed_cursor, Some(EventSeq::new(2)));
        feed.apply(ActivityDelta {
            events: Vec::new(),
            cursor: EventSeq::new(1),
            reset: false,
            more: false,
        });
        assert_eq!(feed.feed_cursor, Some(EventSeq::new(2)));
        feed.apply(ActivityDelta {
            events: vec![event(9)],
            cursor: EventSeq::new(9),
            reset: true,
            more: false,
        });
        assert_eq!(seqs(&feed), [9]);
        assert_eq!(feed.feed_cursor, Some(EventSeq::new(9)));
    }
}
