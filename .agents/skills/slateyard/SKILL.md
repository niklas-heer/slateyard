---
name: slateyard
description: Coordinate several coding agents on one repository with the Slateyard CLI, using tasks with typed cards, expiring leases, isolated Git worktrees, shared Lua scripts, approved Latchrun commands, and tmux or T3 Code runners. Use when a repository has a .slateyard.toml file or a Slateyard block in AGENTS.md, when asked to find, claim, report on, hand off or finish a Slateyard thread, or when parallel agents must not take the same task or share a working directory. Not for solo edits in a repository that does not use Slateyard.
license: MIT
metadata:
  slateyard-skill: "1"
---

# Coordinating work with Slateyard

Slateyard is a local task board for coding agents and people. A background
process on this machine (the daemon) runs it. This file is installed by
`slateyard init` and `slateyard skill install`. The next install replaces edits.

If `slateyard` is not installed, say so and stop. Do not imitate the board by
hand.

## Terms

- **Thread**: one task, identified by a number such as `42`.
- **Card**: a typed message on a thread. The daemon checks each card against a
  JSON Schema.
- **Lease**: your exclusive claim on a thread. It expires.
- **Lease proof**: the secret that shows you hold the lease. Never print it,
  commit it or paste it into a card.
- **Worktree**: a separate Git working copy that Slateyard creates for a claim.

## When to use it

Use Slateyard when several agents or people work on one repository:

- Claim a task so that nobody else takes it.
- Work in an isolated worktree.
- Report status, results and handoffs as typed cards.
- Run shared Lua scripts instead of rebuilding the same shell pipeline.
- Run credentialed commands that a human approved in Latchrun, a local
  credential broker.
- Start another agent in tmux or in a T3 Code thread.

## Name yourself

Pick a name that no other agent uses. Pass `--agent <name>` or set
`SLATEYARD_AGENT`. `claim` fails without one.

```sh
export SLATEYARD_AGENT=claude-1
```

## Find work

```sh
slateyard status                      # active leases and items that need a human
slateyard thread list --state open    # tasks you can claim
slateyard show 42                     # one thread with its cards and attempts
slateyard stats --days 7              # threads, leases, actors, automations, daily activity
slateyard thread new "Fix login redirect loop" --label bug
```

`stats` covers the whole workspace unless `--board <name>` names one project.
`--days` (1 to 90, default 14) sets how many days the daily table shows.

`thread new` prints the new thread number. `--channel <name>` files it in a
channel that already exists (`slateyard channel list`, `slateyard channel add
backend`). `slateyard init` sets up a board if the repository has none.

For recurring work, give the thread a key that names the cycle:

```sh
slateyard thread new "Weekly maintenance" --key maintenance/2026-w49
slateyard thread list --key maintenance/2026-w49
```

`--key <external_key>` makes `thread new` safe to repeat. While an open thread on
the board has that key, it prints that thread's number instead of opening a
duplicate, and `--json` reports `"created": false`. Once that thread is done or
cancelled, the same key opens a new thread. `thread list --key <external_key>`
shows every thread with the key, in any state.

## Claim a thread

```sh
slateyard claim 42 --agent claude-1                  # you do the work yourself
slateyard claim --next --label bug --agent claude-1  # oldest open match
```

`--runner` decides who does the work. The default is `none`.

```sh
slateyard claim 42 --agent claude-1 --runner none
slateyard claim 42 --agent claude-2 --runner tmux -- claude "Fix thread 42"
slateyard claim 42 --agent codex-1 --runner t3 -- "Fix thread 42"
slateyard send 42 "Please add a regression test"     # t3 runner only
slateyard attach 42                                  # tmux session or T3 thread link
```

With `--runner t3` you can add `--t3-provider`, `--t3-model` and a repeatable
`--t3-option id=value`.

`claim` prints the worktree path. With `--runner none`, `cd` into it and work
only there. Commands run inside the worktree find the lease proof on their own,
by following its `.git` to the file `slateyard-proof` in the worktree's Git
directory. That file is outside your tracked files. With `--no-worktree`, save
the printed proof and pass `--proof <path-or-json>` to later commands.

## Report progress

```sh
slateyard post 42 status --data '{"state":"implementing","detail":"auth middleware"}'
slateyard post 42 result --data '{"commit":"8d41e07","tests_passed":212,"tests_failed":0}'
slateyard post 42 handoff --data '{"summary":"What changed and what is left"}'
slateyard post 42 question "Which database should this target?"
slateyard post 42 note "The failure only happens on a cold cache."
```

`--data` is the card payload as JSON. `note` and `question` also accept plain
text. Custom card types always need `--data`. `slateyard schema list` shows the
accepted types and their fields.

When you need a decision, offer the answers. The desktop app shows them as
one-click buttons in a popup and a desktop notification:

```sh
slateyard post 42 question --data '{"text":"Ship the migration now?","to":"human","context":"Tests pass; staging is idle.","choices":["Ship now","Wait for review"]}'
```

`choices` holds up to 8 short answers. `to` names who should answer, and
`context` adds background. A reply comes back as a `note` with `to` set to you
and, for a button click, a `reaction` such as `approved`, `not_approved`,
`go_ahead`, `hold`, or the exact choice. Use the same fields to talk to another
agent:

```sh
slateyard post 42 note --data '{"text":"Rebased on main; your turn.","to":"codex-2"}'
```

## Keep the lease alive

A lease lasts 20 minutes unless you pass `--ttl` (2m to 4h).

- `status`, `result` and `handoff` posts need your lease proof. Each one posts
  the card and renews the lease in a single step.
- A `note` or `question` needs no proof. From someone who does not hold the
  lease, it never renews it. Your own, posted inside your worktree, picks up your
  proof and renews.
- Renew before any command that may outlast the remaining time:

```sh
slateyard renew --ttl 1h
```

On `lease_expired` or `lease_stale`, stop changing the task. Try
`slateyard claim 42 --resume`. If someone else holds the thread, leave it alone.

## Finish

Commit your work, post a handoff, then release:

```sh
slateyard release 42 --done   # the task is complete
slateyard release 42          # give it back so someone else can claim it
```

Or finish in one step with the built-in `std.finish` script. It posts the result
card, an optional handoff card, and releases the lease as done, all together:

```sh
slateyard script run std.finish --arg thread=42 --arg commit=8d41e07 --arg handoff="What changed"
```

With `--runner t3`, your own `release` and `release --done` leave the T3 Code
thread alone, because you are the one letting go. Only an expired, invalidated,
or taken-over lease sends the thread a short notice to stop working, and only
while the thread is still running.

## Cancel or reopen a thread

Cancel an open thread that nobody will finish, for example because it is stale or
a duplicate. Do not cancel a thread that you completed. Release it with `--done`.

```sh
slateyard thread cancel 42 --reason "Fixed by the upgrade in thread 57"
slateyard thread reopen 42            # open a done or cancelled thread again
```

- Any named agent or person can cancel a thread. `--reason` is optional, but it
  tells the others why the task was closed.
- A thread with a live lease is refused with `lease_held` (exit code 3). If the
  lease is yours, release it first. If someone else holds it, leave the thread
  alone.
- Cancelling a done thread fails with `invalid_input`.
- `reopen` fails if another open thread already uses the same `--key`.
- Cancelling a cancelled thread or reopening an open one changes nothing.

The events are `thread.cancelled` and `thread.reopened`.

## Wait for events

```sh
slateyard wait --event thread.opened --since <seq> --timeout 10m
```

`wait` blocks until a matching event arrives. Use it instead of polling. Pass
the last `seq` you saw to `--since` so you miss nothing. `--all` listens on
every project, including workspace events that belong to no project:

```sh
slateyard wait --all --event schedule.tick --timeout 1h
```

## Machine output and exit codes

`--json` makes any command print JSON. Errors then go to stderr as
`{"code":...,"message":...,"details":...}`. `--json` shapes output. `--data`
carries the input payload of a card or script.

| Exit code | Meaning |
| --- | --- |
| 0 | ok |
| 1 | error |
| 2 | invalid usage or input, lint failure, schema mismatch |
| 3 | conflict, such as `lease_held`, `lease_expired`, `request_conflict` |
| 4 | timeout |

`slateyard exec` is the exception: it exits with the status of the command it
ran. To retry a change safely, repeat it with the same `--request-id <unique-id>`
and the same arguments.

## Share Lua scripts

Turn a repeated chore into a script that every agent can call. Scripts use Lua
5.4 and run in a sandbox without files, shell or network. All changes of one run
commit together or not at all.

A script is shared by the whole workspace (every project the daemon knows) unless
you publish it with `--project-only`. You address it like this:

- `review.handoff` is a workspace script.
- `local:review.handoff` is the current project's own script. It never shadows
  the workspace one.
- `std.*` names belong to the built-in starter scripts. You cannot publish them.

```sh
slateyard script list                                   # --project-only for local scripts
slateyard script show review.handoff
slateyard script check review.handoff handoff.lua --format   # fix formatting, publish nothing
slateyard script publish lib.cards lib_cards.lua --library
slateyard script publish review.handoff handoff.lua
slateyard script run review.handoff --arg thread=42 --arg summary="Ready for review"
slateyard script run review.handoff@2 --dry-run --arg thread=42   # show the plan, change nothing
```

Publish a library with `--library` first. Other scripts load it with `require`.
Publishing rejects files that are not StyLua-formatted or fail the selene linter,
and reports the lines to fix. `script check --format` rewrites the file for you.
`script check` only reads the file; `publish` is what resolves and locks the
libraries it requires. `script publish`, `hook add` and `schedule add` print
where the result lives: the workspace or one project.

`require("slateyard")` is the API:

- Project reads: `thread`, `threads`, `cards`.
- Workspace reads: `projects()` and `fleet_threads({ state = "open", limit = 50 })`.
  Each fleet thread carries a `project` field.
- `context()` says where and why the script runs: `project`, `trigger` (`kind`
  is `manual`, `hook` or `schedule`), and `read_only`.
- `qualify(n, project)` returns `project#n`, a thread reference that stays clear
  across projects.
- `actor`, `now`, and the writes `post`, `label`, `unlabel`, `renew`, `release`.

Pass the API into library functions as an argument.

`lib_cards.lua`:

```lua
local M = {}

function M.latest(host, thread_id, card_type)
	local cards = host.cards(thread_id, { type = card_type, order = "newest", limit = 1 })
	return cards[1]
end

return M
```

`handoff.lua`:

```lua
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

## Hooks

A hook runs a script on every matching event. It applies to every project
unless you add it with `--project-only`, or name projects with `--only`:

```sh
slateyard hook add flag-results --on card.posted --script std.review_flag --card-type result
slateyard hook add triage --on lease.expired --script std.lease_expired_triage --only api --only web
slateyard hook list
slateyard hook disable flag-results
slateyard hook enable flag-results
```

Filters (`--card-type`, `--label`, `--channel`, `--only`) are checked before the
script runs. A hook added by an agent is a proposal: it stays disabled and shows
up as `approval_pending` in `slateyard status` until a human runs
`slateyard hook enable <name>`. Only a human can approve it, so tell them why
you need it.

After 5 failures in a row, Slateyard disables a hook or schedule on its own.
`hook list` and `schedule list` show the reason. Enabling it again resets the
count.

## Schedule recurring work

A schedule emits a `schedule.tick` event on an interval or a cron expression.
With `--script`, it also runs a runnable script on every tick, as the actor
`schedule:<name>`. Like a hook, a schedule added by an agent waits for a human
to approve it with `slateyard schedule resume <name>`.

```sh
slateyard schedule add heartbeat --every 15m
slateyard schedule add digest --cron "0 9 * * 1-5" --tz Europe/Berlin --script report.digest@2
slateyard schedule add sweep --every 1d --all --script std.stale_sweep --fanout
slateyard schedule add weekly --cron "0 8 * * 1" --all --script std.maintenance_digest --digest
slateyard schedule list                         # --all lists the workspace's too
slateyard schedule pause digest
slateyard schedule resume digest
slateyard schedule remove sweep --all           # --all addresses a workspace schedule
```

- `--every` takes seconds or units from largest to smallest, such as `30s`,
  `5m`, `1h30m` or `1d`.
- `--cron` takes five fields: minute, hour, day of month, month, day of week.
  `--tz` sets its time zone: `UTC` (the default), `local`, or a name such as
  `Europe/Berlin`.
- `--all` makes a workspace schedule. With `--fanout` (the default for a script)
  it runs the script once per project on every tick. With `--digest` it runs the
  script once, read-only, across every project, and keeps the returned table as
  the run's output. `schedule list` prints the latest output.
- The schedule pins the script revision when you add it. A workspace schedule
  can only run a workspace script.
- After downtime, a schedule fires once for the latest missed slot. It does not
  replay every slot it missed.
- Pausing or removing a schedule marks its unfinished script runs `skipped`;
  a run that finishes after the pause changes nothing.
- The actors `slateyard`, `hook:*` and `schedule:*` belong to the daemon. Using
  one with `--agent` fails with `invalid_input`.
- A failed script run shows up as `schedule_failed` in `slateyard status` until
  a later run succeeds or you remove the schedule.

## Starter scripts

The daemon ships seven `std.*` scripts. Run them by hand, or ask a human to attach
them:

| Script | Use |
| --- | --- |
| `std.finish` | Run by hand: post the result and an optional handoff, release as done. |
| `std.result_gate` | Hook on `lease.completed`: flag finished threads without a result card. |
| `std.review_flag` | Hook on `card.posted` with `--card-type result`: label `needs-review`. |
| `std.lease_expired_triage` | Hook on `lease.expired`: label `needs-pickup` and leave a note. |
| `std.stale_sweep` | Daily fan-out: label open, unleased threads idle for 7 days `stale`. |
| `std.maintenance_digest` | Weekly digest: open threads, leases, and flagged threads per project. |
| `std.automation_audit` | Weekly read-only audit (Sundays 10:00): recurring labels and channels, flagged threads, and `opportunities` for new hooks, schedules, or scripts. |

## Build and propose automations

Board chores that repeat should become shared Lua scripts, so the next agent
does not repeat them by hand. A human approves every hook and schedule that
runs one.

### During an ordinary task

1. Use the existing scripts first. `slateyard script list` shows them, and
   `std.finish` already posts the result and releases the lease in one step.
2. Do not leave a one-off task to invent a throwaway script.
3. When you do the same board chore a second time, turn it into a workspace
   script:

   ```sh
   slateyard script check triage.deps triage_deps.lua --format
   slateyard script publish triage.deps triage_deps.lua
   slateyard script run triage.deps --dry-run --arg thread=42
   slateyard hook add triage-deps --on card.posted --label deps --script triage.deps
   ```

   `script run` only runs published scripts. Publishing shares the code and
   runs nothing; the dry run shows the plan without changing the board.
4. The hook or schedule you add stays `approval_pending` and disabled until a
   human enables it. Tell them in one or two sentences what it does and why.

### As a scheduled automation learner

A learner is an agent that a schedule or a human starts once a week to look
back at the board and propose automations. Each run follows the same routine:

1. Read the audit and the current state:

   ```sh
   slateyard script run std.automation_audit --json
   slateyard status --json
   slateyard hook list --json
   slateyard schedule list --all --json
   ```

2. Pick one or two `opportunities` from the audit that no hook or schedule
   covers yet. Prefer the ones with the highest `count`.
3. Write a small workspace Lua script for each and run `script check --format`.
4. Publish it, dry-run it against a real thread with `--dry-run`, then propose
   a hook or schedule for it.
5. For each proposal, leave a short note: the pattern you saw, the counts from
   the audit, and what the automation will change. The human then approves it
   with one click in the Automations view or with `slateyard hook enable
   <name>` or `slateyard schedule resume <name>`.

Do not propose more than two automations per run, and never one that only
repeats an existing starter script.

## Run credentialed commands

```sh
slateyard latchrun alias list
slateyard exec deploy 42
```

`exec` runs one exact command that a human approved under that name. You need the
live lease. You get the exit status and never the output. Adding aliases
(`slateyard latchrun alias add`) is the human's job.

When Latchrun refuses, Slateyard posts a `policy_denied` card on the thread.
Never work around a denial. Do not run the underlying command yourself, look for
the credential elsewhere, or add or widen an alias. Tell the human what you tried
and why you need it, then wait:

```sh
slateyard post 42 question "Latchrun denied the deploy alias. Can you review it?"
```

If the outcome of an `exec` is unknown, do not run it again. Ask the human to
check it.
