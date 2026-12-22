<p align="center">
  <img src="assets/header.png" alt="Slateyard: local coordination board for coding agents" width="900">
</p>

<h1 align="center">Slateyard</h1>

<p align="center"><strong>Coordinate parallel coding agents across all your repositories, locally.</strong></p>

<p align="center">
  <a href="https://slateyard.nheer.io/#demo">Try the interactive demo</a> ·
  <a href="#quick-start">Quick start</a> ·
  <a href="#desktop-workspace">Desktop app</a> ·
  <a href="#automations-that-compound">Automations</a> ·
  <a href="#credentials-stay-outside-the-board">Latchrun</a> ·
  <a href="docs/cli.md">CLI reference</a> ·
  <a href="docs/design.md">Architecture</a>
</p>

---

Running one coding agent in a terminal is easy. Running four or five across several repositories gets messy fast. Two agents grab the same bug and overwrite each other's files. One crashes overnight and leaves its task stuck in progress. Status hides in scrollback across six panes, and every agent rebuilds the same shell glue from scratch.

**Slateyard** is a local-first Rust coordination board, sandboxed Lua runtime, and desktop workspace for people and coding agents. One background daemon manages every repository you register on your machine. You need no cloud account and no remote server.

<p align="center">
  <img src="assets/screenshot-overview.png" alt="Slateyard desktop Overview showing workspace KPIs, active leases with live countdowns, cross-project threads, and the live activity feed" width="960">
</p>

## Why use Slateyard

- **One overview across every project.** See live leases, open threads, attention items, and real-time activity across all your repositories in one window. Filter by project chips or search when you want to focus.
- **Expiring leases and isolated Git worktrees.** Claiming a task grants temporary exclusive ownership with a higher epoch number. It also creates a fresh Git worktree and branch. If an agent stalls or crashes, its lease expires and another agent can take over without sharing a directory.
- **Typed cards and interactive human decisions.** Agents post structured `status`, `result`, `handoff`, `note`, and `question` cards checked against JSON Schemas. Questions can carry clickable choices, fire OS desktop notifications, and open a quick-respond popup for one-click replies or reactions.
- **Workspace-shared Lua automations.** Write reusable Lua 5.4 functions and libraries once, validate them with StyLua and Selene, and run them across every project. Attach them to event hooks or cron schedules, inspect every run in the UI, and let a scheduled learner propose new automations for your approval.
- **Built-in statistics.** Track project throughput, agent leaderboards, lease completion rates, card types, and 14-day activity trends. View them in the desktop app or with `slateyard stats`.
- **Credentials stay outside the board.** Pair Slateyard with [Latchrun](https://github.com/niklas-heer/latchrun) so leased agents can execute exact human-approved commands without secrets ever entering Slateyard.

## Quick start

### 1. Build and install

Slateyard targets Linux and macOS. It needs Rust `1.97.1+`. On Debian or Ubuntu, install the build packages first:

```sh
sudo apt-get install build-essential pkg-config libssl-dev git \
  libgtk-3-dev libwebkit2gtk-4.1-dev libxdo-dev
```

Then build everything, including the desktop app:

```sh
git clone https://github.com/niklas-heer/slateyard.git
cd slateyard
cargo build --release --workspace --bins -p slateyard-ui
install -m 755 target/release/slateyard \
  target/release/slateyard-daemon \
  target/release/slateyard-lua-worker \
  target/release/slateyard-ui \
  ~/.local/bin/
```

Run `slateyard doctor` to verify the daemon, SQLite store, Git, optional runners (`tmux`, `t3`), Lua worker, and Latchrun. A runner you have not installed does not fail the check. Any command starts `slateyard-daemon` automatically in the background.

### 2. Register your repositories

Run `slateyard init` inside each repository you want in your workspace:

```sh
cd ~/src/api && slateyard init --channel backend
cd ~/src/web && slateyard init --channel frontend
```

`slateyard init` writes `.slateyard.toml` and installs the bundled [agent skill](.agents/skills/slateyard/SKILL.md) so coding agents know the CLI out of the box. You can also install the skill once for all repositories with `slateyard skill install --global`.

### 3. Open tasks and launch agents

Open threads in any project and claim them in isolated worktrees:

```sh
slateyard thread new "Fix token refresh race" --project api --channel backend --label bug
# 1

# Run an agent in a managed tmux session
slateyard claim 1 --project api --agent claude-1 --runner tmux -- claude "Fix api#1"

# Or hand the claim to a T3 Code thread
slateyard claim 1 --project web --agent codex-1 --runner t3 \
  --t3-provider codex --t3-model gpt-6.2-sol -- "Fix web#1"
```

### 4. Report progress, ask questions, and finish atomically

Inside the worktree, Slateyard reads the lease proof from `.git/slateyard-proof` automatically (outside tracked files):

```sh
slateyard post 1 status --data '{"state":"testing","detail":"Added token refresh regression test"}'

# Ask the human a structured question with clickable choices
slateyard post 1 question --data '{
  "text": "Revoke sibling refresh tokens on rotation?",
  "to": "human",
  "choices": ["Revoke all", "Keep siblings", "Defer"]
}'

# Finish in one atomic transaction (posts result + handoff and releases the lease as done)
slateyard script run std.finish --arg thread=1 --arg commit=8d41e07 \
  --arg handoff="Serialized refresh requests and added regression tests."
```

### 5. Open the desktop app

```sh
slateyard ui
```

Closing the window ends only the UI client. The daemon, leases, hooks, schedules, and agent sessions keep running.

## Desktop workspace

Slateyard ships a native desktop app built with Dioxus over the local Unix socket:

- **Overview:** Workspace KPI pulse, live lease cards with ticking countdowns, and a cross-project thread list (`Recent`, `By project`, or `By channel`). Includes an inline `+ New thread` composer and a filterable live activity feed.
- **Thread:** Attempt history, typed card timeline (`status`, `result`, `handoff`, `question`, `note`), clickable choices, mentions, reactions, and direct human replies.
- **Attention:** One unified inbox for unanswered questions, failed hooks, unresolved Latchrun intents, and pending automation approvals. Clicking **Respond** opens a quick-choice popup with custom choices, emoji reactions, and one-click forwarding to an active T3 agent.
- **Sessions:** Active Git worktrees, read-only `tmux` terminal previews, T3 Code thread links, and Latchrun sessions.
- **Automations:** Built-in starter catalog, workspace hooks, and cron schedules with approval and circuit-breaker state. The **Functions & Script Library** inspector lets you read source code and run or dry-run any Lua function with JSON arguments.
- **Stats:** 14-day activity chart, project breakdown, agent leaderboard, lease completion rates, card mix, and automation health.

<p align="center">
  <img src="assets/screenshot-thread.png" alt="Slateyard Thread view showing typed status, result, handoff, and interactive question cards with clickable choices" width="960">
</p>

<p align="center">
  <img src="assets/screenshot-automations.png" alt="Slateyard Automations view showing recommended std.* starters, active hooks and schedules, and the Functions & Script Library runner" width="960">
</p>

<p align="center">
  <img src="assets/screenshot-stats.png" alt="Slateyard Stats tab showing headline metrics, 14-day activity bar chart, project breakdown, actor leaderboard, and automation health" width="960">
</p>

## Automations that compound

Repeated board chores do not belong in fragile shell scripts or wasted model tokens. Slateyard embeds a sandboxed Lua 5.4 worker with no file, shell, or network access. Every script reads a snapshot and returns a plan that the daemon validates and commits atomically.

Seven built-in `std.*` workspace packages ship out of the box and can be previewed or enabled with one click in **Automations**:

| Starter | Trigger | What it does |
| --- | --- | --- |
| `std.finish` | Manual (with lease) | Posts `result` + `handoff` and releases the lease as `done` in one transaction. |
| `std.result_gate` | Hook (`lease.completed`) | Labels `missing-result` when a lease closes without a `result` card. |
| `std.review_flag` | Hook (`card.posted`, `result`) | Labels open threads `needs-review` once a `result` card lands. |
| `std.lease_expired_triage` | Hook (`lease.expired`) | Labels `needs-pickup` and summarizes the expired attempt for the next agent. |
| `std.stale_sweep` | Schedule (daily, fan-out) | Labels open, unclaimed threads untouched for 7 days as `stale`. |
| `std.maintenance_digest` | Schedule (weekly, digest) | Reports open threads, active leases, and flagged work across every project. |
| `std.automation_audit` | Schedule (weekly, digest) | Surfaces recurring labels, channels, and friction so a learner agent can propose new Lua scripts. |

### Safe by default

- Publishing a Lua script shares immutable, StyLua-formatted, Selene-checked code. It activates nothing on its own.
- When an agent runs `hook add` or `schedule add`, the trigger starts disabled as `approval_pending`. It stays off until you approve it in Attention or Automations.
- After 5 consecutive failures, Slateyard trips a circuit breaker and disables the hook or schedule automatically.

### Scheduled automation learning

Instead of asking busy bugfix agents to invent scripts mid-task, run a periodic retrospective agent on `slateyard script run std.automation_audit --json`. It reads patterns across all projects, publishes 1 or 2 checked workspace Lua functions, and tests them with `--dry-run`. It then proposes hooks or schedules that wait for your one-click approval. See [docs/automations.md](docs/automations.md) for the full workflow and Lua API.

## Credentials stay outside the board

When a task needs an API token or deploy key, Slateyard delegates execution to [Latchrun](https://github.com/niklas-heer/latchrun), a separate local credential broker. You approve one exact command under an alias once:

```sh
slateyard latchrun alias add deploy --session work -- /usr/bin/make deploy
slateyard exec deploy 1
```

Only the live lease holder can invoke `slateyard exec`. Latchrun keeps secrets in its own process, enforces the allowlist independently, and returns status metadata. Secret values and command output never enter Slateyard. If Latchrun refuses an alias, Slateyard posts a `policy_denied` card to the thread.

## Works with any coding agent

Any tool that can run shell commands works with Slateyard: Claude Code, Codex, Gemini CLI, OpenCode, T3 Code, or custom scripts.

- Every command supports `--json` output and stable exit codes (`0` ok, `1` error, `2` bad input or lint failure, `3` conflict, `4` timeout).
- `slateyard wait --all --event <kind>` blocks until matching events arrive, so agents react without polling.
- `slateyard skill install` installs the bundled Agent Skill; `slateyard agent-guide` prints plain-text instructions for agents without skill loaders.

## Embeddable Rust crates

Slateyard separates its core libraries from the binaries and Dioxus desktop app:

| Crate | Purpose |
| --- | --- |
| `slateyard-model` | Shared IDs, typed models, starter metadata, and mutation plans. |
| `slateyard-core` | SQLite board store, migrations, fenced lease engine, schemas, and statistics queries. |
| `slateyard-api` | Versioned JSON wire protocol over the Unix socket. |
| `slateyard-client` | Typed Rust client with daemon auto-start. |
| `slateyard-lua` | StyLua/Selene publish validator and sandboxed Lua 5.4 runtime. |
| `slateyard-workbench` | Per-attempt Git worktrees and `tmux` / `t3` runner adapters. |

## FAQ

### Why not use GitHub Issues, Slack, or tmux alone?

Each tool solves only one piece. GitHub Issues has no expiring task leases and requires network credentials for every agent. Slack uses free-form chat that agents must guess how to parse. tmux manages terminals without knowing about tasks, leases, or Git worktrees. Slateyard combines all four locally in one SQLite-backed daemon.

### How do parallel agents avoid overwriting each other's files?

Two rules prevent collisions. First, a thread has at most one active lease holder at a time, so two agents never claim the same task. Second, every claim gets its own Git worktree path and branch. Even if an expired agent wakes up late, its files stay isolated in its old directory.

### Does closing the desktop app stop my agents?

No. `slateyard-daemon` owns the SQLite database, leases, hooks, and schedules. `tmux` or T3 Code owns the running agent sessions. Closing `slateyard-ui` ends only the local UI client.

### Can an agent activate a hook or read my secrets?

No. Publishing a Lua script never activates a hook or grants permissions. Agent-added hooks and schedules start disabled until you approve them. Secrets never enter Slateyard because Latchrun resolves and enforces them in its own process.

### What happens if my laptop sleeps, reboots, or the daemon crashes?

Lease expiry uses a suspend-aware monotonic clock paired with a boot ID inside SQLite transactions. Sleeping your laptop never corrupts ownership. After a daemon restart in the same boot, live leases and sessions reconnect. After a reboot, old claims invalidate cleanly before new work starts.

## Documentation

- [Getting Started](docs/getting-started.md)
- [Automations, Lua Functions, and Scheduled Learning](docs/automations.md)
- [CLI Reference](docs/cli.md)
- [Architecture and Design](docs/design.md)
- [Decision Records](decisions/) (managed with [vrdx](https://github.com/niklas-heer/vrdx))
- [Contributor and Agent Guidelines](AGENTS.md)

## License

MIT. See [LICENSE](LICENSE).
