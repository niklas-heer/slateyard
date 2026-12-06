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
    BuiltinScript {
        name: "std.automation_audit",
        source: include_str!("../catalog/automation_audit.lua"),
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
        AttemptId, Board, BoardId, Card, CardId, ChannelId, Epoch, FleetThread, LeaseSummary,
        ProposedMutation, STARTER_AUTOMATIONS, ScheduleMode, SchemaId, ScriptPlan, StarterKind,
        Thread, ThreadId, ThreadNumber, ThreadState,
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

    fn run(name: &str, input: Value, fixture: &dyn SnapshotReader) -> ScriptPlan {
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

    /// Every project and every thread across them, for the workspace digests.
    struct Fleet {
        projects: Vec<&'static str>,
        threads: Vec<FleetThread>,
    }

    impl SnapshotReader for Fleet {
        fn query(&self, query: SnapshotQuery) -> Result<SnapshotReply, LuaRuntimeError> {
            Ok(match query {
                SnapshotQuery::Projects => SnapshotReply::Projects(
                    self.projects
                        .iter()
                        .map(|name| Board {
                            id: BoardId::new(format!("B-{name}")).unwrap(),
                            name: (*name).to_owned(),
                            repo_root: None,
                            git_common_dir: None,
                            created_at_ms: 1,
                        })
                        .collect(),
                ),
                SnapshotQuery::FleetThreads { state, limit } => SnapshotReply::FleetThreads(
                    self.threads
                        .iter()
                        .filter(|item| state.is_none_or(|state| item.thread.state == state))
                        .take(limit.map_or(usize::MAX, |limit| usize::try_from(limit).unwrap()))
                        .cloned()
                        .collect(),
                ),
                SnapshotQuery::Thread { .. } => SnapshotReply::Thread(None),
                SnapshotQuery::Threads { .. } => SnapshotReply::Threads(Vec::new()),
                SnapshotQuery::Cards { .. } => SnapshotReply::Cards(Vec::new()),
            })
        }
    }

    fn fleet_thread(
        project: &str,
        number: u64,
        channel: &str,
        state: ThreadState,
        leased_by: Option<&str>,
        labels: &[&str],
    ) -> FleetThread {
        let mut thread = thread(number, NOW_MS, leased_by);
        thread.channel_name = channel.to_owned();
        thread.state = state;
        thread.labels = labels.iter().map(|label| (*label).to_owned()).collect();
        FleetThread {
            board: project.to_owned(),
            thread,
        }
    }

    #[test]
    fn automation_audit_is_a_sunday_workspace_digest() {
        let starter = STARTER_AUTOMATIONS
            .iter()
            .find(|starter| starter.name == "std.automation_audit")
            .unwrap();
        assert_eq!(starter.kind, StarterKind::Schedule);
        assert_eq!(starter.cron, Some("0 10 * * 0"));
        assert_eq!(starter.schedule_mode, Some(ScheduleMode::WorkspaceDigest));
    }

    #[test]
    fn automation_audit_turns_recurring_patterns_into_opportunities() {
        use ThreadState::{Done, Open};
        let fleet = Fleet {
            projects: vec!["app", "docs", "idle"],
            threads: vec![
                fleet_thread("app", 1, "backend", Open, Some("claude-1"), &["deps"]),
                fleet_thread("app", 2, "backend", Open, None, &["deps", "needs-pickup"]),
                fleet_thread("app", 3, "backend", Open, None, &["deps"]),
                fleet_thread("app", 4, "backend", Open, None, &["needs-review"]),
                fleet_thread("docs", 1, "general", Open, None, &["stale"]),
                fleet_thread("app", 5, "backend", Done, None, &["deps", "missing-result"]),
                fleet_thread("docs", 2, "general", Done, None, &["needs-pickup"]),
                fleet_thread("docs", 3, "general", Done, None, &[]),
            ],
        };
        let plan = run("std.automation_audit", json!({}), &fleet);
        assert!(plan.mutations.is_empty(), "the audit only reports");
        let result = &plan.result;
        assert_eq!(result["project_count"], json!(3));
        assert_eq!(result["open_threads"], json!(5));
        assert_eq!(result["done_threads"], json!(3));
        assert_eq!(result["truncated"], json!(false));
        assert_eq!(
            result["projects"]["app"],
            json!({ "open": 4, "done": 1, "leased": 1, "unclaimed": 3 })
        );
        assert_eq!(
            result["projects"]["docs"],
            json!({ "open": 1, "done": 2, "leased": 0, "unclaimed": 1 })
        );
        assert_eq!(
            result["projects"]["idle"],
            json!({ "open": 0, "done": 0, "leased": 0, "unclaimed": 0 })
        );
        assert_eq!(
            result["top_labels"][0],
            json!({ "name": "deps", "count": 4 })
        );
        assert_eq!(
            result["top_labels"][1],
            json!({ "name": "needs-pickup", "count": 2 })
        );
        assert_eq!(
            result["top_channels"],
            json!([{ "name": "backend", "count": 5 }, { "name": "general", "count": 3 }])
        );
        assert_eq!(
            result["flagged_counts"],
            json!({ "needs-pickup": 1, "needs-review": 1, "stale": 1 })
        );
        assert_eq!(result["flagged"]["needs-pickup"], json!(["app#2"]));
        assert_eq!(result["flagged"]["stale"], json!(["docs#1"]));
        assert_eq!(result["unresolved_done_count"], json!(2));
        assert_eq!(result["unresolved_done"], json!(["app#5", "docs#2"]));

        let opportunities = result["opportunities"].as_array().unwrap();
        let kinds: Vec<_> = opportunities
            .iter()
            .map(|item| item["kind"].as_str().unwrap())
            .collect();
        assert_eq!(
            kinds,
            [
                "label_hook",
                "channel_triage",
                "label_cleanup",
                "pickup_routing",
                "review_digest",
                "stale_followup",
            ],
            "heaviest first, then by kind"
        );
        assert_eq!(result["opportunity_count"], json!(6));
        assert_eq!(opportunities[0]["count"], json!(4));
        assert!(
            opportunities[0]["detail"]
                .as_str()
                .is_some_and(|detail| detail.contains("Label deps recurs on 4 threads"))
        );
        assert!(
            opportunities[1]["detail"]
                .as_str()
                .is_some_and(|detail| detail.contains("#backend holds 3 unclaimed"))
        );
        for item in opportunities {
            let fields: Vec<_> = item.as_object().unwrap().keys().cloned().collect();
            assert_eq!(fields, ["count", "detail", "kind"]);
        }
    }

    #[test]
    fn automation_audit_of_an_empty_workspace_has_no_empty_tables() {
        let fleet = Fleet {
            projects: Vec::new(),
            threads: Vec::new(),
        };
        let plan = run("std.automation_audit", json!({}), &fleet);
        let result = plan.result.as_object().unwrap();
        assert_eq!(result["project_count"], json!(0));
        assert_eq!(result["opportunity_count"], json!(0));
        assert_eq!(result["unresolved_done_count"], json!(0));
        for absent in [
            "projects",
            "top_labels",
            "top_channels",
            "flagged",
            "flagged_counts",
            "unresolved_done",
            "opportunities",
        ] {
            assert!(!result.contains_key(absent), "{absent} should be absent");
        }
        assert!(plan.mutations.is_empty());
    }
}
