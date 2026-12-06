//! Publish checks, in-process sandbox runs, and runs inside the real confined
//! `slateyard-lua-worker` subprocess.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers outside #[test] functions should fail loudly, as clippy.toml allows in tests"
)]

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::path::Path;
use std::time::{Duration, Instant};

use serde_json::json;
use slateyard_lua::validate::{check_format, extract_dependencies, lint};
use slateyard_lua::{
    ExecutionContext, ExecutionLimits, LuaRuntimeError, ModuleRequest, ResolvedModule,
    ScriptContext, SnapshotQuery, SnapshotReader, SnapshotReply, TriggerContext, ValidationError,
    WorkerSupervisor, format_lua, run_script, source_digest, validate_package,
    validate_package_address, verify_dependency_graph,
};
use slateyard_model::{
    Board, BoardId, Card, CardId, ChannelId, Epoch, ErrorCode, FleetThread, LockedDependency,
    ProposedMutation, SchemaId, Thread, ThreadId, ThreadNumber, ThreadState,
};

const LIB_CARDS: &str = r#"local M = {}

function M.latest(host, thread_id, card_type)
	local cards = host.cards(thread_id, { type = card_type, order = "newest", limit = 1 })
	return cards[1]
end

function M.summary(card)
	if card == nil then
		return "no result yet"
	end
	return card.data.summary
end

return M
"#;

const REVIEW_HANDOFF: &str = r#"local cards = require("lib.cards")
local slateyard = require("slateyard")

return function(args)
	local thread = slateyard.thread(args.thread)
	if thread == nil then
		error("thread " .. tostring(args.thread) .. " not found")
	end
	local latest = cards.latest(slateyard, thread.number, "result")
	slateyard.post(thread.number, "handoff", {
		summary = "Ready for review: " .. cards.summary(latest),
		branch = args.branch,
	})
	slateyard.label(thread.number, "needs-review")
	slateyard.release(thread.number, { done = false, keep_session = true })
	return {
		thread = thread.number,
		reviewer = args.reviewer,
		handed_off_by = slateyard.actor(),
		at = slateyard.now(),
	}
end
"#;

const NOW_MS: i64 = 1_765_000_000_000;

fn worker() -> &'static Path {
    Path::new(env!("CARGO_BIN_EXE_slateyard-lua-worker"))
}

fn number(value: u64) -> ThreadNumber {
    ThreadNumber::new(value).unwrap()
}

fn thread(value: u64) -> Thread {
    Thread {
        id: ThreadId::new(format!("thread-{value}")).unwrap(),
        board_id: BoardId::new("board").unwrap(),
        channel_id: ChannelId::new("channel").unwrap(),
        channel_name: "backend".to_owned(),
        number: number(value),
        title: "Renew leases".to_owned(),
        external_key: Some("maintenance/2026-w49".to_owned()),
        state: ThreadState::Open,
        last_epoch: Epoch::new(1),
        active_lease: None,
        labels: vec!["lease".to_owned()],
        created_at_ms: NOW_MS,
        updated_at_ms: NOW_MS,
    }
}

fn card(thread: u64, card_type: &str, data: serde_json::Value) -> Card {
    Card {
        id: CardId::new(format!("card-{card_type}")).unwrap(),
        board_id: BoardId::new("board").unwrap(),
        thread_id: ThreadId::new(format!("thread-{thread}")).unwrap(),
        thread_number: number(thread),
        card_type: card_type.to_owned(),
        schema_id: SchemaId::new(format!("builtin-{card_type}")).unwrap(),
        actor: "agent-a".to_owned(),
        attempt_id: None,
        data,
        created_at_ms: NOW_MS,
    }
}

/// In-memory snapshot holding thread 7 with one `result` card.
#[derive(Default)]
struct FakeSnapshot {
    queries: RefCell<Vec<SnapshotQuery>>,
}

impl SnapshotReader for FakeSnapshot {
    fn query(&self, query: SnapshotQuery) -> Result<SnapshotReply, LuaRuntimeError> {
        self.queries.borrow_mut().push(query.clone());
        Ok(match query {
            SnapshotQuery::Thread { id } if id.get() == 7 => {
                SnapshotReply::Thread(Some(Box::new(thread(7))))
            }
            SnapshotQuery::Thread { .. } => SnapshotReply::Thread(None),
            SnapshotQuery::Threads { .. } => SnapshotReply::Threads(vec![thread(7)]),
            SnapshotQuery::Cards {
                thread, card_type, ..
            } if thread.get() == 7 => {
                let result = card(
                    7,
                    "result",
                    json!({ "summary": "Implemented lease renewal" }),
                );
                let matches = card_type.as_deref().is_none_or(|kind| kind == "result");
                SnapshotReply::Cards(if matches { vec![result] } else { Vec::new() })
            }
            SnapshotQuery::Cards { .. } => SnapshotReply::Error("no such thread".to_owned()),
            SnapshotQuery::Projects => SnapshotReply::Projects(vec![Board {
                id: BoardId::new("board").unwrap(),
                name: "app".to_owned(),
                repo_root: Some("/src/app".to_owned()),
                git_common_dir: None,
                created_at_ms: NOW_MS,
            }]),
            SnapshotQuery::FleetThreads { .. } => SnapshotReply::FleetThreads(vec![FleetThread {
                board: "app".to_owned(),
                thread: thread(7),
            }]),
        })
    }
}

fn context(entry_source: &str, libraries: BTreeMap<String, String>) -> ExecutionContext {
    ExecutionContext {
        actor: "agent-a".to_owned(),
        now_ms: NOW_MS,
        entry_name: "test.entry".to_owned(),
        entry_source: entry_source.to_owned(),
        libraries,
        input: json!({}),
        limits: ExecutionLimits::default(),
        context: ScriptContext::default(),
    }
}

fn handoff_context() -> ExecutionContext {
    let library = validate_package("lib.cards", LIB_CARDS).unwrap();
    let entry = validate_package("review.handoff", REVIEW_HANDOFF).unwrap();
    assert!(library.dependencies.is_empty());
    let graph = verify_dependency_graph("review.handoff", &entry.dependencies, |request| {
        (request == ModuleRequest::Latest("lib.cards")).then(|| ResolvedModule {
            name: "lib.cards".to_owned(),
            revision_id: None,
            revision: 1,
            digest: library.digest.clone(),
            source: LIB_CARDS.to_owned(),
            dependencies: Vec::new(),
        })
    })
    .unwrap();
    ExecutionContext {
        entry_name: "review.handoff".to_owned(),
        input: json!({ "thread": 7, "reviewer": "bob", "branch": "slateyard/7-renew" }),
        ..context(REVIEW_HANDOFF, graph.modules)
    }
}

fn expected_handoff_plan() -> slateyard_model::ScriptPlan {
    slateyard_model::ScriptPlan {
        result: json!({
            "thread": 7,
            "reviewer": "bob",
            "handed_off_by": "agent-a",
            "at": NOW_MS,
        }),
        mutations: vec![
            ProposedMutation::PostCard {
                thread: number(7),
                card_type: "handoff".to_owned(),
                data: json!({
                    "summary": "Ready for review: Implemented lease renewal",
                    "branch": "slateyard/7-renew",
                }),
            },
            ProposedMutation::AddLabel {
                thread: number(7),
                label: "needs-review".to_owned(),
            },
            ProposedMutation::ReleaseLease {
                thread: number(7),
                done: false,
                keep_session: true,
            },
        ],
    }
}

fn lint_failures(
    result: Result<slateyard_lua::ValidatedPackage, ValidationError>,
) -> Vec<slateyard_model::ScriptDiagnostic> {
    match result {
        Err(ValidationError::LintFailed { diagnostics }) => diagnostics,
        other => panic!("expected LintFailed, got {other:?}"),
    }
}

// ---------------------------------------------------------------- publish checks

#[test]
fn publish_accepts_formatted_library_and_runnable_and_locks_the_graph() {
    let library = validate_package("lib.cards", LIB_CARDS).unwrap();
    assert_eq!(library.digest, source_digest(LIB_CARDS));
    assert_eq!(library.digest.len(), 64);
    assert!(library.dependencies.is_empty());

    let entry = validate_package("review.handoff", REVIEW_HANDOFF).unwrap();
    assert_eq!(entry.dependencies, vec!["lib.cards".to_owned()]);

    let context = handoff_context();
    assert_eq!(
        context.libraries.keys().collect::<Vec<_>>(),
        vec!["lib.cards"]
    );
    assert_eq!(context.libraries["lib.cards"], LIB_CARDS);
}

#[test]
fn publish_rejects_unformatted_source_without_rewriting_it() {
    let source = "local x=1\nreturn x\n";
    let diagnostics = lint_failures(validate_package("lib.sloppy", source));
    let format = diagnostics.iter().find(|d| d.rule == "stylua").unwrap();
    assert_eq!((format.line, format.col), (1, 8));
    assert_eq!(format.severity, "error");
    assert!(format.message.contains("local x = 1"), "{}", format.message);
    // The formatted form passes, and its digest is of its own exact bytes.
    let fixed = validate_package("lib.sloppy", "local x = 1\nreturn x\n").unwrap();
    assert_eq!(fixed.digest, source_digest("local x = 1\nreturn x\n"));
    assert!(check_format("local x = 1\nreturn x\n").is_empty());
}

#[test]
fn publish_rejects_unused_variables_and_unknown_globals_with_positions() {
    let diagnostics = lint_failures(validate_package(
        "lib.lints",
        "local unused = 1\n\nreturn function()\n\treturn missing_global()\nend\n",
    ));
    let unused = diagnostics
        .iter()
        .find(|d| d.rule == "unused_variable")
        .unwrap();
    assert_eq!((unused.line, unused.col), (1, 7));
    assert_eq!(unused.severity, "warning");
    let unknown = diagnostics
        .iter()
        .find(|d| d.rule == "undefined_variable")
        .unwrap();
    assert_eq!((unknown.line, unknown.col), (4, 9));
    assert_eq!(unknown.severity, "error");
    assert!(
        unknown.message.contains("missing_global"),
        "{}",
        unknown.message
    );
}

#[test]
fn lint_knows_the_sandbox_and_the_host_api() {
    for removed in [
        "os.time()",
        "io.write(\"x\")",
        "debug.traceback()",
        "print(1)",
    ] {
        let found = lint(&format!("{removed}\n"));
        assert!(
            found
                .iter()
                .any(|d| d.rule == "undefined_variable" && d.message.contains("removed")),
            "{removed}: {found:?}"
        );
    }
    let api = "local slateyard = require(\"slateyard\")\n\nreturn function()\n\tslateyard.label(1, \"x\")\n\treturn slateyard.now()\nend\n";
    assert!(lint(api).is_empty(), "{:?}", lint(api));
    let misuse = lint("slateyard.label(1)\n");
    assert!(
        misuse
            .iter()
            .any(|d| d.rule == "incorrect_standard_library_use"),
        "{misuse:?}"
    );
}

#[test]
fn publish_rejects_dynamic_require() {
    let source = "local name = \"lib.cards\"\nlocal lib = require(name)\n\nreturn lib\n";
    let diagnostics = lint_failures(validate_package("lib.dynamic", source));
    assert_eq!(diagnostics.len(), 1, "{diagnostics:?}");
    assert_eq!(diagnostics[0].rule, "dynamic_require");
    assert_eq!((diagnostics[0].line, diagnostics[0].col), (2, 13));

    for bad in [
        "local r = require\n\nreturn r(\"lib.cards\")\n",
        "return require(\"lib.cards\" .. \"x\")\n",
        "return require(\"Bad/Name\")\n",
    ] {
        assert!(extract_dependencies(bad).is_err(), "{bad}");
    }
    assert_eq!(
        extract_dependencies("local a = require(\"lib.b\")\nlocal b = require(\"lib.a\").x\nlocal c = require(\"lib.b\")\nlocal s = require(\"slateyard\")\n\nreturn { a, b, c, s }\n")
            .unwrap(),
        vec!["lib.a".to_owned(), "lib.b".to_owned()]
    );
}

fn module_source(name: &str, revision: u32) -> String {
    format!("-- {name}@{revision}\nreturn {{}}\n")
}

fn lock(name: &str, revision: u32) -> LockedDependency {
    LockedDependency {
        name: name.to_owned(),
        revision,
        digest: source_digest(&module_source(name, revision)),
        revision_id: None,
    }
}

fn module(name: &str, revision: u32, deps: &[(&str, u32)]) -> ResolvedModule {
    let source = module_source(name, revision);
    ResolvedModule {
        name: name.to_owned(),
        revision_id: None,
        revision,
        digest: source_digest(&source),
        source,
        dependencies: deps.iter().map(|(dep, rev)| lock(dep, *rev)).collect(),
    }
}

/// A fake registry: `lib.b` has two revisions; every other library has revision 1.
fn registry(request: ModuleRequest<'_>) -> Option<ResolvedModule> {
    let (name, revision) = match request {
        ModuleRequest::Latest("lib.b") => ("lib.b", 2),
        ModuleRequest::Latest(name) => (name, 1),
        ModuleRequest::Locked(lock) => (lock.name.as_str(), lock.revision),
    };
    let found = match (name, revision) {
        ("lib.a", 1) => module("lib.a", 1, &[("lib.x", 1), ("lib.y", 1)]),
        ("lib.x", 1) => module("lib.x", 1, &[("lib.y", 1)]),
        ("lib.y", 1) => module("lib.y", 1, &[("lib.a", 1)]),
        ("lib.b", 1) => module("lib.b", 1, &[("lib.leaf", 1)]),
        ("lib.b", 2) => module("lib.b", 2, &[]),
        ("lib.root", 1) => module("lib.root", 1, &[]),
        ("lib.back", 1) => module("lib.back", 1, &[("app.main", 1)]),
        ("lib.leaf", 1) => module("lib.leaf", 1, &[]),
        ("lib.uses-b1", 1) => module("lib.uses-b1", 1, &[("lib.b", 1), ("lib.leaf", 1)]),
        ("lib.d", 1) => module("lib.d", 1, &[("lib.leaf", 1)]),
        _ => return None,
    };
    Some(found)
}

#[test]
fn dependency_graph_rejects_cycles_missing_packages_and_tampered_sources() {
    let cycle = verify_dependency_graph("app.main", &["lib.a".to_owned()], registry).unwrap_err();
    assert_eq!(
        cycle,
        ValidationError::ImportCycle {
            cycle: vec![
                "lib.a".into(),
                "lib.x".into(),
                "lib.y".into(),
                "lib.a".into()
            ]
        }
    );
    assert_eq!(cycle.code(), ErrorCode::LintFailed);

    let back = verify_dependency_graph("app.main", &["lib.back".to_owned()], registry).unwrap_err();
    assert!(
        matches!(back, ValidationError::ImportCycle { ref cycle } if cycle.first().map(String::as_str) == Some("app.main")),
        "{back:?}"
    );
    let own = verify_dependency_graph("app.main", &["app.main".to_owned()], registry).unwrap_err();
    assert!(
        matches!(own, ValidationError::ImportCycle { .. }),
        "{own:?}"
    );

    let missing =
        verify_dependency_graph("app.main", &["lib.nope".to_owned()], registry).unwrap_err();
    assert_eq!(missing.code(), ErrorCode::NotFound);

    let tampered = verify_dependency_graph("app.main", &["lib.leaf".to_owned()], |request| {
        registry(request).map(|mut found| {
            found.source.push_str("-- changed\n");
            found
        })
    })
    .unwrap_err();
    assert!(
        matches!(tampered, ValidationError::DigestMismatch { .. }),
        "{tampered:?}"
    );

    let locked = verify_dependency_graph(
        "app.main",
        &[
            "lib.leaf".to_owned(),
            "lib.root".to_owned(),
            "slateyard".to_owned(),
        ],
        registry,
    )
    .unwrap();
    let names: Vec<_> = locked
        .dependencies
        .iter()
        .map(|dep| dep.name.as_str())
        .collect();
    assert_eq!(names, ["lib.leaf", "lib.root"]);
    assert_eq!(locked.dependencies[0], lock("lib.leaf", 1));
}

#[test]
fn transitive_dependencies_keep_the_revisions_their_library_locked() {
    // `lib.uses-b1` was published against lib.b@1. lib.b@2 is now the latest, but publishing
    // a script that only requires lib.uses-b1 keeps lib.b@1 instead of re-resolving it.
    let mut requests = Vec::new();
    let graph = verify_dependency_graph("app.main", &["lib.uses-b1".to_owned()], |request| {
        requests.push(format!("{request:?}"));
        registry(request)
    })
    .unwrap();
    assert_eq!(
        graph.dependencies,
        [
            lock("lib.b", 1),
            lock("lib.leaf", 1),
            lock("lib.uses-b1", 1)
        ]
    );
    assert_eq!(graph.modules["lib.b"], module_source("lib.b", 1));
    assert!(
        requests
            .iter()
            .all(|request| !request.contains("Latest(\"lib.b\")")),
        "lib.b must never be re-resolved to its latest revision: {requests:?}"
    );
}

#[test]
fn a_diamond_that_needs_two_revisions_of_one_library_is_rejected() {
    // The script requires lib.b (latest: 2) and lib.uses-b1, which locked lib.b@1.
    let conflict = verify_dependency_graph(
        "app.main",
        &["lib.b".to_owned(), "lib.uses-b1".to_owned()],
        registry,
    )
    .unwrap_err();
    assert_eq!(
        conflict,
        ValidationError::DependencyConflict {
            name: "lib.b".to_owned(),
            locked: 2,
            required: 1,
            required_by: "lib.uses-b1".to_owned(),
        }
    );
    assert_eq!(conflict.code(), ErrorCode::InvalidInput);

    // Two libraries that agree on a shared dependency are fine.
    let shared = verify_dependency_graph(
        "app.main",
        &["lib.d".to_owned(), "lib.leaf".to_owned()],
        registry,
    )
    .unwrap();
    assert_eq!(shared.dependencies, [lock("lib.d", 1), lock("lib.leaf", 1)]);
}

#[test]
fn timeouts_map_to_the_timeout_error_code() {
    assert_eq!(
        LuaRuntimeError::Timeout { timeout_ms: 1 }.code(),
        ErrorCode::Timeout
    );
    assert_eq!(ErrorCode::Timeout.exit_code(), 4);
    assert_eq!(
        LuaRuntimeError::InstructionBudget { limit: 1 }.code(),
        ErrorCode::ScriptError
    );
}

// ---------------------------------------------------------------- sandbox runs

#[test]
fn handoff_script_produces_the_exact_plan_in_process() {
    let snapshot = FakeSnapshot::default();
    let plan = run_script(&handoff_context(), &snapshot).unwrap();
    assert_eq!(plan, expected_handoff_plan());
    assert_eq!(
        snapshot.queries.borrow().as_slice(),
        [
            SnapshotQuery::Thread { id: number(7) },
            SnapshotQuery::Cards {
                thread: number(7),
                card_type: Some("result".to_owned()),
                order_newest: true,
                limit: Some(1),
            },
        ]
    );
}

#[test]
fn handoff_script_produces_the_exact_plan_in_the_worker_subprocess() {
    let snapshot = FakeSnapshot::default();
    let plan = WorkerSupervisor::execute(worker(), &handoff_context(), &snapshot).unwrap();
    assert_eq!(plan, expected_handoff_plan());
    assert_eq!(snapshot.queries.borrow().len(), 2);
}

#[test]
fn missing_thread_is_a_script_error() {
    let mut ctx = handoff_context();
    ctx.input = json!({ "thread": 99, "reviewer": "bob" });
    let error = WorkerSupervisor::execute(worker(), &ctx, &FakeSnapshot::default()).unwrap_err();
    assert!(
        matches!(&error, LuaRuntimeError::Script { message } if message.contains("thread 99 not found")),
        "{error:?}"
    );
    assert_eq!(error.code(), ErrorCode::ScriptError);
}

#[test]
fn infinite_loop_is_stopped_by_the_instruction_budget() {
    let source = "return function()\n\twhile true do\n\tend\nend\n";
    let ctx = context(source, BTreeMap::new());
    let started = Instant::now();
    let error = WorkerSupervisor::execute(worker(), &ctx, &FakeSnapshot::default()).unwrap_err();
    assert_eq!(
        error,
        LuaRuntimeError::InstructionBudget { limit: 2_000_000 }
    );
    assert!(started.elapsed() < Duration::from_secs(5));

    let error = run_script(&ctx, &FakeSnapshot::default()).unwrap_err();
    assert_eq!(
        error,
        LuaRuntimeError::InstructionBudget { limit: 2_000_000 }
    );
}

#[test]
fn pcall_cannot_swallow_the_instruction_budget() {
    let source = "return function()\n\twhile true do\n\t\tpcall(function()\n\t\t\twhile true do\n\t\t\tend\n\t\tend)\n\tend\nend\n";
    let error =
        run_script(&context(source, BTreeMap::new()), &FakeSnapshot::default()).unwrap_err();
    assert_eq!(
        error,
        LuaRuntimeError::InstructionBudget { limit: 2_000_000 }
    );
}

#[test]
fn wall_clock_timeout_stops_a_loop_with_an_unlimited_budget() {
    let mut ctx = context(
        "return function()\n\twhile true do\n\tend\nend\n",
        BTreeMap::new(),
    );
    ctx.limits.max_instructions = u64::MAX;
    ctx.limits.timeout_ms = 300;
    let error = run_script(&ctx, &FakeSnapshot::default()).unwrap_err();
    assert_eq!(error, LuaRuntimeError::Timeout { timeout_ms: 300 });
}

#[test]
fn watchdog_kills_a_worker_stuck_inside_a_c_function() {
    // Backtracking pattern matching runs inside one C call, where the instruction hook
    // never fires; only the external watchdog can stop it.
    let source =
        "return function()\n\treturn string.find(string.rep(\"a\", 20000), \".-.-.-.-b\")\nend\n";
    let mut ctx = context(source, BTreeMap::new());
    ctx.limits.timeout_ms = 500;
    let started = Instant::now();
    let error = WorkerSupervisor::execute(worker(), &ctx, &FakeSnapshot::default()).unwrap_err();
    assert_eq!(error, LuaRuntimeError::Timeout { timeout_ms: 500 });
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "{:?}",
        started.elapsed()
    );
}

#[test]
fn memory_bomb_is_stopped_by_the_heap_limit() {
    let source = "return function()\n\tlocal t = {}\n\twhile true do\n\t\tt[#t + 1] = string.rep(\"a\", 65536)\n\tend\nend\n";
    let ctx = context(source, BTreeMap::new());
    let limit = 16 * 1024 * 1024;
    let error = WorkerSupervisor::execute(worker(), &ctx, &FakeSnapshot::default()).unwrap_err();
    assert_eq!(error, LuaRuntimeError::MemoryLimit { limit });
    let error = run_script(&ctx, &FakeSnapshot::default()).unwrap_err();
    assert_eq!(error, LuaRuntimeError::MemoryLimit { limit });

    let caught = "return function()\n\twhile true do\n\t\tpcall(function()\n\t\t\tlocal t = {}\n\t\t\twhile true do\n\t\t\t\tt[#t + 1] = string.rep(\"a\", 65536)\n\t\t\tend\n\t\tend)\n\tend\nend\n";
    let error =
        run_script(&context(caught, BTreeMap::new()), &FakeSnapshot::default()).unwrap_err();
    assert_eq!(error, LuaRuntimeError::MemoryLimit { limit });
}

#[test]
fn sandbox_escape_attempts_are_blocked() {
    let probe = r#"return function()
	return {
		os = type(os),
		io = type(io),
		debug = type(debug),
		load = type(load),
		loadfile = type(loadfile),
		dofile = type(dofile),
		collectgarbage = type(collectgarbage),
		package = type(package),
		coroutine = type(coroutine),
		print = type(print),
		dump = type(string.dump),
		string_meta_dump = type(getmetatable("").__index.dump),
		require = type(require),
		slateyard = type(slateyard),
	}
end
"#;
    let plan = WorkerSupervisor::execute(
        worker(),
        &context(probe, BTreeMap::new()),
        &FakeSnapshot::default(),
    )
    .unwrap();
    assert_eq!(
        plan.result,
        json!({
            "os": "nil", "io": "nil", "debug": "nil", "load": "nil", "loadfile": "nil",
            "dofile": "nil", "collectgarbage": "nil", "package": "nil", "coroutine": "nil",
            "print": "nil", "dump": "nil", "string_meta_dump": "nil",
            "require": "function", "slateyard": "table",
        })
    );
    assert!(plan.mutations.is_empty());

    for (attempt, expected) in [
        ("os.execute(\"id\")", "os"),
        ("io.open(\"/etc/passwd\")", "io"),
        ("debug.getregistry()", "debug"),
        ("load(\"return 1\")()", "load"),
        ("dofile(\"/etc/passwd\")", "dofile"),
        ("package.loadlib(\"x\", \"y\")", "package"),
        ("string.dump(function() end)", "dump"),
        ("require(\"evil\")", "evil"),
        ("require(\"os\")", "os"),
    ] {
        let source = format!("return function()\n\t{attempt}\nend\n");
        let error = WorkerSupervisor::execute(
            worker(),
            &context(&source, BTreeMap::new()),
            &FakeSnapshot::default(),
        )
        .unwrap_err();
        assert!(
            matches!(&error, LuaRuntimeError::Script { message } if message.contains(expected)),
            "{attempt}: {error:?}"
        );
    }

    // Precompiled bytecode is rejected even through the host's own loader.
    let bytecode = "\x1bLua\x54\x00";
    let error = run_script(
        &context(bytecode, BTreeMap::new()),
        &FakeSnapshot::default(),
    )
    .unwrap_err();
    assert!(matches!(error, LuaRuntimeError::Script { .. }), "{error:?}");
}

#[test]
fn mutation_cap_rejects_the_whole_plan() {
    let source = "return function()\n\tfor i = 1, 51 do\n\t\tslateyard.label(7, \"l\" .. i)\n\tend\n\treturn \"done\"\nend\n";
    let error = WorkerSupervisor::execute(
        worker(),
        &context(source, BTreeMap::new()),
        &FakeSnapshot::default(),
    )
    .unwrap_err();
    assert_eq!(error, LuaRuntimeError::MutationLimit { limit: 50 });

    let caught = "return function()\n\tfor i = 1, 51 do\n\t\tpcall(slateyard.label, 7, \"l\" .. i)\n\tend\n\treturn \"done\"\nend\n";
    let error =
        run_script(&context(caught, BTreeMap::new()), &FakeSnapshot::default()).unwrap_err();
    assert_eq!(error, LuaRuntimeError::MutationLimit { limit: 50 });

    let exactly =
        "return function()\n\tfor i = 1, 50 do\n\t\tslateyard.label(7, \"l\" .. i)\n\tend\nend\n";
    let plan = run_script(&context(exactly, BTreeMap::new()), &FakeSnapshot::default()).unwrap();
    assert_eq!(plan.mutations.len(), 50);
    assert_eq!(plan.result, serde_json::Value::Null);
}

#[test]
fn output_cap_rejects_oversized_results() {
    let source = "return function()\n\treturn string.rep(\"a\", 300000)\nend\n";
    let error = WorkerSupervisor::execute(
        worker(),
        &context(source, BTreeMap::new()),
        &FakeSnapshot::default(),
    )
    .unwrap_err();
    assert_eq!(error, LuaRuntimeError::OutputTooLarge { limit: 256 * 1024 });
}

#[test]
fn host_api_validates_arguments_and_covers_every_mutation() {
    let source = r#"return function()
	local threads = slateyard.threads({
		channel = "backend",
		state = "open",
		label = "lease",
		external_key = "maintenance/2026-w49",
	})
	slateyard.unlabel(threads[1].number, "lease")
	slateyard.renew(7, 600)
	slateyard.renew(7)
	slateyard.release(7)
	local ok, err = pcall(slateyard.threads, { colour = "red" })
	local bad_state = pcall(slateyard.threads, { state = "sleeping" })
	local zero = pcall(slateyard.label, 0, "x")
	return {
		count = #threads,
		key = threads[1].external_key,
		ok = ok,
		err = err,
		bad_state = bad_state,
		zero = zero,
	}
end
"#;
    let snapshot = FakeSnapshot::default();
    let plan = run_script(&context(source, BTreeMap::new()), &snapshot).unwrap();
    assert_eq!(plan.result["count"], json!(1));
    assert_eq!(plan.result["key"], json!("maintenance/2026-w49"));
    assert_eq!(plan.result["ok"], json!(false));
    assert!(
        plan.result["err"]
            .as_str()
            .unwrap()
            .contains("unknown option colour"),
        "{}",
        plan.result
    );
    assert_eq!(plan.result["bad_state"], json!(false));
    assert_eq!(plan.result["zero"], json!(false));
    assert_eq!(
        plan.mutations,
        vec![
            ProposedMutation::RemoveLabel {
                thread: number(7),
                label: "lease".to_owned()
            },
            ProposedMutation::RenewLease {
                thread: number(7),
                ttl_secs: Some(600)
            },
            ProposedMutation::RenewLease {
                thread: number(7),
                ttl_secs: None
            },
            ProposedMutation::ReleaseLease {
                thread: number(7),
                done: false,
                keep_session: false
            },
        ]
    );
    assert_eq!(
        snapshot.queries.borrow()[0],
        SnapshotQuery::Threads {
            channel: Some("backend".to_owned()),
            state: Some(ThreadState::Open),
            label: Some("lease".to_owned()),
            external_key: Some("maintenance/2026-w49".to_owned()),
        }
    );
}

#[test]
fn entry_must_return_a_function_and_errors_carry_the_line() {
    let error = run_script(
        &context("return 42\n", BTreeMap::new()),
        &FakeSnapshot::default(),
    )
    .unwrap_err();
    assert!(
        matches!(&error, LuaRuntimeError::Script { message } if message.contains("must return a function")),
        "{error:?}"
    );
    let error = run_script(
        &context(
            "return function()\n\tlocal x = nil\n\treturn x.y\nend\n",
            BTreeMap::new(),
        ),
        &FakeSnapshot::default(),
    )
    .unwrap_err();
    assert!(
        matches!(&error, LuaRuntimeError::Script { message } if message.contains("test.entry:3")),
        "{error:?}"
    );
}

#[test]
fn worker_reports_a_missing_binary() {
    let error = WorkerSupervisor::execute(
        Path::new("/nonexistent/slateyard-lua-worker"),
        &context("return function() end\n", BTreeMap::new()),
        &FakeSnapshot::default(),
    )
    .unwrap_err();
    assert!(matches!(error, LuaRuntimeError::Worker { .. }), "{error:?}");
}

#[test]
fn context_and_qualify_describe_where_a_script_runs() {
    let source = "local slateyard = require(\"slateyard\")\n\nreturn function()\n\tlocal ctx = slateyard.context()\n\treturn {\n\t\tproject = ctx.project,\n\t\ttrigger = ctx.trigger.kind,\n\t\tname = ctx.trigger.name,\n\t\tread_only = ctx.read_only,\n\t\tlocal_ref = slateyard.qualify(7),\n\t\tother_ref = slateyard.qualify(3, \"web\"),\n\t}\nend\n";
    let mut ctx = context(source, BTreeMap::new());
    ctx.context = ScriptContext {
        project: Some("app".to_owned()),
        trigger: TriggerContext {
            kind: "hook".to_owned(),
            name: Some("flag".to_owned()),
            event_kind: Some("card.posted".to_owned()),
            mode: None,
        },
        read_only: false,
    };
    let plan = run_script(&ctx, &FakeSnapshot::default()).unwrap();
    assert_eq!(
        plan.result,
        json!({
            "project": "app",
            "trigger": "hook",
            "name": "flag",
            "read_only": false,
            "local_ref": "app#7",
            "other_ref": "web#3",
        })
    );

    // Without a project, qualify needs one spelled out.
    let unqualified = "local slateyard = require(\"slateyard\")\n\nreturn function()\n\treturn slateyard.qualify(7)\nend\n";
    let error = run_script(
        &context(unqualified, BTreeMap::new()),
        &FakeSnapshot::default(),
    )
    .unwrap_err();
    assert!(
        error.to_string().contains("this run has no project"),
        "{error}"
    );
}

#[test]
fn read_only_runs_see_every_project_but_cannot_write() {
    let digest = "local slateyard = require(\"slateyard\")\n\nreturn function()\n\tlocal projects = slateyard.projects()\n\tlocal threads = slateyard.fleet_threads({ state = \"open\", limit = 5 })\n\treturn {\n\t\tproject = projects[1].name,\n\t\tcount = #threads,\n\t\tref = slateyard.qualify(threads[1].number, threads[1].project),\n\t}\nend\n";
    let mut ctx = context(digest, BTreeMap::new());
    ctx.context.read_only = true;
    let snapshot = FakeSnapshot::default();
    let plan = run_script(&ctx, &snapshot).unwrap();
    assert_eq!(
        plan.result,
        json!({"project": "app", "count": 1, "ref": "app#7"})
    );
    assert!(plan.mutations.is_empty());
    assert_eq!(
        snapshot.queries.borrow().as_slice(),
        [
            SnapshotQuery::Projects,
            SnapshotQuery::FleetThreads {
                state: Some(ThreadState::Open),
                limit: Some(5),
            },
        ]
    );

    for write in [
        "slateyard.post(7, \"note\", { text = \"hi\" })",
        "slateyard.label(7, \"stale\")",
        "slateyard.release(7)",
    ] {
        let source = format!(
            "local slateyard = require(\"slateyard\")\n\nreturn function()\n\t{write}\nend\n"
        );
        let mut ctx = context(&source, BTreeMap::new());
        ctx.context.read_only = true;
        let error = run_script(&ctx, &FakeSnapshot::default()).unwrap_err();
        assert!(
            error.to_string().contains("this run is read-only"),
            "{write}: {error}"
        );
    }

    let unknown = "local slateyard = require(\"slateyard\")\n\nreturn function()\n\treturn slateyard.fleet_threads({ owner = \"x\" })\nend\n";
    let error =
        run_script(&context(unknown, BTreeMap::new()), &FakeSnapshot::default()).unwrap_err();
    assert!(error.to_string().contains("owner"), "{error}");
}

#[test]
fn format_lua_applies_the_publish_style_and_addresses_allow_local() {
    let formatted = format_lua("return function(args)\n  return {a=1}\nend").unwrap();
    assert_eq!(
        formatted,
        "return function(args)\n\treturn { a = 1 }\nend\n"
    );
    assert!(
        validate_package(
            "x",
            "local slateyard = require(\"slateyard\")\nreturn function() end\n"
        )
        .is_ok()
    );
    assert!(format_lua("return function(").is_err());

    assert!(validate_package_address("local:review.tidy").is_ok());
    assert!(validate_package_address("std.finish").is_ok());
    assert!(validate_package_address("local:").is_err());
    assert!(validate_package_address("local:Bad Name").is_err());

    let entry =
        "local tidy = require(\"local:lib.tidy\")\n\nreturn function()\n\treturn tidy\nend\n";
    let package = validate_package("job", entry).unwrap();
    assert_eq!(package.dependencies, vec!["local:lib.tidy".to_owned()]);
}
