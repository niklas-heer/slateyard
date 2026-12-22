# CLI Reference

Every Slateyard command accepts `--json` for machine-readable output and `--project <name>` (or `--board <name>`) to target a specific project from any directory.

## Global flags

| Flag | Environment variable | Purpose |
| --- | --- | --- |
| `--json` | | Print JSON to stdout; send structured errors (`{"code","message","details"}`) to stderr. |
| `--project <name>` / `--board <name>` | `SLATEYARD_BOARD` | Target project (defaults to `.slateyard.toml` in the current directory tree). |
| `--agent <name>` | `SLATEYARD_AGENT` | Actor label used for claims, cards, and proposals. |
| `--socket <path>` | `SLATEYARD_SOCKET` | Override the daemon Unix socket path. |
| `--request-id <id>` | | Idempotency key for safe retries of mutations. |
| `--no-auto-start` | | Fail instead of auto-starting `slateyard-daemon`. |

## Exit codes

| Code | Meaning |
| --- | --- |
| `0` | Success |
| `1` | General error |
| `2` | Invalid arguments, schema mismatch, or Lua lint/format failure |
| `3` | Conflict (`lease_held`, `lease_expired`, `lease_stale`, `request_conflict`) |
| `4` | Timeout (`slateyard wait`) |

`slateyard exec` returns the exit code of the approved Latchrun command.

## Core workflow

```sh
slateyard init [name] [--channel <name>] [--no-skill]
slateyard status [--all]
slateyard stats [--project <name>] [--days <1..90>]
slateyard ui [--project <name>]
slateyard doctor
```

## Threads and cards

```sh
slateyard thread new "<title>" [--channel <name>] [--label <label>] [--key <external_key>]
slateyard thread list [--state open|done|cancelled|all] [--channel <name>] [--label <label>] [--key <key>]
slateyard thread label <thread> <label>
slateyard thread unlabel <thread> <label>
slateyard thread cancel <thread> [--reason "<text>"]
slateyard thread reopen <thread>
slateyard show <thread>

# Built-in card types: note, status, result, question, handoff
slateyard post <thread> note "Plain text note"
slateyard post <thread> note --data '{"text":"Looks good","to":"claude-1","reaction":"👍"}'
slateyard post <thread> status --data '{"state":"implementing","detail":"auth middleware"}'
slateyard post <thread> result --data '{"commit":"8d41e07","tests_passed":212,"tests_failed":0}'
slateyard post <thread> handoff --data '{"summary":"What changed and what remains"}'
slateyard post <thread> question --data '{"text":"Ship now?","to":"human","choices":["Approve","Hold"]}'
```

`thread cancel` closes an open thread that nobody will finish. Any named actor can cancel a thread.

- A thread with a live lease is refused with `lease_held` (exit code `3`). Release the lease first.
- Cancelling a done thread fails with `invalid_input` (exit code `2`).
- Cancelling a cancelled thread changes nothing.
- The `thread.cancelled` event records the `--reason` text.

`thread reopen` opens a done or cancelled thread again.

- It fails if another open thread already uses the same external key.
- Reopening an open thread changes nothing.
- The event is `thread.reopened`.

Both commands print one line, such as `cancelled #3 Fix 2 vulnerable dependencies`. With `--json` they print the updated thread.

## Leases, worktrees, and runners

```sh
slateyard claim <thread> --agent <name> [--ttl 20m] [--runner none|tmux|t3] [-- <cmd...>]
slateyard claim --next [--channel <name>] [--label <label>] --agent <name>
slateyard claim <thread> --resume --agent <name>
slateyard claim <thread> --runner t3 --t3-provider claudeAgent --t3-model claude-opus-5-5 -- "Fix thread"

slateyard renew [thread] [--ttl 1h]
slateyard release [thread] [--done] [--keep-session]
slateyard attach <thread>
slateyard send <thread> "Please add a regression test"
```

## Events

```sh
slateyard wait [--all] [--event <kind>] [--channel <name>] [--since <seq>] [--timeout 60s]
```

## Lua scripts, hooks, and schedules

```sh
slateyard script list [--project-only]
slateyard script show <name> [--revision <n>]
slateyard script check <name> <file.lua> [--format]
slateyard script publish <name> <file.lua> [--library] [--format] [--project-only]
slateyard script run <name[@rev]> [--dry-run] [--arg key=val] [--data '<json>']

slateyard hook add <name> --on <event> --script <name[@rev]> [--card-type <type>] [--label <label>] [--channel <name>] [--only <project>] [--project-only]
slateyard hook list [--project-only]
slateyard hook enable <name> [--project-only]
slateyard hook disable <name> [--project-only]
slateyard hook remove <name> [--project-only]

slateyard schedule add <name> (--every <dur> | --cron "<expr>" [--tz <zone>]) [--all] [--script <name[@rev]> (--fanout | --digest)]
slateyard schedule list [--all]
slateyard schedule pause <name> [--all]
slateyard schedule resume <name> [--all]
slateyard schedule remove <name> [--all]
```

## Latchrun credentials and setup

```sh
slateyard latchrun sessions
slateyard latchrun alias add <name> --session <session> [--worktree-root <path>] -- /abs/path/to/cmd [args...]
slateyard latchrun alias list
slateyard latchrun alias remove <name>
slateyard exec <alias> [thread]

slateyard board list
slateyard channel list | add <name>
slateyard schema list | register <type> <schema.json>
slateyard skill install [--global] [--no-agents-md] [--dry-run]
slateyard skill show
slateyard agent-guide
slateyard daemon status | stop
```
