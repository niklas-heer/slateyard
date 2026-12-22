# Slateyard Architecture and Design

**Status:** Design baseline. Implementation has not started yet.

This document specifies the architecture for Slateyard: a local-first Rust coordination board, sandboxed Lua script platform, and agent workbench.

## Design Goals

1. **SQLite is the single authority for board state and task ownership.** Every board mutation, its event record, and any resulting job or external effect intent commit in one transaction.
2. **Library-first workspace.** The core store, wire protocol, client, Lua runtime, and workbench runner live in reusable library crates. The daemon, CLI, and Dioxus desktop app are thin front ends over those libraries.
3. **Crash and expiry safety by construction.** Every lease attempt has a monotonically increasing epoch, a unique attempt ID, its own Git worktree path and branch, and durable intent records written before touching Git, tmux, or Latchrun.
4. **Strict credential boundary.** Secret values never enter Slateyard's process memory, SQLite database, or Lua VMs. Credentialed commands run through Latchrun over a narrow client library.
5. **UI decoupled from agent lifetimes.** Closing or restarting the Dioxus app closes a client socket and stops no agents, leases, hooks, or terminal sessions.

## Terminology

Use one term per concept across code, CLI, Lua API, and UI:

- **Board:** Top-level coordination space, usually mapped to one repository via `.slateyard.toml`. User-facing text calls a board a **project**.
- **Workspace:** Every project one daemon knows. Workspace scripts, hooks, and schedules are shared by all of them.
- **Channel:** Named stream inside a board (for example, `general`, `backend`, `security`).
- **Thread:** One task inside a channel, addressed by a short board-local number (for example, `42`). Its lifecycle state is `open`, `done`, or `cancelled`.
- **Card:** A message inside a thread. Every card has a type (`note`, `status`, `result`, `question`, `handoff`, and later `policy_denied`, or a custom type) validated against a fixed JSON Schema.
- **Actor:** A named participant (`claude-1`, `codex-2`, `human`). On a single-user machine, `SLATEYARD_AGENT` is an actor label, not an OS security boundary.
- **Operator:** The local human user who approves hooks and schedules, manages Latchrun profiles, and resolves attention items. The daemon treats only its default actor (`$USER`) as the operator. Socket callers may not act as the reserved actors `slateyard`, `hook:*`, or `schedule:*`; those belong to the daemon's own seeding, hook, and schedule runs. Runners export `SLATEYARD_AGENT` into every session they start.
- **Lease:** Time-bounded, exclusive claim on a thread.
- **Attempt:** One specific lease acquisition on a thread, identified by a unique ULID (`attempt_id`), a monotonic `epoch`, and a `lease_proof`.
- **Grant:** The active permission record tying an attempt to its allowed board writes and external effects. Revoked atomically on expiry, release, or completion.
- **Worktree:** A Git worktree directory and branch allocated exclusively to one attempt.
- **Runner:** A session backend (`tmux`, `t3`, `none`, and later `herdr`) that hosts and observes an agent.
- **Runner session:** A terminal session managed by a runner (distinct from a **Latchrun session**, which holds cached credentials in Latchrun).
- **Package / Revision / Library:** A named Lua 5.4 script unit published as immutable numbered revisions (`review.handoff@3`). A package imported via `require` is a library.
- **Hook:** An operator-approved binding from a project event to a pinned package revision, for one project or the whole workspace.
- **Daemon:** The single local background process that owns SQLite writes, scheduling, worker supervision, and recovery.

## Workspace Layout

Slateyard is a single Cargo workspace pinned to stable Rust `1.97.1` and edition `2024`.

| Crate | Workspace Dependencies | Responsibility |
| --- | --- | --- |
| `slateyard-model` | None | Typed IDs, domain structs, card types, events, lease proofs, error codes, and worker input/plan types. |
| `slateyard-core` | `slateyard-model` | Public `Board` library. Owns SQLite (`rusqlite` bundled), migrations, JSON Schema Draft 2020-12 validation, lease state machine, idempotency receipts, and durable job/effect journals. Takes an injected `Clock` and `IdSource`. |
| `slateyard-api` | `slateyard-model` | Versioned wire requests, responses, error envelopes, and event stream messages. Keeps the wire protocol independent of SQLite rows. |
| `slateyard-client` | `slateyard-api` | Typed client over the local Unix socket, shared by the CLI and the Dioxus desktop app. |
| `slateyard-lua` | `slateyard-model` | Package checks (`selene-lib`, `stylua`), dependency graph locking, vendored Lua 5.4 (`mlua`) evaluation, and standalone confined worker entry point. |
| `slateyard-workbench` | `slateyard-model` | Git worktree provisioning/reconciliation and the `SessionBackend` trait (`tmux` and `none` in 0.1, `t3` for T3 Code threads; `herdr` later). |
| `slateyard-daemon` | `slateyard-core`, `slateyard-api`, `slateyard-lua`, `slateyard-workbench`, `latchrun-client` | Local Unix socket server, grants, Lua worker supervision, lease expiry sweeps, Latchrun dispatch, and startup recovery. |
| `slateyard-cli` | `slateyard-client`, `slateyard-api` | Human and agent CLI with `--json` output, stable exit codes, `wait`, `status`, `doctor`, and `agent-guide`. Starts the daemon lazily on first use. |
| `slateyard-ui` | `slateyard-client`, `slateyard-api` | Dioxus Desktop app. The only crate in the workspace that depends on Dioxus. |

### Lint and Build Policy

- `[workspace.lints.rust]`: `unsafe_code = "forbid"`, `unused_must_use = "deny"`.
- `[workspace.lints.clippy]`: `pedantic` and `nursery` at `priority = -1`, plus `unwrap_used`, `expect_used`, `indexing_slicing`, `arithmetic_side_effects`, `unreachable`, `unimplemented`, `unchecked_time_subtraction`, `todo`, `string_slice`, `panic_in_result_fn`, `panic`, `exit`, and `as_conversions` set to `"deny"`.
- `clippy.toml` enables `allow-unwrap-in-tests`, `allow-expect-in-tests`, `allow-panic-in-tests`, and `allow-indexing-slicing-in-tests`.
- `[profile.release]` enables `overflow-checks = true`.
- `unsafe_code = "forbid"` applies across all first-party crates and cannot be overridden per module. If Dioxus `rsx!` macro expansions trip an overridable Clippy lint in `slateyard-ui`, isolate a narrowly scoped, documented `#[allow(...)]` on that UI module rather than weakening workspace lints.

## SQLite Storage and Concurrency

### Schema Overview

- **Board structure:** `boards`, `channels`, `threads` (lifecycle state `open`, `done`, or `cancelled`, plus an optional `external_key` that a partial unique index keeps unique among a board's open threads, so `create_thread` with a key is create-or-get and a closed thread frees its key for the next cycle), `cards`, append-only `card_revisions`, `labels`, `thread_labels`, and `card_schemas` (immutable JSON Schema Draft 2020-12 revisions).
- **Ownership and leases:** `lease_attempts` stored separately from `threads`. Each thread tracks `last_epoch` and `current_attempt_id`. Each attempt records `attempt_id` (ULID), `actor`, `epoch`, `clock_id`, `deadline_ns`, `disposition` (`active`, `released`, `completed`, `expired`, `invalidated`), `grant_revoked_at`, and bindings to its worktree and runner session.
- **Durability and streaming:**
  - `events`: strictly increasing `seq`, `event_version`, `kind`, `actor`, `entity_id`, `causal_id`, and JSON payload. `board_id` is nullable since migration v6: fleet-wide events such as the ticks of a fleet-wide schedule belong to no board. The v6 rebuild keeps the `AUTOINCREMENT` counter, so a deleted newest `seq` is never reused.
  - `request_receipts`: keyed by `(actor, client_request_id)`. An identical retry returns the saved receipt without re-running side effects or extending leases. Reusing a request ID with different arguments returns a conflict.
  - `script_packages`, `script_revisions`, `hooks`, `jobs`, and `effect_intents`: durable records for Lua packages, hook runs, worktree/runner provisioning, and Latchrun dispatches.
  - `schedules` and `schedule_runs`: approved schedules (see [Schedules](#schedules)) and one row per fired tick and project. Two partial unique indexes, on `(schedule_id, tick_slot_ms)` for runs without a project and on `(schedule_id, tick_slot_ms, board_id)` for project runs, make each slot run at most once per project, even across restarts.
  - Migration v7 makes `script_packages.board_id`, `hooks.board_id`, and `schedule_runs.board_id` nullable (NULL means workspace), adds `approval_status`, `consecutive_failures`, and `disabled_reason` to hooks and schedules, hook filters (`board_filter`, `card_type_filter`, `label_filter`), `schedules.mode`, `schedule_runs.output_json`, and pins hooks and schedules by `script_revision_id`. Packages from before v7 stay project-local, and hooks and schedules that named them now use the `local:` address. `latchrun_aliases` keeps `board_id NOT NULL`: credentialed commands stay per project.
  - Migration v8 rebuilds `schedule_runs` so `status` may also be `skipped`, and adds an index on `(schedule_id, tick_slot_ms, status)` for settling a tick slot.

### SQLite Runtime Discipline

- Use bundled `rusqlite` in WAL mode with `synchronous = FULL` and `foreign_keys = ON`.
- Route all writes through one bounded writer queue using short `BEGIN IMMEDIATE` transactions.
- Never run Git commands, tmux calls, Lua evaluation, JSON Schema compilation, or Latchrun socket I/O inside a SQLite transaction.
- Snapshots for the UI and `wait` read current state and the `events.seq` cursor in one read transaction so no events are lost between snapshot load and stream subscription.
- Use SQLite's online backup API for backups. A backup file is created exclusively with mode `0600`. The copy holds no lease proof tokens or saved request receipts, and it is marked for rotation. The first daemon startup on a restored copy rotates the instance identity, invalidates prior leases, and flags any open external intents for manual reconciliation. A `wait` whose cursor is ahead of the restored log fails with `invalid_input`, so the caller reloads instead of waiting forever.

### Structured Cards and Schemas

- Built-in card types in 0.1: `note`, `status`, `result`, `question`, and `handoff` (plus `policy_denied` in 0.3).
- Custom card types register an immutable JSON Schema Draft 2020-12 revision (`slateyard schema add bench ./schemas/bench.schema.json`).
- `$ref` resolves only within a pinned local schema set. Schema bytes, payload size, and nesting depth are bounded.
- Validate payloads off the writer path, then re-verify the pinned schema ID and channel policy inside the write transaction. Changing a channel's default schema never breaks older cards.

## Lease State Machine

Thread lifecycle state is `open`, `done`, or `cancelled`. "Claimed" is derived from a live attempt (`clock_id` matches the current boot clock and `now < deadline`). Default lease TTL is 20 minutes (configurable down to 2 minutes for tight automated workers).

### Guarded vs. Unguarded Writes

- **Lease-guarded writes** require a live `lease_proof` matching `(instance_id, thread_id, attempt_id, epoch, actor)`:
  - `renew`
  - `release` / `release --done`
  - Progress posts from the active attempt (`status`, `result`, `handoff`, or `post --proof ...`)
  - Starting credentialed commands for the attempt (0.3)
- **Unguarded writes** do not require a lease proof and never extend a lease deadline:
  - Human replies (`note`), answers to `question` cards, and daemon or hook system cards (such as `policy_denied` or expiry notices).
  - Labels, cancelling a thread, and reopening one. Any named actor may do these, but a cancel never overrides a live lease.
- Posting an eligible progress card with a live `lease_proof` commits the card, renews the lease deadline from `now`, and writes both events in one SQLite transaction. A stale proof fails with `lease_expired` or `lease_stale`. A duplicate `client_request_id` returns the saved receipt without renewing again.

### Transitions

1. **Claim (`claim <thread>` or `claim --next`):** Requires an explicit actor name (`--agent` or `SLATEYARD_AGENT`; never defaults silently to `$USER`). Inside one write transaction, if the thread holds an expired attempt, run the shared expiry transition first. Then increment `last_epoch`, generate a new ULID `attempt_id`, insert the active attempt and grant, record worktree/runner intents, and emit `lease.claimed`.
2. **Renew (`renew` or progress post with live proof):** Check the proof and `now < deadline` under the write lock, then extend `deadline` from `now` within the TTL cap. An expired attempt cannot renew and must claim again.
3. **Release or complete (`release` / `release --done`):** Verify the live proof, clear `current_attempt_id`, revoke the attempt's grant, mark the attempt `released` or `completed` (setting thread state to `done` on `--done`), and enqueue runner stop (unless `--keep-session` is passed for inspection). A voluntary release of a `t3` attempt, with or without `--done`, never enqueues a stop: the holder proved it is letting go, so there is nothing to tell its thread.
4. **Unified expiry transition:** The periodic expiry sweep and the inline expiry inside `claim` and `cancel` execute the exact same atomic transition: mark the attempt `expired`, clear `current_attempt_id`, revoke its grant, emit `lease.expired` (whose `cause` is `sweep`, `takeover`, or `cancel`), and enqueue runner-stop and hook jobs. Neither a takeover nor a cancel can bypass cleanup.
5. **Cancel (`CancelThread`):** Moves an `open` thread to `cancelled` and emits `thread.cancelled`, with the trimmed `reason` (1 to 512 bytes, one line) in the payload when one is given. A live lease refuses the cancel with `lease_held`. If the lease is dead but not swept yet, run the shared expiry transition first. Cancelling a cancelled thread succeeds without an event, and cancelling a done thread fails with `invalid_input`.
6. **Reopen (`ReopenThread`):** Moves a `done` or `cancelled` thread back to `open` and emits `thread.reopened` with the `previous_state`. Earlier attempts stay closed, so the next claim gets a new epoch. Reopening an open thread succeeds without an event. If another open thread on the board has taken over the external key, the reopen fails with `already_exists` and names that thread.

A cancelled thread behaves like a done one everywhere else: it cannot be claimed, its questions and policy denials leave Attention, its external key is free, and it still accepts notes and labels. Reopening brings unanswered questions and policy denials back into Attention.

### Clock Continuity and Suspend

- Lease deadlines use a suspend-aware monotonic clock paired with a boot identity (`CLOCK_BOOTTIME` on Linux; `CLOCK_MONOTONIC_RAW` / `mach_continuous_time` on macOS), sampled *after* acquiring the SQLite write lock.
- A daemon restart within the same boot preserves live leases and reconnects to running sessions.
- A reboot invalidates old attempts on startup and reconciles their worktrees and sessions.
- If a laptop sleeps past a lease deadline and no other actor claimed the thread in between, the same actor may run `slateyard claim <thread> --resume` to open a new epoch starting from the prior attempt's latest commit (creating a fresh worktree path pinned to that commit, or explicitly reusing the preserved commit history).
- Civil UTC time (`jiff`) is used for display timestamps and cron schedules.

### Fencing Rules

A lease fences all guarded board writes and admission of new external effects. If an already-admitted external command finishes after expiry, Slateyard records its outcome against the expired attempt and leaves any successor attempt untouched.

## Agent-Shared Lua 5.4 Platform (0.2)

### Packaging and Validation

- Agents publish immutable, versioned packages (for example, `lib.cards@1`, `review.handoff@3`) containing Lua 5.4 source, entry point, host API version, capability manifest, and a digest-locked dependency graph.
- On publish, `slateyard-lua` checks formatting with `stylua --check` (rejecting unformatted input rather than rewriting, so the published digest always matches submitted bytes) and lints with `selene-lib` against a shipped `slateyard` standard-library definition.
- Validation rejects import cycles and returns structured line/column JSON diagnostics so an agent can fix errors in one turn.
- Publishing shares code only. Attaching a pinned revision to a hook or binding a Latchrun alias requires explicit operator confirmation.
- **Addressing:** A bare name (`review.handoff`) is a workspace package, shared by every project. `local:<name>` is the current project's own package, published with `--project-only`. A local package never shadows a workspace one, because the two live under different addresses. `std.*` is reserved for the starter catalog. A lock records the exact `revision_id` of each dependency, so a re-published name never changes a pinned graph.
- `script check` runs every publish check without publishing. With `--format`, check and publish run StyLua first and validate the formatted source, so the digest covers the bytes that were stored.
- **Starter catalog:** At startup the daemon seeds seven workspace packages as the `slateyard` system actor: `std.finish`, `std.result_gate`, `std.review_flag`, `std.lease_expired_triage`, `std.stale_sweep`, `std.maintenance_digest`, and `std.automation_audit`. Seeding is idempotent. `STARTER_AUTOMATIONS` in `slateyard-model` describes how each one is meant to be attached (by hand, as a hook, or as a schedule) for the UI.

### Sandbox and Snapshot-Plan Execution

- Scripts run in a fresh vendored Lua 5.4 VM (`mlua`) inside an OS-confined worker process with no filesystem access, no network access, no daemon socket, and no environment secrets.
- The Lua standard library exposes only safe subsets of `string`, `table`, `math`, `utf8`, and deterministic iteration helpers (`load`, `dofile`, `loadfile`, `os`, `io`, `debug`, `collectgarbage`, `string.dump`, and raw `package` access are removed).
- Each run enforces an instruction budget, Lua heap cap, output size cap, and an external process watchdog timeout.
- **Read-only snapshot pipe in, proposed mutation plan out:** The daemon opens a read-only SQLite snapshot at a pinned `events.seq` and serves `slateyard.*` reads to the confined worker over its stdio pipe. The worker still has zero sockets or OS access, every read sees one consistent snapshot, and the script returns a result table plus proposed mutations (and, in 0.3, optional named Latchrun intents if bound).
- The daemon validates the proposed plan against caller lease proof, operator grants, and snapshot predicates (such as expected thread/card versions) and commits all mutations and events in one SQLite transaction. A failed or rejected script changes nothing.
- **No `claim` in 0.2 Lua scripts:** Because scripts produce a deferred mutation plan rather than mutating mid-run, `claim` (which returns a new lease proof and provisions a worktree) stays a CLI/API operation in 0.2. Scripts operate under an existing caller proof or as a non-holder hook identity (hook posts never renew a holder's lease).
- **Loop prevention:** Jobs deduplicate by `(trigger_revision, event_seq)` or scheduled UTC tick. Causality ancestry blocks a hook from triggering itself recursively and caps chain depth and per-event work.

### Initial Lua Host API (`require("slateyard")`)

A runnable script returns `function(args)` (or `function(event)` for hooks) and returns a table. Libraries imported with `require("lib.name")` return a module table and receive capabilities only through explicit arguments.

- Read (pinned snapshot): `slateyard.thread(id)`, `slateyard.threads(filter)`, `slateyard.cards(thread_id, filter)`, `slateyard.actor()`, `slateyard.now()`
- Workspace reads: `slateyard.projects()` and `slateyard.fleet_threads({ state, limit })`, where each thread carries its `project`.
- Run context: `slateyard.context()` returns `project` (absent for a workspace digest), `trigger` (`kind` is `manual`, `hook`, or `schedule`, plus `name`, `event_kind`, and `mode`), and `read_only`. `slateyard.qualify(n, project)` returns `project#n`, defaulting to the run's project.
- Propose mutations: `slateyard.post(thread_id, card_type, body)`, `slateyard.label(thread_id, name)`, `slateyard.unlabel(thread_id, name)`, `slateyard.renew(thread_id)`, `slateyard.release(thread_id, opts)`

### Example: `lib.cards` and `review.handoff`

`slateyard-lua` runs this pair end to end in its tests, inside the real confined worker. The library receives the host API as an argument; the runnable hands a thread to a reviewer.

`lib.cards`:

```lua
local M = {}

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
```

`review.handoff`, run with `{ thread = 7, reviewer = "bob", branch = "slateyard/7-renew" }`, proposes a `handoff` card, adds the `needs-review` label, and releases the lease while keeping the session:

```lua
local cards = require("lib.cards")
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
```

## Workspace Automation

Hooks and schedules can belong to one project or to the whole workspace. A workspace hook or schedule pins a workspace package, never a `local:` one.

- **Hook filters:** A hook matches one event kind and may filter by `board_filter` (project names), `channel_filter`, `card_type_filter` (for `card.posted`), and `label_filter` (for `thread.labeled` and `thread.unlabeled`). The daemon applies every filter in Rust before it starts the worker. A workspace hook runs on the project of the event that triggered it, as `hook:<name>`.
- **Approval:** An `AddHook` or `AddSchedule` from a non-operator actor is stored with `approval_status = 'pending'` and disabled. It appears as an `approval_pending` Attention item. Only an operator can approve it, by enabling the hook or resuming the schedule. Anyone else gets `permission_denied`. Once approved, any actor may pause and resume it.
- **Circuit breaker:** Each failed run increments `consecutive_failures`, and a success resets it. At 5 in a row the daemon disables the hook or schedule, sets `disabled_reason` to `circuit_breaker: disabled after 5 consecutive failures`, and emits `hook.disabled` or `schedule.disabled`. A schedule settles a tick slot once every run in it has finished: the slot counts one failure if any project run failed, resets the count if none failed and at least one succeeded, and changes nothing if every run was skipped. Enabling it again resets the count.
- **Dry run:** `RunScript` with `dry_run` runs the script and validates its plan against the same limits, but commits nothing, writes no receipt, and returns the proposed mutations.
- **Attention:** `AttentionItem.board` is optional: workspace items (such as a pending workspace hook or a failed digest) have none. A project's status includes the workspace's pending approvals, because they apply to it too. Automation notes (actors `hook:*`, `schedule:*`, and `slateyard`) never count as a human answer to a `question` or `policy_denied` card.

## Schedules

A schedule emits a `schedule.tick` event on a fixed interval (`--every`) or a 5-field cron expression (`--cron`, with `--tz` for `UTC`, `local`, or an IANA zone). It belongs to one board, or to no board when added with `--all`.

- **Evaluation:** `slateyard-core::cron` evaluates cron expressions with `jiff`. When both day fields are restricted, a day matches either one (Vixie cron rule). A local time skipped by a daylight saving change does not fire, and a repeated local time fires once at the earlier instant.
- **Firing:** The daemon's schedule loop fires every due schedule in one store transaction. Each tick writes the event and an `emitted` run row together. After downtime, a schedule fires once for the latest missed slot, then moves to the next slot after now. Resuming a paused schedule also skips the slots it missed. A due slot still fires when no later slot can be computed (the cron search looks 40 years ahead); the schedule is then disabled with a `no next run time` reason.
- **Modes:** A schedule without a script is an `event` schedule: it only emits the tick. A schedule with a script is a `project_fanout` (the default) or a `workspace_digest`. A project fan-out runs on its own project, or once per registered project for a workspace schedule. A workspace digest runs once per tick, read-only, across every project, and stores the script's returned table as the run's `output_json`. A digest that proposes any mutation fails.
- **Scripts:** Each tick emits one `schedule.tick` event and one run row per target project. Every run goes through the same confined worker, read-only snapshot, and `apply_script_plan` path as a hook, as the non-holder actor `schedule:<name>`. A project change during the run triggers a retry. The plan's transaction marks the run `succeeded` and carries the run id as the `causal_id` of its events. A failed run is marked `failed` and appears as a `schedule_failed` Attention item until a later run succeeds or the schedule is removed. Runs left `emitted` by a crash are retried on the next pass. Pausing, resuming, disabling, or removing a schedule marks its unfinished runs `skipped`, and the plan transaction checks the schedule again before it commits, so a run that finishes after a pause commits nothing. A hook disabled while its run was in flight likewise commits nothing and records the run as `skipped`. `ListSchedules` returns at most 50 recent runs, and replaces any run output over 32 KiB with a short preview marked `_truncated`.
- **Hooks:** Hooks never match workspace events.

### Fleet-Wide Reads

`ListFleetThreads` returns threads across every board, newest update first (default 200, at most 1000). It can filter by state and by project names before the limit applies, and reports the `total` that matched. `ListEvents` returns recent events across the fleet with their board name, newest first, or oldest first after a `since` cursor (default 80, at most 1000). `exclude_kinds` drops noisy event kinds on the daemon side. These fields arrived with wire protocol version 2. `wait --all` waits on every board, including workspace events. The CLI labels a workspace Attention item `(workspace)`.

`WorkspaceStats` returns workspace statistics in one read transaction: all-time totals, per-project and per-actor counts (top 20 actors), the card type mix, the 15 scripts hooks and schedules run most, and zero-filled daily activity for the last `days` UTC days (default 14, at most 90). An empty `boards` list covers the whole workspace; named boards narrow every count. `slateyard stats` prints it and the desktop app's Stats tab draws it.

## Latchrun Integration (0.3)

Latchrun's security model relies on process separation: its daemon holds cached credentials in memory and enforces exact-command allowlists over a private Unix socket. Slateyard preserves that boundary.

### Upstream Prerequisites (`latchrun-client`)

Extract a small `latchrun-client` crate upstream (sharing wire types via an internal `latchrun-wire` crate), keeping provider resolution, profile loading, credential caching, and process supervision inside the Latchrun executable:

- **Exposed types:** `SessionId`, `OperationId`, `SessionSummary` (state, `unattended`, `command_scope`, `cache_expires_at`, sandbox state), and distinct result types for submission status, exit code, `policy_denied`, inactive session, service unavailable, and `unknown_outcome`.
- **Exposed calls:** `list_sessions`, `inspect_session`, `submit_exact`, and `operation_status` with bounded frames and timeouts.
- **Excluded from client API:** Profile creation, allowlist widening, arbitrary working directories, shells, and raw secret values remain operator-only actions in Latchrun.
- **Two upstream additions required in Latchrun before 0.3:**
  1. **Status-only execution mode:** Drain and discard stdout/stderr inside Latchrun before returning metadata to Slateyard so secret values never cross into Slateyard's memory. (Any future opt-in structured output such as a PR URL must be projected explicitly inside Latchrun rather than forwarding raw command output.)
  2. **Repository + worktree-root admission binding:** Because every Slateyard attempt gets a fresh worktree path, Latchrun admission must support binding a command alias to a registered repository identity plus the Slateyard-owned worktree root prefix (verified via canonical path and Git common-dir match). Otherwise every new claim would break overnight unattended runs.

### Admission, Dispatch, and Denials

1. Agents invoke approved aliases via `slateyard exec <alias> [--arg ...]` (or via a bound Lua intent).
2. Inside one SQLite write transaction, Slateyard checks the attempt's live lease proof and persists an `admitted` `effect_intent` with a fresh `OperationId` before touching the Latchrun socket. Once admitted, lease expiry cannot revoke an in-flight Latchrun execution, only block new admissions.
3. On a lost reply or daemon crash, Slateyard calls `operation_status(op_id)`. If Latchrun has no completion record, Slateyard marks the intent `unresolved` and surfaces it in the Attention queue instead of auto-replaying.
4. When Latchrun returns `policy_denied`, Slateyard posts a `policy_denied` card containing the **alias name, operation ID, and denial reason** (never raw argv).

### Trust Model

On a single-user machine, unrestricted processes running under the same OS user share socket access. `SLATEYARD_AGENT` is a cooperative actor label, not OS isolation. Slateyard gates hook activation and alias binding behind explicit operator confirmation, while Latchrun's separate daemon and exact-command allowlist enforce the actual credential boundary.

## Worktrees and Terminal Runners

### Per-Attempt Git Worktrees

- Boards register their repository's Git common-directory identity.
- **Default on for Git-backed boards:** `claim` provisions a worktree by default (`--no-worktree` opts out).
- Each attempt allocates a unique path and branch keyed by its restore-safe ULID `attempt_id` (for example, `~/.local/share/slateyard/worktrees/<board>/<thread>-<attempt_id>` and branch `slateyard/<thread>-<attempt_id>`), pinned to a recorded base commit. Using the ULID prevents path or branch collisions even if a backup restore rolls back `epoch` numbers.
- Intent is persisted in SQLite *before* calling `git worktree add` with literal argument vectors (never shell strings).
- Optional `.slateyard.toml` `[worktree] setup` command lets a repository bootstrap cold worktrees (for example, symlinking local `.env` or shared caches).
- Linked Git worktrees share `.git/refs` and `.git/config`, so automatic provisioning applies only to trusted local repositories.
- **Proof discovery:** Slateyard writes the attempt's `lease_proof` file into the worktree's Git metadata directory (`.git/slateyard-proof` inside the linked worktree gitdir) and exports it in managed runner environments. CLI commands run inside that worktree discover the proof automatically.
- **Expiry, preservation, and commit carry-forward:** On expiry or crash, Slateyard revokes the grant, requests runner stop, and **preserves** the worktree. A subsequent attempt receives a fresh path and can start from the prior attempt's commit via `slateyard claim <thread> --from-attempt <id>` (or `--base <commit>`). Slateyard deletes a managed worktree only after verifying ownership, process exit, clean working tree, and preserved commits.

### `SessionBackend` Trait

`slateyard-workbench` defines a small runner trait keyed by an attempt-specific handle containing `attempt_id`:

- `start(spec) -> SessionHandle` (assigned a discoverable identity before process launch so timeouts can be reconciled)
- `observe(handle) -> SessionState` (`Alive`, `Exited(code)`, `Missing`, `Unknown`)
- `preview(handle, lines) -> PreviewText` (read-only tail for status and UI)
- `attach_command(handle) -> AttachSpec` (command to attach the user's configured terminal)
- `request_stop(handle)`
- `send_message(handle, text)` (queue a message for the agent; only `t3` supports it, others answer `unsupported`)

A `SessionHandle` may carry a `link`, a clickable URL to the session. The T3 Code runner stores the thread's app URL there.

Implementations:
- **`tmux` (0.1):** Dedicated tmux server socket (`-L slateyard`) with stable session and pane IDs so Slateyard never touches a user's personal tmux server. Launched with `slateyard claim 42 --agent claude-1 --runner tmux -- <command>...`.
- **`none` (0.1):** Self-managed mode where an already-running agent claims a thread and works in the provisioned worktree without Slateyard spawning a terminal. Shipping both `tmux` and `none` in 0.1 keeps the runner trait honest.
- **`t3`:** Starts a T3 Code thread through the `t3` CLI. `start` registers the worktree as a T3 Code project (`t3 project add`, where an existing project is fine), then runs `t3 thread start --json <worktree> -` with optional `--provider`, `--model`, and `--option id=value` from `claim --t3-provider/--t3-model/--t3-option`. The agent runs inside the T3 Code server, not under Slateyard, so the first message (sent on standard input) carries the request words after `--`, the board, thread, worktree, `SLATEYARD_PROOF_PATH`, and `SLATEYARD_SOCKET`, and tells the agent to report with `slateyard post` and finish with `slateyard release`. The session id is the T3 Code thread id. `observe` and `preview` read `t3 thread show --json` (`running`, `queued`, `starting`, `active`, and `waiting` are `Alive`; `idle`, `completed`, `settled`, and `done` are `Exited(0)`, or `Exited(1)` when the thread reports an error; `failed`, `error`, and `cancelled` are `Exited(1)`; an unknown thread is `Missing`). `attach` prints the thread with `t3 thread show --messages 20`. `request_stop` cannot kill a T3 Code thread, so it queues a lease-closed notice with `t3 thread send`, and only while `observe` still reports the thread `Alive` or `Unknown`; an `Exited` or `Missing` thread is left alone. A voluntary `release`, with or without `--done`, sends no notice, since the holder itself let go. Expiry, invalidation, and takeover still send it. A `t3` attempt that closed as `completed` or `released` before its runner start committed is not stopped either. Other runners stop their session on `release` and `release --done` unless `--keep-session` is set. Every `t3` call has a time limit. The daemon takes `--t3-bin <path>` and `--t3-base-dir <dir>`.
- **`herdr` (later):** Added once it maps cleanly onto the same ownership and `observe` contract.

## CLI and Agent Ergonomics

- **Hot-path verbs, setup nouns:**
  - Top-level verbs: `init`, `claim`, `post`, `renew`, `release`, `wait`, `run` (0.2), `exec` (0.3), `status`, `show`, `attach`, `send` (T3 Code runner), `ui` (0.4), `doctor`, `agent-guide`.
  - Setup groups: `board`, `channel`, `thread`, `schema`, `script` (0.2), `hook` (0.2), `schedule`, `daemon`.
- **Short numeric thread IDs** per board (`42`, avoiding `#42` shell comments).
- **Flags:** `--json` is strictly the output format flag everywhere. Structured card payloads use `--data '{...}'`.
- **Exit codes:** `0` success, `1` error, `2` usage, `3` conflict (`lease_held`, `lease_expired`, `request_conflict`), `4` timeout.
- **No-polling `wait`:** `slateyard wait --channel backend --event thread.opened --since 1841 --timeout 10m` blocks on the daemon event stream and prints the matching event with its `seq` cursor.
- **Diagnostics:** `slateyard doctor` checks the local daemon and `tmux` in 0.1, adding Latchrun service checks in 0.3 and an optional `t3` check. A missing `tmux` or `t3` passes, since only claims with that `--runner` need it.

## Dioxus Desktop UI (0.4)

Dioxus Desktop runs as a native Rust app for Linux and macOS, sharing `slateyard-client` over the private Unix socket. A loopback web UI (with authenticated sessions, `Host`/`Origin` checks, and CSRF protection) is deferred past v1.

### Core Views

The app shows every registered project at once. A shared strip of project chips (`All projects` by default, plus one toggleable chip per project) and one search box in the top bar narrow every view at render time. Nothing locks the window to one project: `slateyard ui --project <name>` (an alias of `--board`) only preselects that chip. Workspace-wide items, such as workspace hooks, schedules, and their attention items, stay visible under every chip selection with a `workspace` badge.

1. **Overview:** A strip of live lease cards (project, `repo#N`, holder, runner, draining countdown, and a T3 Code link when present), then threads across the selected projects beside a live activity feed. Thread rows show the project badge, state, channel, labels, holder with a countdown bar driven by `remaining_ms` and one shared client tick, and the last update. The feed lists cards, lease changes, thread lifecycle, hook runs, and schedule ticks. It keeps its own event cursor, separate from the snapshot cursor, and after every wakeup drains every event after that cursor in ascending batches, so bursts and reconnects never leave gaps. The long poll waits from the older of the two cursors and backs off after a failed drain. The feed hides effect and lease-renewal plumbing, and with exactly one project selected it shows only that project's events. The thread list loads the state and project filters from the daemon (up to 1000 threads) and shows "Showing N of M" when more matched.
2. **Thread:** The selected `repo#N` with its lease, T3 Code link, attempt history, a chronological timeline of typed cards (built-in renderers for `result`, `question`, `handoff`, and `policy_denied`, with a JSON fallback for custom schemas), and a human reply box. Opening a thread from any view never changes the project chips, and a back button returns to the Overview with every filter intact.
3. **Attention:** One queue for items waiting on a human: unanswered `question` cards, `policy_denied` cards, unresolved external intents, failed hooks and schedules, and hooks or schedules waiting for operator approval. Approvals have a one-click Approve and a Review shortcut to Automations. Questions have a Respond button that opens the Quick-Respond popup (the question's `choices`, the standard reactions, or free text, posted as a `note` with `to` and `reaction` and forwarded to a T3 Code session holding the thread) and inline choice chips. New questions and approval requests that arrive while the app is open also raise a toast and, unless notifications are off, a desktop notification.
4. **Sessions:** Every active lease across the selected projects: worktree and branch, runner sessions with a read-only tail preview and an Attach button (opening the user's configured terminal; no embedded terminal emulator), T3 Code sessions with their thread id, an open/copy thread link, and the latest messages as the preview, and Latchrun session state (`unattended`, `command_scope`, `cache_expires_at`).
5. **Automations:** The built-in `std.*` starter catalog with each entry's status (`active`, `pending approval`, `paused`, or `not enabled`), taken from the workspace hook or schedule that runs the package (pending first, then active, then paused) and naming that registration on the card, and Enable, Approve, Pause, Preview (dry run), and Run (read-only digests only) actions. Below it, every hook and schedule with its scope, trigger or cadence, mode, pinned `script@rev`, approval state, circuit-breaker warning, the 15 most recent runs (each with its project), and the latest digest output, each with an Approve, Enable or Resume, and Disable or Pause button. The "Functions & Script Library" lists workspace and project-local packages; selecting one shows the summary from its leading `--` doc comment, its immutable source, digest, and locked dependencies. Runnable packages get a Run function form: a project picker, JSON arguments (default `{}`), and Dry run and Run buttons, with the result shown inline.
6. **Stats:** Headline KPIs (threads, lease completion, cards, automation runs and success), a 14-day activity chart, project rows that toggle the project chips, an actor leaderboard, the card type mix, and automation reliability with the most-run scripts, all scoped to the selected projects.

The UI acts as the daemon's operator (the local OS user) unless `--actor` names someone else, so approvals from the window pass the operator check.

The app holds no state of record, applies no optimistic writes on claims, batches event updates once per frame, and starts the daemon detached if none is running.

## Verification and Release Gates

### Release 0.1 Gates

- **Deterministic simulation suite (`slateyard-core`):** Runs the real core against temporary SQLite files and a small reference model with seeded RNG, injected `Clock` and `IdSource`, and simulated Git/tmux worlds that survive simulated daemon death.
  - Scenarios: renew versus takeover at the exact deadline, laptop suspend, reboot, wall-clock jumps, daemon crash around commit and provisioning, orphaned worktrees/panes, busy/failed commits, slow event readers, and backup restore with epoch rollback.
  - Properties checked after every step: at most one live lease per thread, monotonic epochs, stale proofs rejected, duplicate request IDs never re-renew, unified expiry/takeover cleanup, successor attempts never share writable worktrees, and cleanup never deletes dirty work.
- **Real end-to-end gates:** `SIGKILL` daemon recovery with a live tmux pane, SQLite online backup and restore verification, and CLI-to-daemon-to-tmux lifecycle tests.

### Release 0.2 to 0.4 Gates

- **0.2:** Native OS sandbox enforcement tests on the confined Lua worker, Selene/StyLua publish checks, deterministic snapshot replay, and hook recursion/loop caps.
- **0.3:** Live `latchrun-client` integration tests covering status-only execution, worktree-root admission binding, lost-response `operation_status` recovery, and secret-free `policy_denied` cards.
- **0.4:** Dioxus Desktop smoke tests verifying snapshot-plus-cursor continuity and that closing the UI leaves daemon, leases, and tmux sessions running.
