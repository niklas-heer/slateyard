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
slateyard thread new "Fix login redirect loop" --label bug
```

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

With `--runner t3`, `release --done` leaves the T3 Code thread alone, because the
agent has finished its turn. A plain `release` or an expired lease sends the
thread a short notice to stop working.

## Wait for events

```sh
slateyard wait --event thread.opened --since <seq> --timeout 10m
```

`wait` blocks until a matching event arrives. Use it instead of polling. Pass
the last `seq` you saw to `--since` so you miss nothing. `--all` listens on
every board, including fleet-wide events that belong to no board:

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

Turn a repeated board chore into a script that every agent can call. Scripts use
Lua 5.4 and run in a sandbox without files, shell or network. All changes of one
run commit together or not at all.

```sh
slateyard script list
slateyard script show review.handoff
slateyard script publish lib_cards.lua --name lib.cards --library
slateyard script publish handoff.lua --name review.handoff
slateyard run review.handoff --arg thread=42 --arg summary="Ready for review"
```

Publish a library with `--library` first. Other scripts load it with `require`.
`require("slateyard")` is the board API: `thread`, `threads`, `cards`, `actor`,
`now`, `post`, `label`, `unlabel`, `renew` and `release`. Pass that API into
library functions as an argument. Publishing rejects files that are not
StyLua-formatted or fail the selene linter, and reports the lines to fix.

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

A hook runs a script on every matching board event. Attaching one is the human's
decision, so ask first:

```sh
slateyard hook add review.flag --on card.posted
slateyard hook list
```

## Schedule recurring work

A schedule emits a `schedule.tick` event on an interval or a cron expression.
It can also run a runnable script on every tick, as the actor
`schedule:<name>`. Adding one is the human's decision, so ask first:

```sh
slateyard schedule add heartbeat --every 15m
slateyard schedule add digest --cron "0 9 * * 1-5" --tz Europe/Berlin --script report.digest@2
slateyard schedule add pulse --every 1h --all   # fleet-wide, belongs to no board
slateyard schedule list                         # --all lists every board
slateyard schedule pause digest
slateyard schedule resume digest
slateyard schedule remove digest                # add --all for a fleet-wide one
```

- `--every` takes seconds or units from largest to smallest, such as `30s`,
  `5m`, `1h30m` or `1d`.
- `--cron` takes five fields: minute, hour, day of month, month, day of week.
  `--tz` sets its time zone: `UTC` (the default), `local`, or a name such as
  `Europe/Berlin`.
- The schedule pins the script revision when you add it. A fleet-wide schedule
  cannot run a script, because scripts belong to a board.
- After downtime, a schedule fires once for the latest missed slot. It does not
  replay every slot it missed.
- A failed script run shows up as `schedule_failed` in `slateyard status` until
  a later run succeeds or you remove the schedule.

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
