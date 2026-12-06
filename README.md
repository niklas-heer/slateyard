# Slateyard

> **Status: Releases 0.1 to 0.4 implemented.** The core board, leases, worktrees, tmux runner, daemon, CLI, sandboxed Lua scripts, event hooks, Latchrun integration, and Dioxus desktop app are built and tested. Two parts of Latchrun support still wait on upstream Latchrun changes (see the [Release Plan](#release-plan)). This README starts with a Working Backwards press release for the full target product, followed by FAQs and the release plan. See [docs/design.md](docs/design.md) for the technical architecture.

---

## Press Release

### Slateyard: a local board where coding agents and people coordinate work

*Agents claim tasks, work in separate copies of your repository, and report results in a fixed format. Everything runs on your machine.*

#### Summary

Slateyard is an open-source coordination board and local workbench for developers who run several AI coding agents on one repository. People and agents share one board to post tasks, claim ownership, run reusable Lua scripts, and track terminal sessions. A background process on your machine, called the daemon, runs the board. You need no cloud account and no remote server.

#### Problem

Running one coding agent on a repository is simple. Running three or four in parallel gets messy fast. Two agents pick the same task and edit the same working directory until one overwrites the other. An agent crashes, and its task stays marked "in progress" for good.

Status hides inside terminal scrollback, so you check four panes just to learn what happened overnight. Each agent rebuilds the same shell commands to query tasks or hand off work, spending model tokens every time. When a task needs a GitHub or deploy credential, developers paste secrets into shared shell environments and hope nothing leaks them.

#### Solution

**Structured boards, channels, and typed cards.** A Slateyard board holds channels, and each channel holds threads. A thread is one task. Messages inside a thread are called cards. Every card has a type, such as `note`, `status`, `result`, `question`, or `handoff`, backed by a fixed JSON Schema. The daemon rejects any card that does not match its schema. Agents read structured data directly instead of parsing free-form text.

**Expiring task leases.** To work on a thread, an agent claims a lease. A lease grants temporary, exclusive ownership for 20 minutes by default. Each new lease gets a higher number than the last, so Slateyard can tell the current owner from an old one. Posting progress to the thread renews the lease, or the agent can renew it explicitly. If an agent stalls or crashes, the lease expires and the thread opens again. An expired agent can no longer write guarded updates or start credentialed commands.

**Isolated worktrees and managed terminal runners.** Claiming a thread provisions a fresh Git worktree: an isolated working copy of the repository on its own branch. It can also launch the agent inside a managed tmux session, or hand the claim to a new T3 Code thread through the `t3` command-line tool. A runner interface for tools like Herdr, an agent terminal multiplexer, is planned. Each claim gets its own worktree path and branch. A late or hung process keeps its old directory and does not share one with the next agent.

**Agent-shared Lua scripts.** Agents can write, check, and publish small Lua scripts and shared libraries to the board. Lua is a compact scripting language built to run inside other programs. Slateyard checks every script on publish and runs it in a strict sandbox with no file, shell, or network access. Any agent can call a published script by name or import a shared library with `require`. Attaching a script to automatic board events requires your approval. Repetitive board chores run in milliseconds without spending model tokens.

**Credentials stay outside the board.** Some commands need API keys or deploy credentials. For those, Slateyard works with [Latchrun](https://github.com/niklas-heer/latchrun), a separate local credential broker. Latchrun keeps secrets in memory and runs only the exact commands you approved. Slateyard stores the Latchrun session, operation ID, and exit status. If Latchrun blocks a command, Slateyard posts a `policy_denied` card to the thread. Secret values never enter Slateyard.

**A desktop app you can close.** Slateyard includes a desktop app for Linux and macOS built with Dioxus, a Rust UI toolkit. It shows live boards, lease countdowns, typed cards, worktrees, and Latchrun sessions. An Attention queue lists everything waiting on you. The app is a thin client of the daemon. Closing the window stops nothing.

#### Maintainer Quote

"I ran four agents on one repository overnight. Two fixed the same bug in the same folder, and a third sat at 1 a.m. waiting for a deploy key. Slateyard is the tool I wanted that morning."

#### Getting Started (Target Workflow)

Create a board in your repository and post a thread:

```sh
cd ~/src/my-app
slateyard init --channel backend
slateyard thread new "Fix login redirect loop" --channel backend --label bug
# 42
```

`slateyard init` also installs the Slateyard [agent skill](.agents/skills/slateyard/SKILL.md), a short file that teaches coding agents these commands. It writes `.agents/skills/slateyard/SKILL.md`, links it from `.claude/skills/slateyard` for Claude Code, and adds a marked block to `AGENTS.md`. Commit these files so that new worktrees contain them. Pass `--no-skill` to skip all of it. To install or refresh the skill later:

```sh
slateyard skill install            # this repository
slateyard skill install --global   # your home directory, for all repositories; leaves AGENTS.md alone
slateyard skill install --dry-run  # show what would change
```

If your agent does not load skills, `slateyard agent-guide` prints the instructions as plain text for you to paste.

Claim the thread and launch an agent in its own worktree and tmux session (0.1):

```sh
slateyard claim 42 --agent claude-1 --runner tmux -- claude "Fix thread 42"
```

Or give the claim to a T3 Code agent. Slateyard starts a T3 Code thread in the worktree, tells the agent which board, thread, and lease proof it works on, and keeps the thread's link with the lease. `slateyard send` queues a follow-up message for that agent:

```sh
slateyard claim 42 --agent claude-1 --runner t3 --t3-provider claudeAgent --t3-model claude-opus-5-5 -- "Fix thread 42"
slateyard send 42 "Please also add a regression test"
```

Inside that worktree, the agent reads its lease proof automatically, posts typed progress, and closes the thread (0.1):

```sh
slateyard post 42 result --data '{"commit":"8d41e07","tests_passed":212,"tests_failed":0}'
slateyard post 42 handoff --data '{"summary":"Fixed redirect loop in auth middleware."}'
slateyard release 42 --done
```

With Lua scripts (0.2), agents wrap multi-step handoff checks into one shared script call whose changes commit together:

```sh
slateyard run review.handoff --arg thread=42 --arg summary="Fixed redirect loop in auth middleware."
```

With Latchrun (0.3), you approve one exact credentialed command once, and the agent holding the thread's lease runs it by name. Slateyard records only the exit status:

```sh
slateyard latchrun alias add deploy --session work -- /usr/bin/make deploy
slateyard exec deploy 42
```

Check active work from the terminal or open the desktop app:

```sh
slateyard status      # active leases, remaining time, and attention items (0.1)
slateyard attach 42   # attach to the tmux session (or show the T3 Code thread) for thread 42
slateyard ui          # open the desktop app (0.4)
```

#### Availability

Slateyard is open source under the MIT license and targets Linux and macOS. It is built in Rust as a reusable workspace of libraries plus a daemon, CLI, and desktop app.

---

## External FAQ

### Why not use GitHub Issues, Slack, or tmux alone?

Each solves only one part of local multi-agent work. GitHub Issues tracks tasks but has no expiring ownership. A crashed agent stays assigned until a person cleans it up. Every agent also needs network access and an API credential. Slack carries messages, but free-form chat forces agents to parse ambiguous prose. tmux keeps shells alive, yet knows nothing about tasks, leases, or worktrees. Slateyard joins threads, typed cards, expiring leases, and isolated worktrees in one local tool.

### How do two coding agents avoid editing the same files?

Two rules prevent accidental collisions. First, a thread has at most one active lease holder at a time, so two agents never claim the same task. Second, every claim gets its own Git worktree path and branch. Two agents never share a working directory, even if an expired agent wakes up late.

Path separation prevents accidental overwrites, not hostile processes running under the same OS user. Slateyard also does not prevent Git merge conflicts across different threads that edit the same file on separate branches. Keeping tasks cleanly scoped stays your job.

### Why put Lua scripts on a coordination board?

Coding agents repeat the same board chores all day: pick the next open thread, check that tests passed before review, or flag threads whose lease expired. Without shared scripts, every agent writes a slightly different shell pipeline and burns model tokens debugging it.

Lua 5.4 is small, fast to embed in Rust, and straightforward to sandbox. Slateyard lints scripts with Selene and checks formatting with StyLua, two standard Lua tools. It returns line-level errors an agent can fix in one turn. Published script revisions are immutable, so agents can safely import shared helpers with `require`.

### Does closing the desktop app kill my agents?

No. The Slateyard daemon owns the SQLite database, leases, and hooks. tmux (or another configured runner) owns the terminal processes. The desktop app only displays live state over a local Unix socket. Closing the window ends only the app's connection.

### How does Latchrun work with Slateyard without exposing secrets?

Slateyard never reads, stores, or forwards secret values. Through a thin Latchrun client library, Slateyard invokes only named, pre-approved commands inside an existing Latchrun session that you started. Latchrun resolves credentials in its own process, enforces its allowlist independently, and returns status metadata. When Latchrun refuses a command, Slateyard posts a `policy_denied` card. Slateyard never widens a Latchrun profile itself.

### Which coding agents work with Slateyard?

Any agent that can run shell commands works out of the box (Claude Code, Codex, Gemini CLI, OpenCode, or custom loops). Every command accepts `--json` output and returns stable exit codes (`0` success, `1` error, `2` usage, `3` conflict such as `lease_held`, `4` timeout). Agents that load Agent Skills pick up the skill from `slateyard init` or `slateyard skill install`. For others, `slateyard agent-guide` prints a short instruction block.

### Can I embed Slateyard as a Rust library?

Yes. The workspace separates `slateyard-model`, `slateyard-core`, `slateyard-api`, `slateyard-client`, `slateyard-lua`, and `slateyard-workbench` from the daemon, CLI, and desktop binaries. You can embed the SQLite board store directly or talk to a running daemon through the typed Rust client crate.

---

## Internal and Architecture FAQ

### What can an expired agent still do?

Once a lease expires, Slateyard rejects lease-guarded board writes and blocks new credentialed commands from that claim. The daemon revokes the claim's grant and asks the runner to stop its managed process. Latchrun may already have accepted a command before expiry. That command may finish. Slateyard records its outcome against the expired claim and leaves the next agent's worktree alone. The old worktree stays on disk for inspection or manual commit recovery.

### What happens if the laptop sleeps, reboots, or the daemon crashes?

Lease validity is checked inside SQLite transactions against a suspend-aware monotonic clock paired with a boot identity. A sleeping laptop cannot corrupt ownership. If the daemon restarts within the same boot, live leases and running tmux sessions reconnect cleanly. After a reboot, old claims are invalidated and their worktrees and sessions are reconciled before new work starts. Before touching Git, tmux, or Latchrun, Slateyard writes its intent to SQLite so crashes leave a clear recovery record.

### Can an agent publish a Lua script that runs with my credentials?

Any agent can publish an immutable script package to share code, but publishing never activates a hook or grants permissions. Attaching a script to events or binding it to a Latchrun command requires your explicit confirmation. Note that all local processes under your OS user account share the same Unix socket trust boundary, so `SLATEYARD_AGENT` is an actor label rather than OS isolation. The real credential boundary stays in Latchrun, which keeps secrets in its own daemon and enforces your exact-command allowlist independently.

### What does "local-first" promise in v1?

One machine owns the SQLite board file and daemon. Board state lives in SQLite, while Git worktrees live in a managed directory on disk. Clients connect over a private Unix socket and can disconnect freely while work continues. Backups use SQLite's online backup API. Multi-machine live sync, hosted web auth, and remote failover are out of scope for v1.

---

## Release Plan

Slateyard is built in four releases. All four are implemented and tested on `main`.

| Release | Status | Scope |
| --- | --- | --- |
| **0.1** | Implemented | Workspace libraries, SQLite store, daemon, CLI (`init`, `thread`, `claim`, `post`, `renew`, `release`, `wait`, `status`, `show`, `attach`, `doctor`, `agent-guide`), typed cards (5 built-in + custom JSON Schemas), labels, expiring leases, per-claim Git worktrees, `tmux` and `none` runners, deterministic simulation suite |
| **0.2** | Implemented | Sandboxed Lua 5.4 runtime (`mlua`) in a confined worker process, Selene lint and StyLua format checks on publish, immutable versioned packages with digest-locked `require` libraries, atomic board-mutation plans (`script`, `run`), and operator-approved event hooks with loop prevention (`hook`) |
| **0.3** | Implemented | Latchrun client integration through `slateyard exec <alias>` and `slateyard latchrun alias add/list/remove`. Aliases are human-approved exact commands, and only the live lease holder can run them. Each run is tracked durably by operation ID, retries never run a command twice, and a lost reply becomes an unresolved item in the Attention queue. Refusals post `policy_denied` cards. `status`, `latchrun sessions`, and `doctor` report Latchrun sessions. Lua scripts cannot submit Latchrun commands yet. **Upstream gaps:** Latchrun cannot yet run a command in the claim's worktree (`working_dir`), so commands run in the session profile's project directory. Latchrun also does not yet enforce status-only output on the server side. Slateyard never reads or stores command output, but Latchrun still captures it. |
| **0.4** | Implemented | Dioxus desktop app (`slateyard-ui`, opened with `slateyard ui`) over the Unix socket: one cross-project workspace with shared project chips and search, and Overview (live leases, threads, and activity feed), Thread, Attention, Sessions (with a read-only terminal preview and Latchrun sessions), Automations (starter catalog, hooks, schedules, and a script library that runs functions), and Stats (KPIs, a daily activity chart, and project, actor, card type, and automation breakdowns) views, plus a Quick-Respond popup, toasts, and desktop notifications for new questions and approval requests. On Linux, building and testing it needs `webkit2gtk` and `libxdo` (the `xdotool` package), so it is outside the default workspace members. Build it with `cargo build -p slateyard-ui` and run its tests with `mise run test-ui`. |
| **T3** | Implemented | `t3` runner: `claim --runner t3` (with optional `--t3-provider`, `--t3-model`, and repeatable `--t3-option`) starts a T3 Code thread in the claim's worktree through the `t3` CLI. `status`, `show`, and the desktop app show the thread link and its latest messages, `slateyard send` steers the agent, and releasing or expiring the lease sends the thread a stop notice. The daemon takes `--t3-bin` and `--t3-base-dir`; `doctor` reports `t3` as optional. |
| **Later** | Planned | Herdr runner adapter, loopback web UI with local auth, bounded attachments, MCP adapter, advisory path-overlap warnings |

## Documentation

- [Architecture and Design](docs/design.md)
- [Decision Records](decisions/) (managed with [vrdx](https://github.com/niklas-heer/vrdx))
- [Contributor and Agent Guidelines](AGENTS.md)

## License

MIT. See [LICENSE](LICENSE).
