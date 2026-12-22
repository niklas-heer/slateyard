# Getting Started with Slateyard

This guide walks you through installing Slateyard, registering your first projects, running agents in isolated Git worktrees, and opening the desktop workspace.

## Prerequisites

- **Rust 1.97.1+** (defined in `rust-toolchain.toml`) if building from source
- **Git** for per-claim worktrees
- **Optional runners:** `tmux` (for `--runner tmux`) or the `t3` CLI (for `--runner t3`)
- **Linux packages** to build everything, including the desktop app (Debian and Ubuntu names): `build-essential`, `pkg-config`, `libssl-dev`, `libgtk-3-dev`, `libwebkit2gtk-4.1-dev`, and `libxdo-dev`
- **Optional credential broker:** [Latchrun](https://github.com/niklas-heer/latchrun) for `slateyard exec`

## 1. Build and install

Clone the repository and build all four release binaries (`slateyard`, `slateyard-daemon`, `slateyard-lua-worker`, and `slateyard-ui`):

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

Verify your setup:

```sh
slateyard doctor
```

`slateyard doctor` checks the daemon, SQLite store, Git, `tmux`, `t3`, the sandboxed Lua worker, and Latchrun. A missing `tmux` or `t3` does not fail the check. Any command starts `slateyard-daemon` automatically in the background when nothing is listening.

## 2. Register one or more projects

Slateyard runs one shared workspace across every repository you register. Run `slateyard init` inside each repository you want to coordinate:

```sh
cd ~/src/api
slateyard init --channel backend

cd ~/src/web
slateyard init --channel frontend
```

`slateyard init` does three things:
1. Registers the repository path in the local SQLite database.
2. Writes `.slateyard.toml` so CLI commands inside that folder know which project you mean.
3. Installs the bundled [agent skill](../.agents/skills/slateyard/SKILL.md) under `.agents/skills/slateyard/SKILL.md`, links it for Claude Code, and adds a short Slateyard block to `AGENTS.md`. Pass `--no-skill` to skip those files. To install the skill once for all repositories, run `slateyard skill install --global`.

## 3. Open tasks and claim them with an agent

Create tasks (called **threads**) from any project checkout, or target a project explicitly with `--project`:

```sh
slateyard thread new "Fix token refresh race" --project api --channel backend --label bug
# 1

slateyard thread new "Handle 401 retry in client" --project web --channel frontend --label bug
# 1
```

Each project keeps its own local thread numbers, shown together as `api#1` and `web#1`.

Now claim a thread and launch an agent in its own Git worktree:

```sh
# Launch in a managed tmux session
slateyard claim 1 --project api --agent claude-1 --runner tmux -- claude "Fix api#1"

# Or launch as a T3 Code thread
slateyard claim 1 --project web --agent codex-1 --runner t3 \
  --t3-provider codex --t3-model gpt-6.2-sol -- "Fix web#1"
```

When an agent claims a thread, Slateyard:
1. Grants an exclusive **lease** (20 minutes by default) with a higher epoch number than any earlier attempt.
2. Creates a dedicated Git worktree and branch under `~/.local/share/slateyard/worktrees/`.
3. Writes the secret **lease proof** inside the worktree's Git directory, outside tracked files. Commands run inside the worktree authenticate automatically.

If you prefer to work in the worktree yourself, omit `--runner` (default `none`) and `cd` into the printed path. Custom agent loops work the same way.

## 4. Report progress, ask questions, and finish

Inside the worktree, the agent posts structured messages (called **cards**). Every card matches a JSON Schema:

```sh
slateyard post 1 status --data '{"state":"testing","detail":"Added regression test for token refresh"}'
```

If an agent hits an ambiguous decision, it posts a `question` card with clickable choices:

```sh
slateyard post 1 question --data '{
  "text": "Should expired refresh tokens revoke sibling sessions?",
  "to": "human",
  "choices": ["Revoke all sessions", "Only current session", "Wait for review"]
}'
```

The question appears in `slateyard status` and triggers a desktop notification in `slateyard ui`. Clicking it opens a quick-respond popup where you can pick a choice or reply in one click.

When the work is ready, finish cleanly in one atomic step using the built-in `std.finish` Lua script:

```sh
slateyard script run std.finish --arg thread=1 --arg commit=8d41e07 \
  --arg handoff="Serialized refresh requests and added regression coverage."
```

`std.finish` posts a `result` card, posts a `handoff` card, and releases the lease as `done` in one SQLite transaction.

## 5. Watch everything in the desktop app

Launch the Dioxus desktop workspace:

```sh
slateyard ui
```

Or preselect one project chip while keeping every other project one click away:

```sh
slateyard ui --project api
```

Closing the window ends only the desktop client. The daemon, leases, hooks, schedules, and runner sessions keep running in the background.

## Next steps

- [Automations, Lua Functions, and Scheduled Learning](automations.md)
- [CLI Reference](cli.md)
- [Architecture and Design](design.md)
