+++
schema_version = 1
id = "01M93HTF6PCJ2TP1DNZ3GBCH2V"
title = "Isolate per-attempt worktrees and runner sessions"
date = "2026-12-05"
status = "accepted"
tags = ["worktrees", "runners", "recovery"]
+++

## Decision

Provision a dedicated Git worktree and branch keyed by a unique attempt ULID by default on every Git-backed claim, drive terminal processes behind a SessionBackend trait starting with tmux and none, preserve checkouts on expiry, and write provisioning intents before touching Git or tmux.

## Why

Sharing a working directory across agents or across consecutive attempts lets late or hung processes overwrite another agent's edits, and keying paths by ULID prevents collisions if a backup restore rolls back epoch numbers.

## Consequences

- Late processes keep their old worktree and cannot collide with successor attempts.
- Dirty work survives expiry for inspection or explicit commit carry-forward.
- Linked worktrees still share repository refs and config, so automatic provisioning applies only to trusted local repositories.
