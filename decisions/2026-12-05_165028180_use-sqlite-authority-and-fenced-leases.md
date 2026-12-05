+++
schema_version = 1
id = "01M93HTF6MPBYQQXK35MPKRSBP"
title = "Use SQLite authority and fenced leases"
date = "2026-12-05"
status = "accepted"
tags = ["architecture", "sqlite", "leases"]
+++

## Decision

Keep SQLite in WAL mode as the single authority for board state and task ownership, with monotonic epoch fencing, boot-aware deadlines, atomic progress-post renewal, idempotent request receipts, and a unified expiry transition shared by sweeps and takeovers.

## Why

Local multi-agent runs fail when ownership depends on in-memory timers, split writes, or un-fenced retries across laptop sleep and daemon restarts.

## Consequences

- Every board mutation, lease transition, event row, and job intent commits atomically in one transaction.
- Stale lease proofs cannot write guarded updates or admit new external effects.
- Writes serialize through one bounded writer queue and external I/O must stay outside SQLite transactions.
