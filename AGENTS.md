# AGENTS.md

Every rule is mandatory unless it states an exception. Where rules overlap, the
narrower one governs.

## Working agreement

- Implementation requests authorize the edits and validation needed for the
  task. Resolve routine, reversible details from repository conventions. Reviews
  and plans authorize only inspection and checks that leave maintained files
  unchanged.
- **Committing and pushing each require explicit instructions.** Publishing,
  deploying, and destructive operations require authorization for those actions.
  Never ask twice for the same action and scope unless authorization was
  withdrawn.
- Ask when the available context cannot settle a decision that changes requested
  behavior, a public contract, or scope. If mandatory rules conflict, name the
  conflict and pause only the blocked action. Continue independent work.
- Report what changed, what you ran, and what remains. For each blocked check,
  name the command, the blocker, and the behavior left unverified. Never count a
  blocked check as passed.

## Sources of truth

Maintain each fact in one place. Link to its source elsewhere and update
affected references in the same change.

- [README.md](README.md) introduces the workspace, MCP setup, and library usage.
- Read the relevant crate's manifest description and crate-root docs for its
  responsibilities. Code and rustdoc define behavior, rationale, and API
  contracts.
- The [workspace manifest](Cargo.toml) and member manifests define dependencies,
  features, and lint levels. Consult the [toolchain](rust-toolchain.toml),
  [Clippy](clippy.toml), and [rustfmt](rustfmt.toml) configurations for tool
  settings.

## Verification

Read the [CI workflow](.github/workflows/ci.yml) for commands, environment
variables, targets, and platform coverage.

- Run the checks relevant to the changed behavior, affected crates, and their
  consumers. Fix failures caused by your changes.
- Before pushing, run the full set of checks from the repository root.
  Distinguish local results from coverage that requires another host platform or
  a live KiCad installation.
- Review the affected contracts even when automated checks pass.

### Live KiCad tests

Opt-in end-to-end tests in `crates/kicad-mcp/tests/live_kicad/` exercise the
compiled `kicad-mcp` binary over stdio against a real `kicad-cli` process. They
are marked `#[ignore]` so CI without KiCad stays green. Run them locally when
changing IPC commands, tool behavior, geometry transforms, or exports:

```bash
KICAD_MCP_TEST_CLI=/path/to/kicad-cli \
  cargo test -p kicad-mcp --test live_kicad -- --ignored --nocapture
```

Omit `KICAD_MCP_TEST_CLI` to use `kicad_ipc_client::default_cli_path()`.

## Architecture and dependencies

Dependencies point strictly to lower-numbered layers, enforced by
[deny.toml](deny.toml).

### Where code belongs

- **L1 protocol (`kicad-ipc-proto`).** Compiled KiCad protobuf wire types,
  descriptor reflection, verified command catalog, and strict protobuf JSON
  codecs. No I/O, subprocesses, MCP, or async runtime dependencies.
- **L2 client (`kicad-ipc-client`).** Synchronous no-retry IPC client, private
  headless server lifecycle, typed and dynamic command wrappers, and
  nanometre-exact geometry helpers. No MCP, CLI, or async runtime dependencies.
- **L3 MCP server (`kicad-mcp`).** Local stdio MCP server library and CLI binary
  combining KiCad IPC tools and native PCB geometry auditing.

### Manifests

- Inherit `[workspace.package]` fields in every member (`license` may be
  overridden only when a crate bundles upstream-licensed sources, as in
  `kicad-ipc-proto`), add a one-line `description`, and end with `[lints]`
  containing `workspace = true`.
- Define dependency versions and shared features in `[workspace.dependencies]`.
  Members use `{ workspace = true }` and add only target- or member-specific
  features. Sort each dependency group alphabetically, preserving groups
  separated by blank lines or comment headers.
- Remove unused dependencies after checking target-specific code, macros,
  generated code, and feature activation.
- Update `wrappers` and `licenses.exceptions` in [deny.toml](deny.toml) when
  adding a crate or permitted dependency edge.

## Design and public API

- Before adding a mechanism, identify who encounters the problem in production,
  what they lose, and the cost on the successful path. Choose the simplest
  design that preserves the guarantee.
- Prefer types that make invalid states unrepresentable and atomic operations
  that avoid recovery protocols.
- Add capabilities, abstractions, configuration, and feature flags with their
  first consumer. Omit placeholders and reserved variants. Use `()` when success
  carries no information.
- Choose the narrowest visibility that works (`pub(super)`, `pub(in path)`,
  `pub(crate)`, `pub`), and re-export the primary public API and top-level
  errors from `lib.rs`.
- For MCP tools, set accurate `ToolAnnotations`, keep parameter schemas compact,
  and derive `#[serde(deny_unknown_fields)]` on request structs.

## Code organization

- Organize by feature. Keep each trait beside its context, decisions, results,
  and errors. Never use the names `traits`, `types`, or `utils`.
- Use Rust 2018-style module files (`subsystem.rs` with private submodules under
  `subsystem/`) instead of `mod.rs` (enforced by `clippy::mod_module_files`),
  and re-export a flat API from the subsystem root.
- Name each file after its single concept. Review files over 1000 lines and
  modules approaching 5000 lines for splits along responsibility boundaries.
- Put the entry point first, preceded by its input and output types except local
  errors. Follow with private helpers in call order. Give subsystem contract
  errors their own files and put file-local errors last.
- Order enum variants by lifecycle or evaluation order. Keep corresponding
  variants in the same order across mirrored enums.
- Change generated code through its source definitions or generator. Never edit
  the output by hand.

## Documentation

- Write code, identifiers, comments, documentation, commit messages, and CI
  output in clear English.
- Open each `lib.rs`, `main.rs`, and subsystem root file with a `//!` overview;
  crate roots also state what the crate excludes.
- Describe current behavior and leave history to Git. Keep milestone, plan, and
  review-round labels out of permanent modules, files, and identifiers. Reserve
  `TODO:` for specific unfinished work and remove it when the work lands.
- Comment on non-obvious contracts, constraints, and trade-offs. Default to one
  sentence and add another only when it conveys a distinct fact.
- Document public API contracts with `///`. Keep each contract self-contained,
  including what the item means, when it applies, and what callers can rely on.
  A module's `//!` serves as its contract.
- Document fields and variants only for non-obvious identity, absence, units, or
  invariants. State invariants on the type that protects them and link related
  items with intra-doc links.
- Document implementor obligations, including how to drive accepted futures,
  what to honor while waiting, and the consequences of failing to do so. For
  framework callbacks, explain invocation order and each outcome. For default
  methods, explain the default and what overriding it changes.
- Document which failures an error type excludes. For degraded input or data
  loss, explain what callers receive and what they must do next.

## Correctness and error handling

- **Non-test code never panics.** Library crates return typed `thiserror`
  errors; `kicad-mcp` reports startup and tool failures through `Result`.
- **Fail closed.** Deny raw-IPC operations unless explicitly enabled, enforce
  `--read-only` when set, and reject unknown inputs, unverified dynamic
  commands, invalid coordinates, and unsupported KiCad versions.
- Represent anything a caller may branch on as a variant or structured field.
  Reserve free-form strings for diagnostics.
- Fix lint violations and delete dead code. Scope unavoidable exceptions
  narrowly with `#[expect(..., reason = "…")]`. Reserve
  `#![allow(..., reason = "…")]` for generated code and integration-test crate
  roots that need exemptions for helpers.

## Testing

- Test behavior changes in the layer responsible for them. For a bug fix, add or
  identify a regression test that fails before the fix and passes afterwards.
- Name tests as sentences describing the guarantee and test suites after the
  behavior they cover. Order unit and serialization tests by declaration order
  and behavior tests by lifecycle.
- Keep unit tests inline in `#[cfg(test)] mod tests`, standalone integration
  suites in `tests/<suite>.rs`, and multi-file suites in
  `tests/<suite>/main.rs`. Use a standalone `#[cfg(test)]` for Clippy's test
  exemptions (see [clippy.toml](clippy.toml)), with each `expect` stating its
  assumption.
- Keep tests deterministic, parallel-safe, and portable across platforms: derive
  temporary paths and test endpoints from fresh per-test names, and synchronize
  through explicit signals instead of sleeping.

## Git and commit messages

- Keep one logical change per commit. Follow Conventional Commits
  (`type(scope): description`). Use a lowercase imperative description and
  explain why in the body.
- Scope to the crate short name (without `kicad-` or `kicad-ipc-`) or a
  workspace area such as `ci`, `deps`, or `workspace`.
- Flag breaking changes with `!` after the type or scope, a `BREAKING CHANGE:`
  footer, or both. Breaking changes are acceptable while the workspace is
  pre-1.0.
