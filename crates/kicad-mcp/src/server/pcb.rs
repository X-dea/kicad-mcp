//! PCB MCP tool parameters and handlers.

use rmcp::{handler::server::wrapper::Parameters, model::CallToolResult, tool, tool_router};
use schemars::JsonSchema;
use serde::Deserialize;

use super::{HandleParams, KicadMcpServer, ReferenceFilterParams};
use crate::{
    default_true,
    pcb::{
        BoardDesignRulesUpdateRequest, BoardOutlineRequest, BoardSyncRequest, BoardTextSpec,
        DiffPairRequest, FlipDirection, FootprintMoveSpec, GeometryAuditRequest,
        KeepoutZoneRequest, PcbDrcRequest, PcbExportRequest, PlaceFootprintSpec, TrackSpec,
        ViaSpec, ZoneRequest,
    },
};

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct SetLayersParams {
    /// Active PCB handle.
    handle: String,
    /// Copper layer count (even integer `2..=32`).
    copper_layers: u32,
    /// Full replacement list of enabled non-copper layers (replaces entire set
    /// and permanently deletes items on omitted layers; omit to preserve
    /// existing layers).
    non_copper_layers: Option<Vec<String>>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct PlaceFootprintsParams {
    /// Active PCB handle.
    handle: String,
    /// Footprints to place atomically (rolled back on error).
    footprints: Vec<PlaceFootprintSpec>,
    /// Include transformed board pad coordinates (default `true`).
    #[serde(default = "default_true")]
    include_pads: bool,
    /// Return raw protobuf JSON (default `false`).
    #[serde(default)]
    verbose: bool,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct MoveFootprintsParams {
    /// Active PCB handle.
    handle: String,
    /// Footprint move/rotation/silkscreen updates.
    moves: Vec<FootprintMoveSpec>,
    /// Include transformed board pad coordinates (default `true`).
    #[serde(default = "default_true")]
    include_pads: bool,
    /// Return raw protobuf JSON (default `false`).
    #[serde(default)]
    verbose: bool,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct FlipItemsParams {
    /// Active PCB handle.
    handle: String,
    /// Board item UUIDs to flip.
    ids: Vec<String>,
    /// Mirror axis: `left_right` or `top_bottom` (default `left_right`).
    #[serde(default)]
    direction: FlipDirection,
    /// Include transformed pad coordinates for footprints (default `true`).
    #[serde(default = "default_true")]
    include_pads: bool,
    /// Return raw protobuf JSON (default `false`).
    #[serde(default)]
    verbose: bool,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct AddTracksParams {
    /// Active PCB handle.
    handle: String,
    /// Track segments or polylines to create atomically.
    tracks: Vec<TrackSpec>,
    /// Return raw protobuf JSON (default `false`).
    #[serde(default)]
    verbose: bool,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct AddViasParams {
    /// Active PCB handle.
    handle: String,
    /// Through-hole vias to create atomically.
    vias: Vec<ViaSpec>,
    /// Return raw protobuf JSON (default `false`).
    #[serde(default)]
    verbose: bool,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct AddBoardTextsParams {
    /// Active PCB handle.
    handle: String,
    /// Text items to place atomically.
    texts: Vec<BoardTextSpec>,
    /// Return raw protobuf JSON (default `false`).
    #[serde(default)]
    verbose: bool,
}

#[tool_router(router = pcb_tools, vis = "pub(super)")]
impl KicadMcpServer {
    #[tool(
        description = "Read PCB summary: copper/enabled layers, `board_bounds_mm`, footprints, net names/count, and track/via/zone counts.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn pcb_summary(&self, Parameters(p): Parameters<HandleParams>) -> CallToolResult {
        self.run(move |s| s.pcb_summary(&p.handle)).await
    }

    #[tool(
        description = "Read PCB footprint pad numbers, net names, and board coordinates in mm (optional reference filter).",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn pcb_pads(&self, Parameters(p): Parameters<ReferenceFilterParams>) -> CallToolResult {
        self.run(move |s| s.pcb_pads(&p.handle, p.reference.as_deref()))
            .await
    }

    #[tool(
        description = "Read PCB DRC constraints, layers, stackup, project netclasses, and assignments. Persistent per-net rules (including those written via `net_class_assignments`) appear in `net_class_patterns`; direct `net_class_assignments` can be rebuilt by KiCad from the schematic.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn pcb_design_rules(&self, Parameters(p): Parameters<HandleParams>) -> CallToolResult {
        self.run(move |s| s.pcb_design_rules(&p.handle)).await
    }

    #[tool(
        description = "Update PCB DRC minimum constraints, netclasses, and net assignments. Prefer `net_class_assignments` for single nets (defaults to persistent escaped patterns and auto-resolves bare names like `DP` to `/DP` on the board); use `net_class_patterns` for wildcard/regex rules. Explicit `mode: \"direct\"` supports multiple classes but schematic checks can replace them. Requires --allow-writes.",
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            open_world_hint = false
        )
    )]
    async fn pcb_set_design_rules(
        &self,
        Parameters(p): Parameters<BoardDesignRulesUpdateRequest>,
    ) -> CallToolResult {
        self.run(move |s| s.pcb_set_design_rules(p)).await
    }

    #[tool(
        description = "Configure PCB copper layer count (even `2..=32`) and optionally replace all enabled non-copper layers. Disabling any layer permanently deletes items on removed layers; omit `non_copper_layers` to preserve them. Requires --allow-writes.",
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            open_world_hint = false
        )
    )]
    async fn pcb_set_layers(&self, Parameters(p): Parameters<SetLayersParams>) -> CallToolResult {
        self.run(move |s| {
            s.pcb_set_layers(&p.handle, p.copper_layers, p.non_copper_layers.as_deref())
        })
        .await
    }

    #[tool(
        description = "Forward-annotate the PCB directly from an open schematic in the same project (no `.net` file required; preserves extra board footprints unless `delete_extra_footprints: true`). Requires --allow-writes.",
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            open_world_hint = false
        )
    )]
    async fn pcb_update_from_sch(
        &self,
        Parameters(p): Parameters<BoardSyncRequest>,
    ) -> CallToolResult {
        self.run(move |s| s.pcb_update_from_sch(p)).await
    }

    #[tool(
        description = "Batch-place one or more library footprints onto BL_F_Cu or BL_B_Cu atomically (rolls back on error), with optional reference, value, and attributes (e.g. `not_in_schematic`). Returns summaries with transformed pads. Requires --allow-writes.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            open_world_hint = false
        )
    )]
    async fn pcb_place_footprints(
        &self,
        Parameters(p): Parameters<PlaceFootprintsParams>,
    ) -> CallToolResult {
        self.run(move |s| {
            s.pcb_place_footprints(&p.handle, &p.footprints, p.include_pads, p.verbose)
        })
        .await
    }

    #[tool(
        description = "Batch move, rotate (transforming child pads/shapes/fields), update attributes (e.g. `not_in_schematic`, `do_not_populate`), or adjust Reference/Value silkscreen position and visibility. Requires --allow-writes.",
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            open_world_hint = false
        )
    )]
    async fn pcb_move_footprints(
        &self,
        Parameters(p): Parameters<MoveFootprintsParams>,
    ) -> CallToolResult {
        self.run(move |s| s.pcb_move_footprints(&p.handle, &p.moves, p.include_pads, p.verbose))
            .await
    }

    #[tool(
        description = "Flip board items (e.g. footprints) to the opposite side via KiCad FlipItems. Requires --allow-writes.",
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            open_world_hint = false
        )
    )]
    async fn pcb_flip_items(&self, Parameters(p): Parameters<FlipItemsParams>) -> CallToolResult {
        self.run(move |s| {
            s.pcb_flip_items(&p.handle, &p.ids, p.direction, p.include_pads, p.verbose)
        })
        .await
    }

    #[tool(
        description = "Route copper track segments or polylines (`points_mm` with optional 45° `miter_mm`) atomically. Requires --allow-writes.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            open_world_hint = false
        )
    )]
    async fn pcb_add_tracks(&self, Parameters(p): Parameters<AddTracksParams>) -> CallToolResult {
        self.run(move |s| s.pcb_add_tracks(&p.handle, &p.tracks, p.verbose))
            .await
    }

    #[tool(
        description = "Route an edge-coupled differential pair along centerline waypoints (optional 45° `miter_mm`) with optional 45° octilinear pad fan-in/fan-out, reporting lengths and skew. Requires --allow-writes.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            open_world_hint = false
        )
    )]
    async fn pcb_add_diff_pair(
        &self,
        Parameters(p): Parameters<DiffPairRequest>,
    ) -> CallToolResult {
        self.run(move |s| s.pcb_add_diff_pair(p)).await
    }

    #[tool(
        description = "Place through-hole copper vias atomically on the PCB. Requires --allow-writes.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            open_world_hint = false
        )
    )]
    async fn pcb_add_vias(&self, Parameters(p): Parameters<AddViasParams>) -> CallToolResult {
        self.run(move |s| s.pcb_add_vias(&p.handle, &p.vias, p.verbose))
            .await
    }

    #[tool(
        description = "Add a copper pour zone (rectangle, polygon, or omit geometry to pour over the full board bounding box; KiCad clips filled copper to Edge.Cuts) with thermal relief and optional refill. Requires --allow-writes.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            open_world_hint = false
        )
    )]
    async fn pcb_add_zone(&self, Parameters(p): Parameters<ZoneRequest>) -> CallToolResult {
        self.run(move |s| s.pcb_add_zone(p)).await
    }

    #[tool(
        description = "Add a native KiCad rule-area / keepout zone (`ZT_RULE_AREA`, rectangle or polygon) on specified copper layers (or all enabled copper layers when `layers` is omitted) to block copper pours, vias, tracks, pads, or footprints (e.g. RF antenna keepouts). Refills copper zones by default. Requires --allow-writes.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            open_world_hint = false
        )
    )]
    async fn pcb_add_keepout(
        &self,
        Parameters(p): Parameters<KeepoutZoneRequest>,
    ) -> CallToolResult {
        self.run(move |s| s.pcb_add_keepout(p)).await
    }

    #[tool(
        description = "Refill all copper pour zones on the PCB and wait for completion. Requires --allow-writes.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn pcb_refill_zones(&self, Parameters(p): Parameters<HandleParams>) -> CallToolResult {
        self.run(move |s| s.pcb_refill_zones(&p.handle)).await
    }

    #[tool(
        description = "Add a rectangular (optional `corner_radius_mm`) or polygonal board outline on BL_Edge_Cuts. Requires --allow-writes.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            open_world_hint = false
        )
    )]
    async fn pcb_add_board_outline(
        &self,
        Parameters(p): Parameters<BoardOutlineRequest>,
    ) -> CallToolResult {
        self.run(move |s| s.pcb_add_board_outline(p)).await
    }

    #[tool(
        description = "Add one or more silkscreen, fab, or copper text labels atomically on the PCB. Requires --allow-writes.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            open_world_hint = false
        )
    )]
    async fn pcb_add_texts(
        &self,
        Parameters(p): Parameters<AddBoardTextsParams>,
    ) -> CallToolResult {
        self.run(move |s| s.pcb_add_texts(&p.handle, &p.texts, p.verbose))
            .await
    }

    #[tool(
        description = "Run KiCad DRC on the live PCB, including board and footprint rule areas. Resolves endpoints on unconnected items. Pass `unconnected_only: true` (and optional `net`) for focused ratsnest checks while routing.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn pcb_drc(&self, Parameters(p): Parameters<PcbDrcRequest>) -> CallToolResult {
        self.run(move |s| s.pcb_drc(p)).await
    }

    #[tool(
        description = "Check routing geometry, circular keepouts, mounting hole clearances, forbidden trace layers, reference-plane continuity and optional silkscreen coverage, orientation and overlaps. Use pcb_drc for board and footprint rule areas.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn pcb_audit_geometry(
        &self,
        Parameters(p): Parameters<GeometryAuditRequest>,
    ) -> CallToolResult {
        self.run(move |s| s.pcb_audit_geometry(p)).await
    }

    #[tool(
        description = "Export PCB artifacts relative to the project directory (not server cwd): svg/png (file; 2D plot, optional `dpi` and `side` where `top`/`bottom`/`all` include all copper layers and `top_only`/`bottom_only` plot single-side copper, or explicit `layers`), render_top/render_bottom (file; 3D PNG), gerbers/drill (dir), position (CSV file), or step (file). Save first with `save_document` in headless mode. Requires --allow-writes.",
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            open_world_hint = false
        )
    )]
    async fn pcb_export(&self, Parameters(p): Parameters<PcbExportRequest>) -> CallToolResult {
        self.run(move |s| s.pcb_export(p)).await
    }
}
