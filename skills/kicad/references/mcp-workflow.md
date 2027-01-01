# KiCad MCP workflow

## Documents and libraries

- **Attach:** match the user's open design in `list_documents`. Close GUI
  documents only with explicit user authorization.
- **Headless:** reuse the matching handle or open the absolute path. Before
  switching projects, resolve pending edits and close the current project's root
  documents.
- For repeated sheets, select the full `sch_summary.sheets[].path` (e.g.
  `/Channel2/Power`) and verify the returned path. A leaf UUID can match
  multiple instances and selects the first.
- Open the project before `library_search` so local tables are in scope.
  `libraries_loaded` records completion, not success for every library; inspect
  `load_libraries` failures when expected parts are missing.

## Editing existing items

- Resolve ambiguous references by unit or UUID. Compute relative moves from
  current positions and use the dedicated move or flip tools.
- Moving, rotating, or flipping a part does not reroute its connections. Re-read
  transformed pins or pads, including pad layers after a flip, and reconnect
  affected wires or tracks to preserve the intended nets.
- `update_items` replaces whole items. Start from fresh `get_items` payloads and
  preserve unrelated fields and raw units (`x_nm` is in nanometres).

## Write recovery

Retry only edits confirmed missing. Do not use `revert_document` to undo a
single operation. After a headless restart, reopen the project and sheet with
new handles and compare against the last confirmed save.

- **Update or delete:** read back every target and affected setting. Later batch
  entries can succeed after an earlier failure.
- **Create:** if UUIDs are missing, compare against the baseline by reference,
  net, layer, and geometry. Counts alone cannot identify new items.
- **Zone or keepout:** if only the refill failed, retry `pcb_refill_zones`
  alone.

## Schematic capture and ERC

Match symbol pins to footprint pads using the datasheet's viewing direction.
Check reserved pins, boot strap levels under load, and possible backfeed from
USB or a programmer.

1. Plan inside the target sheet's `sch_summary.sheets[].page` bounds (clear of
   the title block) and leave room for fields (`ref_pos_mm`/`val_pos_mm`) and
   labels. Multi-unit symbols can share a reference in one batch when their
   units differ.
2. Wire from transformed pin coordinates from placement or `sch_pins`
   (`SPO_LEFT`/`SPO_RIGHT` point into the body, so `SPO_LEFT` pins exit right).
   Anchor stub local labels at the exact wire tip to avoid
   `ERCET_UNCONNECTED_WIRE_ENDPOINT`; point text back along the stub for
   readability. After pin remapping, verify numbers against the physical
   package.
3. Compare `sch_netlist` pin membership by sheet instance with the intended
   circuit. A clean ERC cannot detect a valid connection to the wrong net.
4. Trace `sch_erc` findings to the actual source or load. Never put a no-connect
   (`X`) on stacked pins sharing one coordinate (`ERCET_NOCONNECT_CONNECTED`).
   Use `PWR_FLAG` only for verified sources ERC cannot infer, such as a passive
   supply connector.

## Board setup

- Check the existing outline, mounting holes, connector orientation and access,
  height limits, and antenna keepouts against mechanical and module drawings.
- Inspect items on layers proposed for removal. After adding layers, recheck
  all-copper keepouts: they may not cover the new layers.
- Mark board-only hardware as `not_in_schematic`. Decide BOM and placement-file
  inclusion separately from schematic membership.

## Synchronization

Confirm the source of truth and match both handles to the same project. Preview
with `dry_run: true` (requires write access). Check the report for unrelated
changes, removals, and warnings. Apply only the reviewed scope; preview again if
either document or the options change.

- **Schematic to board:** compare `pcb_pads` against `sch_netlist` before
  routing.
- **Board to schematic:** disable unrelated updates. Neither reference mode
  skips reconciliation. If the preview changes unintended links or references,
  stop. After applying, recheck references, pin membership, and ERC.

## Netclasses

Assign classes using actual net paths from `pcb_summary.nets` after sync. On an
empty board, a persistent assignment to `DP` creates `^DP$`, which will not
match `/DP` after import. Verify the resulting patterns in `pcb_design_rules`
after sync, renaming, or hierarchy changes.

## Exports

Attach-mode exports use the live document. Headless exports reopen the saved
design and require a confirmed clean file. **Headless schematic netlist exports
automatically save the schematic first.** If saving is outside scope, use
`sch_netlist` for inspection or ask before exporting a netlist file.

Use a fresh directory per revision, with separate Gerber and drill directories.
Check warnings and build the delivery from `output_files`, not a directory
listing that may include stale files. Verify layer and drill coverage and
reconcile BOM and position references with the assembly variant and DNP plan.
