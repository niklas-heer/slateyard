+++
schema_version = 1
id = "01M93HTF6SSY12R3P7E80A4AGX"
title = "Run Lua scripts via snapshot and plan"
date = "2026-12-05"
status = "proposed"
tags = ["lua", "sandbox", "automation"]
+++

## Decision

Publish agent-written Lua 5.4 scripts as immutable, Selene-linted and StyLua-checked packages executed inside an OS-confined worker process that reads a pinned SQLite snapshot over stdio and returns a proposed mutation plan for atomic commit; keep claim outside the initial script API and require operator confirmation to enable hooks.

## Why

Agents need deterministic, shareable board automation without exposing the filesystem, network, or daemon socket to arbitrary script code, and deferred plans cannot safely obtain and use a new lease proof mid-evaluation.

## Consequences

- Failed or rejected scripts leave board state unchanged and can be replayed deterministically.
- Agents can share libraries via require without risking unauthorized background triggers.
- Scripts that need to claim threads must invoke the CLI or API before running the script.
