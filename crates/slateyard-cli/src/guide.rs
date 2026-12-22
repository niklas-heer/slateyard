//! The instruction block printed by `slateyard agent-guide`.

/// Plain-English usage rules for agents, meant to be appended to `AGENTS.md`.
pub const AGENT_GUIDE: &str = r#"## Slateyard task board

This repository coordinates work through Slateyard. A thread is one task. A lease is your
temporary, exclusive claim on a thread. A card is a typed message on a thread.

Identify yourself once, with a name nobody else uses: `export SLATEYARD_AGENT=<your-name>`

### Find and claim work
- `slateyard thread list --state open` lists open tasks. `slateyard show 42` reads one.
- `slateyard claim 42` claims thread 42. `slateyard claim --next [--channel c] [--label l]`
  claims the oldest open match.
- Claiming creates a separate Git worktree. `cd` into the printed path and work only there.
  Commands run inside it find your lease proof automatically.
- With `--no-worktree`, save the printed proof and pass `--proof <path-or-json>` from then on.
- `--runner t3 -- "task"` gives the claim to a T3 Code agent; `slateyard send 42 "hi"` steers it.

### Report progress
- `slateyard post 42 status --data '{"state":"implementing"}'`
- `slateyard post 42 result --data '{"commit":"8d41e07","tests_passed":212,"tests_failed":0}'`
- `slateyard post 42 handoff --data '{"summary":"What changed and what is left"}'`
- `slateyard post 42 note "Free text"` or `slateyard post 42 question "What do you need?"`
- Custom card types need `--data`. `slateyard schema list` shows the accepted types.

### Keep your lease alive
- A lease lasts 20 minutes (`--ttl` 2m to 4h). Posting any card with your live proof renews
  it, including a worktree proof. A post without a proof, or with `--no-proof`, never does.
- Run `slateyard renew --ttl 1h` before any command that may outlast the remaining time.
- On `lease_expired` or `lease_stale`, stop changing the task. Claim it again with
  `slateyard claim 42 --resume`. If someone else holds it, leave it alone.

### Finish
- Commit, post a handoff, then `slateyard release 42 --done`. Without `--done` it is requeued.
- Or in one step: `slateyard script run std.finish --arg thread=42 --arg commit=<sha>`.
- `slateyard thread cancel 42 --reason "Why"` closes a stale task. `thread reopen 42` undoes it.

### Wait and inspect
- `slateyard wait --event thread.opened --since <seq> --timeout 10m` blocks until an event
  arrives. Use it instead of polling, and pass the last `seq` you saw to `--since`.
- `slateyard status` shows active leases and items waiting for a human.

### Lua scripts and hooks
- `slateyard script run review.handoff --arg thread=42 [--dry-run]` runs a script. Its
  changes commit together or not at all, with your worktree's proof. See `script list`.
- `slateyard script check n f.lua --format`, then `slateyard script publish n f.lua`.
  `hook add` and `schedule add` from an agent wait until a human enables them.

### Commands that need credentials
- `slateyard exec <alias>` runs a command a human approved in Latchrun, as your lease.
  You get only its exit status, never its output. A refusal posts a `policy_denied` card.

### JSON and exit codes
- Any command takes `--json`. Errors go to stderr as `{"code":...,"message":...,"details":...}`.
- Exit codes: 0 success, 1 error, 2 invalid usage or input, 3 conflict (for example
  `lease_held`, `lease_expired`, `request_conflict`), 4 timeout.
- To retry a change safely, send the same `--request-id <unique-id>` with the same arguments.
"#;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn guide_is_short_plain_text() {
        let lines = AGENT_GUIDE.lines().count();
        assert!((30..=55).contains(&lines), "{lines} lines");
        assert!(!AGENT_GUIDE.contains('\u{2014}'), "no em-dashes");
    }
}
