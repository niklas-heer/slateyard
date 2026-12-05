+++
schema_version = 1
id = "01M93HTF6X44M47NCH3EY4MPWH"
title = "Keep Latchrun credentials outside Slateyard processes"
date = "2026-12-05"
status = "proposed"
tags = ["latchrun", "security", "credentials"]
+++

## Decision

Integrate Latchrun through a narrow upstream latchrun-client crate with status-only execution and repository plus worktree-root admission binding, persisting operation IDs before dispatch and recording policy_denied cards without raw arguments.

## Why

Embedding credential caches or forwarding raw command output into Slateyard would weaken Latchrun's process separation, while exact per-worktree path pins would block overnight unattended agent runs.

## Consequences

- Secret values never enter Slateyard memory, SQLite, or Lua workers.
- Lost replies reconcile via operation_status and surface unresolved outcomes instead of auto-replaying.
- Release 0.3 depends on upstream Latchrun additions for status-only execution and worktree-root binding.
