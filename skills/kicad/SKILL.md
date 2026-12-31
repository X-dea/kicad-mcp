---
name: kicad
description: >-
  Use kicad-mcp to create, edit, review, or export KiCad 11+ schematics
  (.kicad_sch) and boards (.kicad_pcb). Covers ERC and DRC diagnosis, schematic
  and PCB synchronization, routing, stackup and silkscreen audits, visual
  inspection, fabrication readiness, and manufacturing files.
---

# KiCad design and verification

## Choose the workflow

Confirm the
[project, document, and sheet](./references/mcp-workflow.md#documents-and-libraries)
for the session mode reported by `status`. `writes_enabled` indicates server
capability, not user authorization. Never use direct file edits or `raw_ipc` to
bypass server restrictions or the user's scope.

- **Review or diagnose.** Use live checks and existing artifacts. Leave edits,
  saves, refills, sync previews, and new exports out of a read-only review. For
  layout or visual issues, use the
  [routing and silkscreen guide](./references/routing-silkscreen-review.md).
- **Edit or sync.** Follow [incremental edits](#incremental-edits).
- **Create.** Follow the relevant [design steps](#design-sequence).
- **Export.** Deliver the requested
  [artifacts](./references/mcp-workflow.md#exports) from the intended revision.
  Export success does not establish readiness.
- **Assess fabrication readiness or prepare a release.** Use the
  [release checklist](./references/release-checklist.md).

## Incremental edits

1. Capture the affected items, connections, settings, and relevant ERC, DRC, or
   geometry findings. For additions, note any existing matches.
2. [Edit the targets](./references/mcp-workflow.md#editing-existing-items) or
   [synchronize](./references/mcp-workflow.md#synchronization). After a failed
   or timed-out write,
   [reconcile state](./references/mcp-workflow.md#write-recovery) before
   continuing.
3. Refill affected zones after copper, keepout, or rule changes. Repeat the
   baseline checks and compare findings by item, net, and location.
4. Save the requested edits. Ask first if saving would also persist unrelated
   changes. When text orientation matters, verify
   [saved PCB text](./references/routing-silkscreen-review.md#text-persistence).

## Design sequence

1. Confirm electrical, mechanical, and fabrication requirements.
2. [Capture and verify the schematic](./references/mcp-workflow.md#schematic-capture-and-erc),
   then save it before PCB work.
3. [Set up the board](./references/mcp-workflow.md#board-setup) and
   [sync from the schematic](./references/mcp-workflow.md#synchronization).
   Resolve missing nets before assigning
   [netclasses](./references/mcp-workflow.md#netclasses).
4. Plan the stackup and current paths before placement. Then
   [route and label the board](./references/routing-silkscreen-review.md),
   verify connectivity and clearances with filled zones, and save.

## Handoff

Identify the revision, save state, and delivered paths. Summarize changes, new
versus existing findings, and anything left unverified.
