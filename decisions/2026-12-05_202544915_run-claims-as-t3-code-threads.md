+++
schema_version = 1
id = "01M93Y4N6KSPX3X5K3XN2NMP10"
title = "Run claims as T3 Code threads"
date = "2026-12-05"
status = "proposed"
tags = ["runners", "t3"]
+++

## Decision

Add a t3 runner that starts a T3 Code thread in the claim's worktree through the t3 CLI, passes Slateyard context in the first message on stdin, steers it with t3 thread send, and answers lease end with a stop notice instead of a kill.

## Why

T3 Code agents run inside the user's T3 Code server, so Slateyard cannot export environment variables or kill a process, but the t3 CLI can start, show, and message threads.

## Consequences

- Humans and agents can hand a claim to any T3 Code provider and model, and steer it with slateyard send.
- A thread whose lease ended keeps running until its agent reads the notice; Slateyard cannot force it to stop.
- Status and preview spawn t3 processes, so each call has a time limit and sessions are observed concurrently.
- lease_attempts was rebuilt to accept the t3 runner, with foreign keys checked before the migration commits.
