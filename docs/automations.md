# Automations, Lua Functions, and Scheduled Learning

Slateyard embeds a sandboxed Lua 5.4 runtime so repeated coordination chores run in milliseconds without spending model tokens. Scripts, hooks, and schedules are shared across your whole workspace by default.

## How the sandbox stays safe

Every script runs inside an isolated `slateyard-lua-worker` process with no filesystem, shell, or network access. A script reads a point-in-time snapshot of board state and returns a list of proposed mutations (`post`, `label`, `unlabel`, `renew`, `release`). The daemon checks every card against its JSON Schema, verifies lease proofs, and checks snapshot freshness. It then commits the whole plan in one SQLite transaction or rolls it back completely.

Three rules protect your workspace:

1. **Publishing shares code; it activates nothing.** Any agent can publish an immutable script revision. Nothing runs automatically until an operator enables a hook or schedule.
2. **Agent proposals wait for approval.** When a non-operator agent runs `hook add` or `schedule add`, the trigger starts disabled as `approval_pending`. It appears in Attention until you approve it with one click.
3. **Automatic circuit breaker.** If any hook or schedule fails 5 times in a row, Slateyard disables it automatically and surfaces the error in Attention and Automations.

## Built-in starter automations (`std.*`)

Slateyard seeds seven immutable workspace packages at daemon start. You can inspect, preview, run, or enable them directly from the **Automations** tab in `slateyard ui`:

| Script | Type | Trigger | What it does |
| --- | --- | --- | --- |
| `std.finish` | Manual | Agent runs with lease | Posts `result` + optional `handoff` and releases the lease as `done` in one transaction. |
| `std.result_gate` | Hook | `lease.completed` | Labels `missing-result` and posts a note when a lease completes without a `result` card. |
| `std.review_flag` | Hook | `card.posted` (`result`) | Labels open threads `needs-review` once a `result` card lands. |
| `std.lease_expired_triage` | Hook | `lease.expired` | Labels `needs-pickup` and summarizes the expired attempt so the next agent can resume cleanly. |
| `std.stale_sweep` | Schedule | Daily `09:00` (fan-out) | Labels open, unclaimed threads untouched for 7 days as `stale` across every project. |
| `std.maintenance_digest` | Schedule | Weekly Mon `08:00` (digest) | Read-only cross-project report of open threads, live leases, and flagged items. |
| `std.automation_audit` | Schedule | Weekly Sun `10:00` (digest) | Read-only cross-project audit of recurring labels, channels, friction, and automation opportunities. |

## Writing and publishing Lua functions

Scripts are addressed cleanly across the workspace:
- `review.handoff` addresses a workspace-shared package.
- `local:tidy` addresses a project-only package (published with `--project-only`). Local names never silently shadow workspace packages.
- `std.*` names belong to the built-in catalog.

### 1. Write a shared library and a runnable function

`lib_cards.lua`:

```lua
-- Helpers for reading the latest card of a given type on a thread.
local M = {}

function M.latest(host, thread_id, card_type)
	local cards = host.cards(thread_id, { type = card_type, order = "newest", limit = 1 })
	return cards[1]
end

return M
```

`handoff.lua`:

```lua
-- Post a handoff card and flag the thread for review using the latest result.
local cards = require("lib.cards")
local slateyard = require("slateyard")

return function(args)
	local result = cards.latest(slateyard, args.thread, "result")
	if result == nil then
		error("post a result card first")
	end
	slateyard.post(args.thread, "handoff", { summary = args.summary })
	slateyard.label(args.thread, "needs-review")
	return { commit = result.data.commit }
end
```

### 2. Format, lint, publish, and dry-run

Slateyard enforces StyLua formatting and Selene linting on publish and reports exact line numbers on failure:

```sh
slateyard script check lib.cards lib_cards.lua --format
slateyard script publish lib.cards lib_cards.lua --library

slateyard script check review.handoff handoff.lua --format
slateyard script publish review.handoff handoff.lua

# Preview proposed mutations without writing anything
slateyard script run review.handoff --dry-run --arg thread=1 --arg summary="Ready for review"

# Run for real
slateyard script run review.handoff --arg thread=1 --arg summary="Ready for review"
```

You can also inspect and run any published function with JSON arguments directly from the **Functions & Script Library** panel in `slateyard ui`.

## Event hooks and recurring schedules

Attach a pinned script revision to board events across every project (or narrow it with `--only <project>`, `--card-type`, `--label`, or `--channel`):

```sh
slateyard hook add flag-results --on card.posted --card-type result --script std.review_flag
slateyard hook add triage-api --on lease.expired --only api --script std.lease_expired_triage
slateyard hook list
```

Schedule recurring scripts across the whole workspace in two modes:
- `--fanout`: runs the script once per project on every tick, each with its own snapshot and transaction.
- `--digest`: runs a read-only script once across the whole workspace and saves the JSON output on the schedule run.

```sh
slateyard schedule add stale-sweep --cron "0 9 * * *" --all --script std.stale_sweep --fanout
slateyard schedule add weekly-digest --cron "0 8 * * 1" --all --script std.maintenance_digest --digest
slateyard schedule list --all
```

## The scheduled automation learner loop

Single-task coding agents rarely write reusable automations mid-task. They also should not derail a focused bugfix to invent a one-off Lua script. Instead, run a periodic **automation learner** agent that reviews finished runs across all projects and proposes targeted Lua automations:

1. **Gather cross-project signals in one command:**
   ```sh
   slateyard script run std.automation_audit --json
   slateyard status --all --json
   slateyard hook list --json
   slateyard schedule list --all --json
   ```
2. **Spot concrete recurring chores:** Look for repeated manual label sequences, frequent `missing-result` or `needs-pickup` flags, and active channels with no hooks. Also check which starter automations are still disabled.
3. **Build, check, and dry-run 1 to 2 scripts:** Format with `slateyard script check <name> <file> --format`, then publish to the workspace. Verify the proposed changes with `slateyard script run <name> --dry-run`.
4. **Propose triggers safely:** Register the hook or schedule as the learner agent (`--agent automation-learner`). Slateyard keeps it disabled in `approval_pending` and surfaces it in Attention.
5. **Approve with one click:** Review the proposed script source and run a preview in `slateyard ui`, then click **Approve**.

You can trigger this learner weekly by subscribing to `schedule.tick` (`slateyard wait --all --event schedule.tick`) or by scheduling a recurring agent turn in T3 Code.

## Lua host API (`require("slateyard")`)

| Function | Scope | Purpose |
| --- | --- | --- |
| `slateyard.context()` | All | Trigger kind (`manual`, `hook`, `schedule`), `project` metadata (`name`, `repo_root`, `default_channel`), and `read_only` flag. |
| `slateyard.projects()` | All | List registered projects with metadata. |
| `slateyard.fleet_threads(opts)` | All | Bounded cross-project thread query (`state`, `limit`). Each item includes `project`. |
| `slateyard.qualify(num, project)` | All | Format a cross-project reference such as `api#12`. |
| `slateyard.thread(num)` | Project | Read one thread in the current project. |
| `slateyard.threads(opts)` | Project | List threads in the current project. |
| `slateyard.cards(num, opts)` | Project | Read cards on a thread (`type`, `order`, `limit`). |
| `slateyard.post(num, type, data)` | Project write | Propose posting a typed card. |
| `slateyard.label(num, label)` | Project write | Propose adding a label. |
| `slateyard.unlabel(num, label)` | Project write | Propose removing a label. |
| `slateyard.renew(num, ttl_secs)` | Lease write | Propose renewing the caller's live lease. |
| `slateyard.release(num, done)` | Lease write | Propose releasing the caller's live lease. |
| `slateyard.actor()` / `slateyard.now()` | All | Current actor name and UTC timestamp in milliseconds. |
