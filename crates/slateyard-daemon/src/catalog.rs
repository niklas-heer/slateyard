//! Built-in `std.*` Lua packages, seeded into the workspace when the daemon starts.
//!
//! The metadata (title, trigger, suggested schedule) lives in
//! [`slateyard_model::STARTER_AUTOMATIONS`]; this module holds the sources. Seeding is
//! idempotent: an unchanged source publishes nothing, and a changed source publishes the
//! next revision, so hooks and schedules pinned to an older revision keep running it.

/// One built-in package.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BuiltinScript {
    /// Workspace package name (always `std.*`).
    pub name: &'static str,
    /// Lua 5.4 source, `StyLua`-formatted and `selene`-clean.
    pub source: &'static str,
}

/// Every built-in package, in the order of [`slateyard_model::STARTER_AUTOMATIONS`].
pub const BUILTIN_SCRIPTS: &[BuiltinScript] = &[
    BuiltinScript {
        name: "std.finish",
        source: include_str!("../catalog/finish.lua"),
    },
    BuiltinScript {
        name: "std.result_gate",
        source: include_str!("../catalog/result_gate.lua"),
    },
    BuiltinScript {
        name: "std.review_flag",
        source: include_str!("../catalog/review_flag.lua"),
    },
    BuiltinScript {
        name: "std.lease_expired_triage",
        source: include_str!("../catalog/lease_expired_triage.lua"),
    },
    BuiltinScript {
        name: "std.stale_sweep",
        source: include_str!("../catalog/stale_sweep.lua"),
    },
    BuiltinScript {
        name: "std.maintenance_digest",
        source: include_str!("../catalog/maintenance_digest.lua"),
    },
];

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use serde_json::{Value, json};
    use slateyard_lua::{
        ExecutionContext, ExecutionLimits, LuaRuntimeError, ScriptContext, SnapshotQuery,
        SnapshotReader, SnapshotReply, format_lua, run_script, validate_package,
    };
    use slateyard_model::{
        AttemptId, BoardId, Card, CardId, ChannelId, Epoch, LeaseSummary, ProposedMutation,
        STARTER_AUTOMATIONS, SchemaId, ScriptPlan, Thread, ThreadId, ThreadNumber, ThreadState,
    };

    use super::*;

    #[test]
    fn every_starter_automation_has_a_source_in_the_same_order() {
        let names: Vec<_> = BUILTIN_SCRIPTS.iter().map(|script| script.name).collect();
        let starters: Vec<_> = STARTER_AUTOMATIONS
            .iter()
            .map(|starter| starter.name)
            .collect();
        assert_eq!(names, starters);
    }

    #[test]
    fn every_builtin_passes_the_publish_checks() {
        for script in BUILTIN_SCRIPTS {
            let formatted = format_lua(script.source).expect("formats");
            assert_eq!(
                formatted, script.source,
                "{} is not StyLua-formatted; expected:\n{formatted}",
                script.name
            );
            let checked = validate_package(script.name, script.source);
            assert!(checked.is_ok(), "{}: {checked:?}", script.name);
            assert!(
                checked.is_ok_and(|package| package.dependencies.is_empty()),
                "built-ins require nothing but the host API"
            );
        }
    }

    /// A one-project snapshot of fixed threads and cards for running the starters in-process.
    struct Fixture {
        threads: Vec<Thread>,
        cards: Vec<Card>,
    }

    const NOW_MS: i64 = 1_765_000_000_000;
    const DAY_MS: i64 = 24 * 60 * 60 * 1000;

    fn thread(number: u64, updated_at_ms: i64, leased_by: Option<&str>) -> Thread {
        Thread {
            id: ThreadId::new(format!("T-{number}")).unwrap(),
            board_id: BoardId::new("B").unwrap(),
            channel_id: ChannelId::new("C").unwrap(),
            channel_name: "general".to_owned(),
            number: ThreadNumber::new(number).unwrap(),
            title: format!("thread {number}"),
            external_key: None,
            state: ThreadState::Open,
            last_epoch: Epoch::new(1),
            active_lease: leased_by.map(|actor| LeaseSummary {
                attempt_id: AttemptId::new("A-live").unwrap(),
                actor: actor.to_owned(),
                epoch: Epoch::new(1),
                remaining_ms: 60_000,
                expires_at_ms: NOW_MS + 60_000,
                worktree: None,
                session: None,
            }),
            labels: Vec::new(),
            created_at_ms: updated_at_ms,
            updated_at_ms,
        }
    }

    fn result_card(number: u64, attempt: &str) -> Card {
        Card {
            id: CardId::new(format!("K-{attempt}")).unwrap(),
            board_id: BoardId::new("B").unwrap(),
            thread_id: ThreadId::new(format!("T-{number}")).unwrap(),
            thread_number: ThreadNumber::new(number).unwrap(),
            card_type: "result".to_owned(),
            schema_id: SchemaId::new("builtin-result").unwrap(),
            actor: "agent".to_owned(),
            attempt_id: Some(AttemptId::new(attempt).unwrap()),
            data: json!({ "commit": "abc" }),
            created_at_ms: NOW_MS,
        }
    }

    impl SnapshotReader for Fixture {
        fn query(&self, query: SnapshotQuery) -> Result<SnapshotReply, LuaRuntimeError> {
            Ok(match query {
                SnapshotQuery::Thread { id } => SnapshotReply::Thread(
                    self.threads
                        .iter()
                        .find(|thread| thread.number == id)
                        .cloned()
                        .map(Box::new),
                ),
                SnapshotQuery::Threads { .. } => SnapshotReply::Threads(self.threads.clone()),
                SnapshotQuery::Cards {
                    thread, card_type, ..
                } => SnapshotReply::Cards(
                    self.cards
                        .iter()
                        .filter(|card| card.thread_number == thread)
                        .filter(|card| {
                            card_type
                                .as_ref()
                                .is_none_or(|kind| &card.card_type == kind)
                        })
                        .cloned()
                        .collect(),
                ),
                SnapshotQuery::Projects => SnapshotReply::Projects(Vec::new()),
                SnapshotQuery::FleetThreads { .. } => SnapshotReply::FleetThreads(Vec::new()),
            })
        }
    }

    fn run(name: &str, input: Value, fixture: &Fixture) -> ScriptPlan {
        let script = BUILTIN_SCRIPTS
            .iter()
            .find(|script| script.name == name)
            .unwrap();
        let ctx = ExecutionContext {
            actor: format!("hook:{name}"),
            now_ms: NOW_MS,
            entry_name: name.to_owned(),
            entry_source: script.source.to_owned(),
            libraries: BTreeMap::new(),
            input,
            limits: ExecutionLimits::default(),
            context: ScriptContext {
                project: Some("app".to_owned()),
                ..ScriptContext::default()
            },
        };
        run_script(&ctx, fixture).unwrap()
    }

    fn completed(attempt: &str) -> Value {
        json!({ "thread_number": 1, "payload": { "attempt_id": attempt } })
    }

    #[test]
    fn result_gate_only_counts_results_of_the_completing_attempt() {
        let fixture = Fixture {
            threads: vec![thread(1, NOW_MS, None)],
            cards: vec![result_card(1, "A-old")],
        };
        let missing = run("std.result_gate", completed("A-new"), &fixture);
        assert_eq!(missing.result["result"], json!(false));
        assert_eq!(missing.mutations.len(), 2, "label and note");
        assert!(matches!(
            &missing.mutations[1],
            ProposedMutation::PostCard { card_type, .. } if card_type == "note"
        ));
        let found = run("std.result_gate", completed("A-old"), &fixture);
        assert_eq!(found.result["result"], json!(true));
        assert!(found.mutations.is_empty());
    }

    #[test]
    fn lease_expired_triage_skips_threads_claimed_again() {
        let expired = json!({ "thread_number": 1, "payload": { "holder": "claude-1" } });
        let claimed = Fixture {
            threads: vec![thread(1, NOW_MS, Some("claude-2"))],
            cards: Vec::new(),
        };
        let plan = run("std.lease_expired_triage", expired.clone(), &claimed);
        assert!(plan.mutations.is_empty());
        let mut closed = thread(1, NOW_MS, None);
        closed.state = ThreadState::Done;
        let plan = run(
            "std.lease_expired_triage",
            expired.clone(),
            &Fixture {
                threads: vec![closed],
                cards: Vec::new(),
            },
        );
        assert!(plan.mutations.is_empty());
        let open = Fixture {
            threads: vec![thread(1, NOW_MS, None)],
            cards: Vec::new(),
        };
        let plan = run("std.lease_expired_triage", expired, &open);
        assert_eq!(plan.mutations.len(), 2);
    }

    #[test]
    fn stale_sweep_labels_a_bounded_batch_and_reports_the_rest() {
        let old = NOW_MS - 30 * DAY_MS;
        let fixture = Fixture {
            threads: (1..=45).map(|number| thread(number, old, None)).collect(),
            cards: Vec::new(),
        };
        let plan = run(
            "std.stale_sweep",
            json!({ "kind": "schedule.tick" }),
            &fixture,
        );
        assert_eq!(plan.mutations.len(), 40);
        assert_eq!(plan.result["labeled"], json!(40));
        assert_eq!(plan.result["remaining"], json!(5));
        assert_eq!(plan.result["stale_days"], json!(7));
        let quiet = Fixture {
            threads: vec![thread(1, NOW_MS, None)],
            cards: Vec::new(),
        };
        let plan = run("std.stale_sweep", json!({}), &quiet);
        assert_eq!(plan.result["labeled"], json!(0));
        assert!(
            plan.result.get("threads").is_none(),
            "no ambiguous empty list"
        );
    }

    #[test]
    fn maintenance_digest_reports_counts_without_empty_tables() {
        let fixture = Fixture {
            threads: Vec::new(),
            cards: Vec::new(),
        };
        let plan = run("std.maintenance_digest", json!({}), &fixture);
        assert_eq!(plan.result["project_count"], json!(0));
        assert_eq!(plan.result["truncated"], json!(false));
        assert!(plan.result.get("projects").is_none());
        assert!(plan.mutations.is_empty());
    }
}
