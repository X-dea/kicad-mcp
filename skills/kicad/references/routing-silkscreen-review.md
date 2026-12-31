# Routing, silkscreen, and visual review

## Stackup and current paths

- Compare `pcb_design_rules` with the fabricator's stackup and limits. Flag
  missing inputs before choosing trace widths, gaps, and clearances.
- Size the full current path, including connector contacts, thermal spokes, and
  via arrays. Place bypass components to keep switching loops short.
- Identify the adjacent reference plane for each critical route and plan the
  return path at each layer transition.

## Routing and connectivity

- Route from `pcb_pads` and returned via centers. Specify widths, gaps, and via
  sizes explicitly; tool defaults do not follow the active netclass.
- Prefer direct pad-to-via exits and shared trunks over short zigzags and
  branches that split and rejoin. Preserve intentional length tuning and
  current-sharing paths.
- When simplifying routes, preserve pad and via connections and branch
  junctions. Compare unconnected endpoints on affected nets before and after
  cleanup, not just the counts.
- `miter_mm` sets the cutback, but the audit measures the resulting diagonal.
  Short segments can limit the cutback. If a differential pair's inner segment
  collapses, give the turn more room.
- For `pcb_add_diff_pair`, supply both pad centers at each end that needs a
  breakout. Reported lengths and skew cover only the new segments. Include
  existing routing and vias when checking end-to-end length matching.
- After deferred fills, run `pcb_refill_zones` before checking connectivity. Use
  ratsnest checks to guide routing and full DRC to verify clearances.

## Interpreting the geometry audit

- **Return paths.** A continuous pour on the wrong net can pass. Verify the
  filled zone's net and inspect layer transitions and gaps near estimated
  antipads. The audit does not establish impedance.
- **Hardware.** For offset holes or nonstandard footprints, center clearance
  circles on the actual holes. Check pads, pours, and hardware separately.
- **Redundant tracks.** The `item_id` in `redundant_same_net_loop` identifies an
  edge in the loop, not necessarily the segment to remove.
- **Silkscreen.** Overlap checks use bounding boxes. Compare reported items with
  the plotted artwork and KiCad DRC markers.

## Silkscreen placement

- Only real `Reference` fields count toward coverage. In dense groups, move them
  into a nearby legend preserving row and column order.
- Keep placement, routing, and label alignment consistent across repeated
  channels. In shared legends, make each reference's channel and component
  clear.
- Board-only, BOM-excluded, and DNP parts are exempt from reference visibility,
  but visible references still undergo enabled orientation and overlap checks.
- Place one text item per header pin, aligned to its `pcb_pads` center along the
  row or column. Avoid space-padded strings. Verify numbering from the mating
  side.

## Text persistence

KiCad 11.0.0-rc1 can lose PCB text rotations on save. A horizontal audit cannot
distinguish 180° from 0°. After saving in headless mode, close and reopen the
clean board. Compare saved angles with intended angles by UUID: use
`pcb_summary` for Reference and Value, and `get_items` for board text. In attach
mode or read-only reviews, use existing views of the saved revision and note any
unverified orientation.

## Visual review

Inspect the relevant views at full-board and detail scale. When generating
[exports](./mcp-workflow.md#exports), use a separate destination for each view.

- **Schematic:** match sheets against `sch_summary.sheets`; check junctions,
  symbol and label overlaps, and frame clipping.
- **Outer faces:** check pad exits, header alignment, polarity, and back text.
  Explicit layer plots are unmirrored, unlike bottom-side presets.
- **Copper:** follow transitions across layers. Inspect individual planes for
  splits, voids, narrow necks, and keepout coverage.
- **Assembly:** check model orientation, connector access, and overhangs. Use
  dimensioned drawings for height and clearance limits.
