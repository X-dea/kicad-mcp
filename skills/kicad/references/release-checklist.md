# Fabrication readiness

Evaluate one revision of the schematic, board, project rules, and assembly
variant. Check `unsaved_changes` on live ERC and DRC reports before combining
them with [saved artifacts](./mcp-workflow.md#exports).

Mark a gate **failed** for a known blocker, **incomplete** if required evidence
is missing but no blocker is known, or **passed** when all requirements are met.
Claim readiness only when all three pass. After corrections, repeat affected
checks and flag stale artifacts for regeneration.

## Gate 1: Electrical rules and connectivity

Compare project constraints with the fabricator's limits. Check
`pcb_design_rules.custom_rules_status`: invalid rules block release; unknown
status or missing expected rules leave coverage unverified.

Run `sch_erc`. For full `pcb_drc`, check schematic parity, require fresh zone
fills, and request all track errors. A confirmed stale fill blocks release; a
check that could not run leaves its result unknown.

- Errors, unconnected items, and unintended parity differences block release.
  DRC counts unconnected items and parity separately from `error_count`.
- Assess warnings against the actual electrical, fabrication, and assembly
  requirements. Report the impact of unresolved warnings.
- For both reports, reconcile `ignored_count` and `excluded_count` with project
  records. Suppressed findings are absent from `violations`; unexplained
  exceptions leave coverage unverified.

## Gate 2: Board geometry

Configure `pcb_audit_geometry` for the actual
[stackup](./routing-silkscreen-review.md#stackup-and-current-paths), mechanical
clearances, and assembly plan. Require routing on routed boards. The `passed`
flag reflects the enabled checks, not fabrication readiness.

- [Interpret findings](./routing-silkscreen-review.md#interpreting-the-geometry-audit)
  against project requirements. Treat preferences such as horizontal text,
  chamfer length, or avoiding T-junctions as advisory unless required.
- If reference coverage matters, verify the eligible footprint count against the
  [assembly exemptions](./routing-silkscreen-review.md#silkscreen-placement).
  The audit reports 100% coverage even when no footprints qualify.

## Gate 3: Visual inspection and delivery

Inspect the [views](./routing-silkscreen-review.md#visual-review) needed to
verify this design. Record which views were inspected and which required details
remain unverified. When orientation matters, check
[text persistence](./routing-silkscreen-review.md#text-persistence).

For a release, generate the requested
[manufacturing outputs](./mcp-workflow.md#exports) after inspection passes and
verify them against the reviewed revision.
