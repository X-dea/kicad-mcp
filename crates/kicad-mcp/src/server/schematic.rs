//! Schematic MCP tool parameters and handlers.

use rmcp::{handler::server::wrapper::Parameters, model::CallToolResult, tool, tool_router};
use schemars::JsonSchema;
use serde::Deserialize;

use super::{HandleParams, KicadMcpServer, ReferenceFilterParams};
use crate::{
    PointMm, default_true,
    schematic::{
        LabelSpec, PinRemapRequest, PlaceSymbolSpec, SchematicExportRequest, SchematicSyncRequest,
        SchematicTextSpec, SymbolMoveSpec, WireSegmentSpec,
    },
};

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct SelectSheetParams {
    /// Active schematic handle.
    handle: String,
    /// Sheet path (e.g. `"/"`, `"/Power"`) or sheet UUID from `sch_summary`.
    #[serde(default = "default_root_sheet")]
    sheet_path: String,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct NetlistParams {
    /// Active schematic handle.
    handle: String,
    /// Include raw protobuf `SheetPath` UUIDs and connected `items` UUIDs
    /// (default `false`).
    #[serde(default)]
    verbose: bool,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct PlaceSymbolsParams {
    /// Active schematic handle.
    handle: String,
    /// Symbols to place atomically (rolled back on error).
    symbols: Vec<PlaceSymbolSpec>,
    /// Include transformed pin coordinates (default `true`).
    #[serde(default = "default_true")]
    include_pins: bool,
    /// Return raw protobuf JSON (default `false`).
    #[serde(default)]
    verbose: bool,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct MoveSymbolsParams {
    /// Active schematic handle.
    handle: String,
    /// Symbol move/transform/field updates.
    moves: Vec<SymbolMoveSpec>,
    /// Include transformed pin coordinates (default `true`).
    #[serde(default = "default_true")]
    include_pins: bool,
    /// Return raw protobuf JSON (default `false`).
    #[serde(default)]
    verbose: bool,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct AddWiresParams {
    /// Active schematic handle.
    handle: String,
    /// Wire segments or polylines to create atomically.
    wires: Vec<WireSegmentSpec>,
    /// Return raw protobuf JSON (default `false`).
    #[serde(default)]
    verbose: bool,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct AddLabelsParams {
    /// Active schematic handle.
    handle: String,
    /// Net labels to create atomically.
    labels: Vec<LabelSpec>,
    /// Return raw protobuf JSON (default `false`).
    #[serde(default)]
    verbose: bool,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct AddMarkersParams {
    /// Active schematic handle.
    handle: String,
    /// Wire junction dot coordinates in mm.
    #[serde(default)]
    junctions: Vec<PointMm>,
    /// No-connect (`X`) marker coordinates in mm.
    #[serde(default)]
    no_connects: Vec<PointMm>,
    /// Return raw protobuf JSON (default `false`).
    #[serde(default)]
    verbose: bool,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct AddSchematicTextsParams {
    /// Active schematic handle.
    handle: String,
    /// Free text annotations to place atomically.
    texts: Vec<SchematicTextSpec>,
    /// Return raw protobuf JSON (default `false`).
    #[serde(default)]
    verbose: bool,
}

#[tool_router(router = schematic_tools, vis = "pub(super)")]
impl KicadMcpServer {
    #[tool(
        description = "Read schematic summary: sheet hierarchy (paths + UUIDs), placed symbols, wire/label/marker counts, and net names.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn sch_summary(&self, Parameters(p): Parameters<HandleParams>) -> CallToolResult {
        self.run(move |s| s.sch_summary(&p.handle)).await
    }

    #[tool(
        description = "Create a lightweight session handle scoped to a specific schematic sheet (accepts a path like \"/\" or a sheet UUID from `sch_summary`). Shares the underlying schematic with its parent handle and does not need to be closed separately (`close_document` on a sheet handle only releases the view).",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn sch_select_sheet(
        &self,
        Parameters(p): Parameters<SelectSheetParams>,
    ) -> CallToolResult {
        self.run(move |s| s.sch_select_sheet(&p.handle, &p.sheet_path))
            .await
    }

    #[tool(
        description = "Read placed schematic symbol pins with exact transformed sheet mm coordinates, electrical types, and orientations.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn sch_pins(&self, Parameters(p): Parameters<ReferenceFilterParams>) -> CallToolResult {
        self.run(move |s| s.sch_pins(&p.handle, p.reference.as_deref()))
            .await
    }

    #[tool(
        description = "Read schematic nets with sheet paths and distinct reference.pin names (e.g. R1.2) per sheet in sheets[].pins. Pass verbose: true for raw SheetPath and all connected item UUIDs.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn sch_netlist(&self, Parameters(p): Parameters<NetlistParams>) -> CallToolResult {
        self.run(move |s| s.sch_netlist(&p.handle, p.verbose)).await
    }

    #[tool(
        description = "Batch-place one or more library symbols atomically (prefer 1.27 mm grid), with optional fields/orientation/mirroring. Returns summaries with exact pin coords. Requires --allow-writes.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            open_world_hint = false
        )
    )]
    async fn sch_place_symbols(
        &self,
        Parameters(p): Parameters<PlaceSymbolsParams>,
    ) -> CallToolResult {
        self.run(move |s| s.sch_place_symbols(&p.handle, &p.symbols, p.include_pins, p.verbose))
            .await
    }

    #[tool(
        description = "Batch move, rotate (0/90/180/270), mirror, or update fields and Reference/Value positions/angles/visibility on placed symbols. Requires --allow-writes.",
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            open_world_hint = false
        )
    )]
    async fn sch_move_symbols(
        &self,
        Parameters(p): Parameters<MoveSymbolsParams>,
    ) -> CallToolResult {
        self.run(move |s| s.sch_move_symbols(&p.handle, &p.moves, p.include_pins, p.verbose))
            .await
    }

    #[tool(
        description = "Remap pin numbers, names, and optional electrical types on a placed symbol instance. Requires --allow-writes.",
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            open_world_hint = false
        )
    )]
    async fn sch_remap_symbol_pins(
        &self,
        Parameters(p): Parameters<PinRemapRequest>,
    ) -> CallToolResult {
        self.run(move |s| s.sch_remap_symbol_pins(p)).await
    }

    #[tool(
        description = "Add electrical wire segments or polylines (`points_mm`) atomically; endpoints must match pin coordinates. Requires --allow-writes.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            open_world_hint = false
        )
    )]
    async fn sch_add_wires(&self, Parameters(p): Parameters<AddWiresParams>) -> CallToolResult {
        self.run(move |s| s.sch_add_wires(&p.handle, &p.wires, p.verbose))
            .await
    }

    #[tool(
        description = "Add local, global, or hierarchical net labels atomically. Requires --allow-writes.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            open_world_hint = false
        )
    )]
    async fn sch_add_labels(&self, Parameters(p): Parameters<AddLabelsParams>) -> CallToolResult {
        self.run(move |s| s.sch_add_labels(&p.handle, &p.labels, p.verbose))
            .await
    }

    #[tool(
        description = "Add wire junction dots and/or no-connect (X) markers atomically. Requires --allow-writes.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            open_world_hint = false
        )
    )]
    async fn sch_add_markers(&self, Parameters(p): Parameters<AddMarkersParams>) -> CallToolResult {
        self.run(move |s| s.sch_add_markers(&p.handle, &p.junctions, &p.no_connects, p.verbose))
            .await
    }

    #[tool(
        description = "Add free text annotations or headings onto the schematic sheet atomically. Requires --allow-writes.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            open_world_hint = false
        )
    )]
    async fn sch_add_texts(
        &self,
        Parameters(p): Parameters<AddSchematicTextsParams>,
    ) -> CallToolResult {
        self.run(move |s| s.sch_add_texts(&p.handle, &p.texts, p.verbose))
            .await
    }

    #[tool(
        description = "Run live in-memory schematic ERC via KiCad IPC and return structured violation/error/warning details.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn sch_erc(&self, Parameters(p): Parameters<HandleParams>) -> CallToolResult {
        self.run(move |s| s.sch_erc(&p.handle)).await
    }

    #[tool(
        description = "Back-annotate the schematic from an open PCB in the same project (footprints, values, nets, references, unit/pin swaps). Requires --allow-writes.",
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            open_world_hint = false
        )
    )]
    async fn sch_update_from_pcb(
        &self,
        Parameters(p): Parameters<SchematicSyncRequest>,
    ) -> CallToolResult {
        self.run(move |s| s.sch_update_from_pcb(p)).await
    }

    #[tool(
        description = "Export schematic relative to the project directory (not server cwd): svg (dir, all sheets), png (`.png` file = active sheet, otherwise dir = all sheets; optional `dpi`), pdf (file), bom (CSV file; optional `exclude_dnp`/`group_symbols`/`bom_preset`), netlist_xml (file), or netlist_sexpr (file). Save first with `save_document` for headless svg/png/pdf/bom. Requires --allow-writes.",
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            open_world_hint = false
        )
    )]
    async fn sch_export(
        &self,
        Parameters(p): Parameters<SchematicExportRequest>,
    ) -> CallToolResult {
        self.run(move |s| s.sch_export(p)).await
    }
}

fn default_root_sheet() -> String {
    "/".to_owned()
}
