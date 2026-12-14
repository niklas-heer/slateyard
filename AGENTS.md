# Working in Slateyard

Slateyard is a local-first Rust coordination board, sandboxed Lua script runtime, and workbench for coding agents and humans. See [README.md](README.md) for the product overview and [docs/design.md](docs/design.md) for the architecture.

## Verification

Run the full check suite before committing:

```sh
mise run check
```

Individual tasks: `mise run fmt`, `mise run test`, `mise run build`, `mise run check-decisions`, `mise run clean-debug`, and `mise run clean`.

CI runs the same checks: `.github/workflows/check.yml` calls the Dagger pipeline in `.dagger/main.dang`, which runs `mise run check` and the release build on Linux. Run it locally with `mise run ci` (needs a running container engine).

## Rust standards

- Target stable Rust `1.97.1` and edition `2024`, matching `rust-toolchain.toml` and `mise.toml`.
- Inherit strict workspace lints: `unsafe_code = "forbid"`, `unused_must_use = "deny"`, Clippy `pedantic` and `nursery` at `priority = -1`, plus `unwrap_used`, `expect_used`, `indexing_slicing`, `arithmetic_side_effects`, `unreachable`, `unimplemented`, `unchecked_time_subtraction`, `todo`, `string_slice`, `panic_in_result_fn`, `panic`, `exit`, and `as_conversions` denied.
- Keep `unsafe_code = "forbid"` across all first-party crates (it cannot be overridden per module). Scope any macro allowance needed for Dioxus `rsx!` strictly to overridable Clippy lints on the affected UI module.
- Keep `overflow-checks = true` in `[profile.release]`.
- Keep public library crates (`slateyard-model`, `slateyard-core`, `slateyard-api`, `slateyard-client`, `slateyard-lua`, `slateyard-workbench`) decoupled from binaries and Dioxus.
- Prefer observable end-to-end tests and deterministic simulation tests for stateful lease, crash-recovery, and scheduling logic.

## Decision records

Lasting architectural choices live in [decisions/](decisions/) in [vrdx](https://github.com/niklas-heer/vrdx) format.

- Install `vrdx` with `brew install niklas-heer/tap/vrdx` (or from the upstream repository) and run `vrdx guide` for conventions.
- Consult `vrdx context "<question>" --json` before making a consequential choice.
- Record new choices with `vrdx new --from-json - --json` or `vrdx new "<title>" --body-file <file>`, keeping unapproved choices as `proposed` and marking `accepted` only when explicitly authorized.
- Verify records with `mise run check-decisions` (which runs `vrdx validate --json` and `vrdx fmt --check`).

<!-- slateyard:begin -->
## Slateyard

Agents and people coordinate work in this repository through the Slateyard task board. Before you
claim, report on, or finish a task, read `.agents/skills/slateyard/SKILL.md`. Name yourself with
`--agent <name>` or `SLATEYARD_AGENT` when you claim.
<!-- slateyard:end -->
