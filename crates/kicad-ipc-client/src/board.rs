//! PCB net queries, layer/stackup queries, footprint placement, flipping,
//! zone refilling, and manufacturing export jobs on [`crate::Client`].

use std::{collections::HashMap, time::Duration};

use kicad_ipc_proto as proto;
use prost_types::Any;
use proto::kiapi::{
    board::{
        BoardDesignRules, BoardStackup,
        commands::{
            BoardBoundingBoxMode, BoardBoundingBoxResponse, BoardDesignRulesResponse,
            BoardEnabledLayersResponse, BoardFlipDirection, BoardStackupResponse, FlipItems,
            FlipItemsResponse, GetBoardBoundingBox, GetBoardDesignRules, GetBoardEnabledLayers,
            GetBoardStackup, GetNets, GetPadShapeAsPolygon, NetsResponse,
            PadShapeAsPolygonResponse, PlaceFootprintFromLibrary, SetBoardDesignRules,
            SetBoardEnabledLayers,
        },
        jobs::{
            Board3DFormat, BoardJobPaginationMode, BoardPlotSettings, DrillFormat, DrillOrigin,
            DrillZerosFormat, ExcellonFormatOptions, GerberPrecision, PlotDrillMarks,
            PositionFormat, PositionSide, RenderBackgroundStyle, RenderFormat, RenderQuality,
            RenderSide, RunBoardJobExport3D, RunBoardJobExportDrill, RunBoardJobExportGerbers,
            RunBoardJobExportPng, RunBoardJobExportPosition, RunBoardJobExportRender,
            RunBoardJobExportSvg,
        },
        tasks::{DrcTaskResult, GetDrcTaskResult, StartDrcTask, StartRefillZonesTask},
        types::{BoardLayer, FootprintInstance, Net},
    },
    common::{
        commands::{
            AnnotationMatchMode, ForwardAnnotationResponse, ForwardAnnotationSettings,
            GetNetClassAssignments, GetNetClasses, NetClassAssignmentsResponse, NetClassesResponse,
            PlaceFromLibraryResponse, SetNetClassAssignments, SetNetClasses,
            UpdateBoardFromSchematic,
        },
        project::{NetClass, NetClassAssignment, NetClassPatternAssignment},
        tasks::StartTaskResponse,
        types::{
            Angle, AntialiasingMode, Box2, DocumentSpecifier, Kiid, LibraryIdentifier,
            MapMergeMode, PolygonWithHoles, ProjectSpecifier, RunJobResponse, RunJobSettings,
            Units, Vector2, Vector3D,
        },
    },
};

use crate::{
    Client, Error, Result,
    editor::{ensure_item_status, extract_item_result, indexed_geometry, item_header},
    tasks::{extract_task_token, validate_task_timeout},
};

/// Default PCB layers plotted for 2D visual review (`SVG`/`PNG`) in
/// bottom-to-top painter's order so top copper remains visible above bottom
/// copper pours and opaque solder mask shapes do not obscure pads.
pub const DEFAULT_PCB_PLOT_LAYERS: &[BoardLayer] = &[
    BoardLayer::BlBCu,
    BoardLayer::BlFCu,
    BoardLayer::BlBSilkS,
    BoardLayer::BlFSilkS,
    BoardLayer::BlEdgeCuts,
];

/// Options for [`Client::run_drc`].
#[derive(Debug, Clone, Default)]
pub struct DrcTaskOptions {
    /// Report all track/via clearance violations instead of one per net.
    pub report_all_track_errors: bool,
    /// Test for parity between the PCB and its schematic.
    pub test_schematic_parity: bool,
    /// Fail the DRC task if any copper zone on the board needs refilling.
    pub require_zones_filled: bool,
}

/// Options for [`Client::place_footprint_from_library`].
#[derive(Debug, Clone)]
pub struct PlaceFootprintOptions {
    /// Library nickname and footprint name (e.g.
    /// `Resistor_SMD:R_0603_1608Metric`).
    pub lib_id: LibraryIdentifier,
    /// Target board position in nanometres.
    pub position: Vector2,
    /// Optional orientation angle in degrees.
    pub orientation_deg: Option<f64>,
    /// Copper side (`BL_F_Cu` or `BL_B_Cu`).
    pub layer: BoardLayer,
}

/// Shared board plot settings for SVG, PNG, and Gerber exports.
#[derive(Debug, Clone)]
pub struct BoardPlotConfig {
    /// Layers to plot; defaults to [`DEFAULT_PCB_PLOT_LAYERS`] when empty.
    pub layers: Vec<BoardLayer>,
    /// Mirror plot horizontally (useful for bottom-side 2D review plots so
    /// `B.SilkS` reads forward; defaults to `false`).
    pub mirror: bool,
    /// Drill mark style for 2D plot outputs (defaults to `PDM_NONE` so
    /// manufacturing Gerbers never include drill marks).
    pub drill_marks: PlotDrillMarks,
}

impl Default for BoardPlotConfig {
    fn default() -> Self {
        Self {
            layers: DEFAULT_PCB_PLOT_LAYERS.to_vec(),
            mirror: false,
            drill_marks: PlotDrillMarks::PdmNone,
        }
    }
}

impl BoardPlotConfig {
    fn to_proto(&self) -> BoardPlotSettings {
        let layers = if self.layers.is_empty() {
            DEFAULT_PCB_PLOT_LAYERS.to_vec()
        } else {
            self.layers.clone()
        };
        BoardPlotSettings {
            layers: layers.into_iter().map(|l| l as i32).collect(),
            mirror: self.mirror,
            plot_reference_designators: true,
            plot_footprint_values: true,
            drill_marks: self.drill_marks as i32,
            ..Default::default()
        }
    }
}

/// Configuration for orthographic 3D board render PNG exports.
#[derive(Debug, Clone, Copy)]
pub struct BoardRenderConfig {
    /// Camera side (`RS_TOP`, `RS_BOTTOM`, etc.).
    pub side: RenderSide,
    /// Output image width in pixels (`1..=8192`).
    pub width: i32,
    /// Output image height in pixels (`1..=8192`).
    pub height: i32,
}

impl Client {
    /// Lists all electrical nets defined on `board`.
    pub fn board_nets(
        &mut self,
        board: &DocumentSpecifier,
        netclass_filter: &[String],
    ) -> Result<Vec<Net>> {
        let reply: NetsResponse = self.request(&GetNets {
            board: Some(board.clone()),
            netclass_filter: netclass_filter.to_vec(),
        })?;
        Ok(reply.nets)
    }

    /// Returns KiCad's copper polygon for each distinct pad UUID on one
    /// layer in board coordinates. KiCad merges custom primitives and
    /// approximates curves with segments. Missing or mismatched entries
    /// return [`Error::Response`] without partial data.
    pub fn pad_shapes(
        &mut self,
        board: &DocumentSpecifier,
        pads: &[Kiid],
        layer: BoardLayer,
    ) -> Result<HashMap<String, PolygonWithHoles>> {
        if pads.is_empty() {
            return Ok(HashMap::new());
        }
        let reply: PadShapeAsPolygonResponse = self.request(&GetPadShapeAsPolygon {
            board: Some(board.clone()),
            pads: pads.to_vec(),
            layer: layer as i32,
        })?;
        indexed_geometry("GetPadShapeAsPolygon", pads, reply.pads, reply.polygons)
    }

    /// Queries enabled layers and copper layer count for `board`.
    pub fn board_enabled_layers(
        &mut self,
        board: &DocumentSpecifier,
    ) -> Result<BoardEnabledLayersResponse> {
        self.request(&GetBoardEnabledLayers {
            board: Some(board.clone()),
        })
    }

    /// Changes enabled layers and copper layer count on `board`.
    ///
    /// `copper_layer_count` must be an even integer in `2..=32`. Any items on
    /// removed layers are permanently deleted by KiCad.
    pub fn set_board_enabled_layers(
        &mut self,
        board: &DocumentSpecifier,
        copper_layer_count: u32,
        non_copper_layers: &[BoardLayer],
    ) -> Result<BoardEnabledLayersResponse> {
        if !(2..=32).contains(&copper_layer_count) || !copper_layer_count.is_multiple_of(2) {
            return Err(Error::InvalidArgument(format!(
                "copper_layer_count must be an even integer in 2..=32, got {copper_layer_count}"
            )));
        }
        self.request(&SetBoardEnabledLayers {
            board: Some(board.clone()),
            copper_layer_count,
            layers: non_copper_layers.iter().map(|l| *l as i32).collect(),
        })
    }

    /// Queries the layer stackup of `board`.
    pub fn board_stackup(&mut self, board: &DocumentSpecifier) -> Result<Option<BoardStackup>> {
        let reply: BoardStackupResponse = self.request(&GetBoardStackup {
            board: Some(board.clone()),
        })?;
        Ok(reply.stackup)
    }

    /// Queries board-level design rules and custom rules status.
    pub fn board_design_rules(
        &mut self,
        board: &DocumentSpecifier,
    ) -> Result<BoardDesignRulesResponse> {
        self.request(&GetBoardDesignRules {
            board: Some(board.clone()),
        })
    }

    /// Replaces board-level design rules on `board` and returns KiCad's
    /// normalized rules.
    pub fn set_board_design_rules(
        &mut self,
        board: &DocumentSpecifier,
        rules: BoardDesignRules,
    ) -> Result<BoardDesignRulesResponse> {
        self.request(&SetBoardDesignRules {
            board: Some(board.clone()),
            rules: Some(rules),
        })
    }

    /// Reads project netclasses (clearance, track width, via defaults, etc.).
    pub fn net_classes(&mut self, project: Option<&ProjectSpecifier>) -> Result<Vec<NetClass>> {
        let reply: NetClassesResponse = self.request(&GetNetClasses {
            project: project.cloned(),
        })?;
        Ok(reply.net_classes)
    }

    /// Updates project netclasses using `merge_mode` (`MMM_MERGE` or
    /// `MMM_REPLACE`).
    pub fn set_net_classes(
        &mut self,
        project: Option<&ProjectSpecifier>,
        net_classes: Vec<NetClass>,
        merge_mode: MapMergeMode,
    ) -> Result<()> {
        self.request(&SetNetClasses {
            net_classes,
            merge_mode: merge_mode as i32,
            project: project.cloned(),
        })
    }

    /// Reads the current direct and pattern-based netclass assignments.
    /// KiCad can rebuild direct entries from schematic labels during schematic
    /// load, synchronization, ERC or DRC with schematic parity enabled.
    pub fn net_class_assignments(
        &mut self,
        project: Option<&ProjectSpecifier>,
    ) -> Result<NetClassAssignmentsResponse> {
        self.request(&GetNetClassAssignments {
            project: project.cloned(),
        })
    }

    /// Writes native KiCad netclass assignments. Direct entries are subject to
    /// schematic recalculation as described in [`Self::net_class_assignments`].
    /// Use project patterns for persistent rules.
    ///
    /// `MMM_MERGE` updates the supplied keys only. An empty class list removes
    /// a direct entry and an empty class name removes a pattern. `MMM_REPLACE`
    /// also erases all omitted direct entries and patterns.
    pub fn set_net_class_assignments(
        &mut self,
        project: Option<&ProjectSpecifier>,
        assignments: Vec<NetClassAssignment>,
        pattern_assignments: Vec<NetClassPatternAssignment>,
        merge_mode: MapMergeMode,
    ) -> Result<()> {
        self.request(&SetNetClassAssignments {
            project: project.cloned(),
            merge_mode: merge_mode as i32,
            assignments,
            pattern_assignments,
        })
    }

    /// Updates `board` directly from an open `schematic` in the same KiCad
    /// project (forward annotation).
    ///
    /// `settings.match_mode` must be explicitly set to `AMM_UUID` or
    /// `AMM_REFERENCE` (the protobuf default `AMM_UNKNOWN` is rejected).
    pub fn update_board_from_schematic(
        &mut self,
        board: &DocumentSpecifier,
        schematic: &DocumentSpecifier,
        settings: ForwardAnnotationSettings,
    ) -> Result<ForwardAnnotationResponse> {
        if !matches!(
            AnnotationMatchMode::try_from(settings.match_mode),
            Ok(AnnotationMatchMode::AmmUuid | AnnotationMatchMode::AmmReference)
        ) {
            return Err(Error::InvalidArgument(format!(
                "forward annotation match_mode must be AMM_UUID or AMM_REFERENCE, got {}",
                settings.match_mode
            )));
        }
        self.request(&UpdateBoardFromSchematic {
            board: Some(board.clone()),
            schematic: Some(schematic.clone()),
            settings: Some(settings),
        })
    }

    /// Computes the bounding box of `board` using `mode`.
    ///
    /// Returns `Ok(None)` when the board has no matching geometry (KiCad
    /// reports a zero-size box for an empty board).
    pub fn board_bounding_box(
        &mut self,
        board: &DocumentSpecifier,
        mode: BoardBoundingBoxMode,
    ) -> Result<Option<Box2>> {
        let reply: BoardBoundingBoxResponse = self.request(&GetBoardBoundingBox {
            board: Some(board.clone()),
            mode: mode as i32,
        })?;
        Ok(reply
            .r#box
            .filter(|b| b.size.as_ref().is_some_and(|s| s.x_nm != 0 || s.y_nm != 0)))
    }

    /// Runs the board design rules check via KiCad's asynchronous DRC task
    /// (`StartDrcTask` → `GetTaskStatus` → `GetDrcTaskResult`).
    ///
    /// Rejects invalid `max_wait` values before starting the task. If
    /// `max_wait` elapses while KiCad is still running the task, KiCad may
    /// reject subsequent requests with `AS_BUSY` until the task finishes.
    pub fn run_drc(
        &mut self,
        board: &DocumentSpecifier,
        options: DrcTaskOptions,
        max_wait: Duration,
    ) -> Result<DrcTaskResult> {
        validate_task_timeout("PCB DRC", max_wait)?;
        let started: StartTaskResponse = self.request(&StartDrcTask {
            board: Some(board.clone()),
            report_all_track_errors: options.report_all_track_errors,
            test_schematic_parity: options.test_schematic_parity,
            require_zones_filled: options.require_zones_filled,
        })?;
        let token = extract_task_token("StartDrcTask", started)?;
        self.wait_for_task(&token, "PCB DRC", max_wait)?;
        self.request(&GetDrcTaskResult { token: Some(token) })
    }

    /// Places a footprint directly from a library onto `board`.
    pub fn place_footprint_from_library(
        &mut self,
        board: &DocumentSpecifier,
        options: PlaceFootprintOptions,
    ) -> Result<FootprintInstance> {
        if let Some(deg) = options.orientation_deg
            && !deg.is_finite()
        {
            return Err(Error::InvalidArgument(format!(
                "footprint orientation_deg must be finite, got {deg}"
            )));
        }
        if !matches!(options.layer, BoardLayer::BlFCu | BoardLayer::BlBCu) {
            return Err(Error::InvalidArgument(format!(
                "footprint placement layer must be BL_F_Cu or BL_B_Cu, got {}",
                options.layer.as_str_name()
            )));
        }
        let reply: PlaceFromLibraryResponse = self.request(&PlaceFootprintFromLibrary {
            header: Some(item_header(board)),
            lib_id: Some(options.lib_id),
            position: Some(options.position),
            orientation: options
                .orientation_deg
                .map(|value_degrees| Angle { value_degrees }),
            layer: Some(options.layer as i32),
        })?;
        let any = reply
            .item
            .ok_or_else(|| Error::Response("missing item in PlaceFromLibraryResponse".into()))?;
        any.to_msg::<FootprintInstance>()
            .map_err(|err| Error::Response(format!("decoding placed footprint instance: {err}")))
    }

    /// Flips one or more board items to the opposite side of `board`.
    pub fn flip_items(
        &mut self,
        board: &DocumentSpecifier,
        ids: Vec<Kiid>,
        direction: BoardFlipDirection,
    ) -> Result<Vec<Any>> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let reply: FlipItemsResponse = self.request(&FlipItems {
            header: Some(item_header(board)),
            items: ids,
            direction: direction as i32,
        })?;
        ensure_item_status("FlipItems", reply.status())?;

        let mut flipped = Vec::with_capacity(reply.flipped_items.len());
        for (idx, entry) in reply.flipped_items.into_iter().enumerate() {
            flipped.push(extract_item_result(
                "FlipItems",
                idx,
                entry.status,
                entry.item,
            )?);
        }
        Ok(flipped)
    }

    /// Refills `zones` (or all copper zones when empty) on `board` via KiCad's
    /// asynchronous `StartRefillZonesTask` + `GetTaskStatus` API and waits up
    /// to `max_wait` for completion.
    ///
    /// Rejects invalid `max_wait` values before starting the task. If
    /// `max_wait` elapses while KiCad is still running the task, KiCad may
    /// reject subsequent requests with `AS_BUSY` until the task finishes.
    pub fn refill_zones(
        &mut self,
        board: &DocumentSpecifier,
        zones: Vec<Kiid>,
        max_wait: Duration,
    ) -> Result<()> {
        validate_task_timeout("zone refill", max_wait)?;
        let started: StartTaskResponse = self.request(&StartRefillZonesTask {
            board: Some(board.clone()),
            zones,
        })?;
        let token = extract_task_token("StartRefillZonesTask", started)?;
        self.wait_for_task(&token, "zone refill", max_wait)
    }

    /// Exports `board` layers to a single SVG file fitted to the board outline.
    pub fn export_board_svg(
        &mut self,
        board: &DocumentSpecifier,
        output_file: &str,
        plot: &BoardPlotConfig,
    ) -> Result<RunJobResponse> {
        self.request(&RunBoardJobExportSvg {
            job_settings: Some(RunJobSettings {
                document: Some(board.clone()),
                output_path: output_file.to_owned(),
            }),
            plot_settings: Some(plot.to_proto()),
            fit_page_to_board: true,
            precision: 4,
            page_mode: BoardJobPaginationMode::BjpmAllLayersOnePage as i32,
        })
    }

    /// Exports `board` 2D layers to a PNG file.
    pub fn export_board_png(
        &mut self,
        board: &DocumentSpecifier,
        output_file: &str,
        plot: &BoardPlotConfig,
        dpi: Option<i32>,
    ) -> Result<RunJobResponse> {
        if let Some(res) = dpi
            && !(72..=2400).contains(&res)
        {
            return Err(Error::InvalidArgument(format!(
                "PNG dpi must be within 72..=2400, got {res}"
            )));
        }
        self.request(&RunBoardJobExportPng {
            job_settings: Some(RunJobSettings {
                document: Some(board.clone()),
                output_path: output_file.to_owned(),
            }),
            plot_settings: Some(plot.to_proto()),
            dpi,
            antialiasing: AntialiasingMode::AamStandard as i32,
            page_mode: BoardJobPaginationMode::BjpmAllLayersOnePage as i32,
            plot_background_color: Some(true),
        })
    }

    /// Exports an orthographic 3D board render PNG fitted to the board.
    pub fn export_board_render(
        &mut self,
        board: &DocumentSpecifier,
        output_file: &str,
        config: &BoardRenderConfig,
    ) -> Result<RunJobResponse> {
        if !(1..=8192).contains(&config.width) || !(1..=8192).contains(&config.height) {
            return Err(Error::InvalidArgument(format!(
                "render width and height must be within 1..=8192, got {}x{}",
                config.width, config.height
            )));
        }
        let rgb = |v: f64| Vector3D {
            x_nm: v,
            y_nm: v,
            z_nm: v,
        };
        self.request(&RunBoardJobExportRender {
            job_settings: Some(RunJobSettings {
                document: Some(board.clone()),
                output_path: output_file.to_owned(),
            }),
            format: RenderFormat::RfPng as i32,
            quality: RenderQuality::RqBasic as i32,
            background_style: RenderBackgroundStyle::RbsOpaque as i32,
            width: config.width,
            height: config.height,
            appearance_preset: "follow_plot_settings".to_owned(),
            use_board_stackup_colors: true,
            side: config.side as i32,
            zoom: 1.0,
            perspective: false,
            anti_alias: true,
            light_top_intensity: Some(rgb(0.5)),
            light_bottom_intensity: Some(rgb(0.5)),
            light_camera_intensity: Some(rgb(0.05)),
            light_side_intensity: Some(rgb(0.25)),
            light_side_elevation: 60,
            ..Default::default()
        })
    }

    /// Exports PCB manufacturing Gerber files (X2 format with Protel
    /// extensions and netlist attributes) into `output_directory`.
    pub fn export_board_gerbers(
        &mut self,
        board: &DocumentSpecifier,
        output_directory: &str,
        plot: &BoardPlotConfig,
    ) -> Result<RunJobResponse> {
        self.request(&RunBoardJobExportGerbers {
            job_settings: Some(RunJobSettings {
                document: Some(board.clone()),
                output_path: output_directory.to_owned(),
            }),
            plot_settings: Some(plot.to_proto()),
            use_board_plot_params: false,
            create_gerber_job_file: true,
            include_netlist_attributes: true,
            use_x2_format: true,
            disable_aperture_macros: false,
            use_protel_file_extensions: true,
            precision: GerberPrecision::Gp5 as i32,
        })
    }

    /// Exports Excellon NC drill files (millimetres, absolute origin, decimal
    /// zeros) into `output_directory`.
    pub fn export_board_drill(
        &mut self,
        board: &DocumentSpecifier,
        output_directory: &str,
    ) -> Result<RunJobResponse> {
        self.request(&RunBoardJobExportDrill {
            job_settings: Some(RunJobSettings {
                document: Some(board.clone()),
                output_path: output_directory.to_owned(),
            }),
            format: DrillFormat::DfExcellon as i32,
            units: Units::UMm as i32,
            origin: DrillOrigin::DoAbsolute as i32,
            zeros_format: DrillZerosFormat::DzfDecimal as i32,
            excellon: Some(ExcellonFormatOptions {
                combine_pth_npth: Some(true),
                ..Default::default()
            }),
            ..Default::default()
        })
    }

    /// Exports pick-and-place component position CSV to `output_file`.
    pub fn export_board_position(
        &mut self,
        board: &DocumentSpecifier,
        output_file: &str,
    ) -> Result<RunJobResponse> {
        self.request(&RunBoardJobExportPosition {
            job_settings: Some(RunJobSettings {
                document: Some(board.clone()),
                output_path: output_file.to_owned(),
            }),
            side: PositionSide::PsBoth as i32,
            units: Units::UMm as i32,
            format: PositionFormat::PfCsv as i32,
            single_file: true,
            naked_filename: true,
            ..Default::default()
        })
    }

    /// Exports the board as a 3D model (`format`, e.g. STEP or VRML) to
    /// `output_file`.
    pub fn export_board_3d(
        &mut self,
        board: &DocumentSpecifier,
        output_file: &str,
        format: Board3DFormat,
    ) -> Result<RunJobResponse> {
        self.request(&RunBoardJobExport3D {
            job_settings: Some(RunJobSettings {
                document: Some(board.clone()),
                output_path: output_file.to_owned(),
            }),
            format: format as i32,
            overwrite: true,
            export_board_body: true,
            export_components: true,
            export_tracks_and_vias: true,
            export_pads: true,
            export_zones: true,
            export_silkscreen: true,
            export_soldermask: true,
            substitute_models: true,
            vrml_units: if format == Board3DFormat::B3dVrml {
                Units::UMm as i32
            } else {
                Units::UUnknown as i32
            },
            ..Default::default()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_pcb_plot_layers_draw_bottom_copper_before_top_copper_without_mask() {
        let b_idx = DEFAULT_PCB_PLOT_LAYERS
            .iter()
            .position(|&l| l == BoardLayer::BlBCu)
            .expect("B.Cu present");
        let f_idx = DEFAULT_PCB_PLOT_LAYERS
            .iter()
            .position(|&l| l == BoardLayer::BlFCu)
            .expect("F.Cu present");
        assert!(b_idx < f_idx, "B.Cu must be plotted before F.Cu");
        assert!(!DEFAULT_PCB_PLOT_LAYERS.contains(&BoardLayer::BlFMask));
        assert!(!DEFAULT_PCB_PLOT_LAYERS.contains(&BoardLayer::BlBMask));
    }

    #[test]
    fn board_plot_config_forwards_mirror_flag_to_proto() {
        let default_cfg = BoardPlotConfig::default();
        assert!(!default_cfg.to_proto().mirror);
        let mirrored_cfg = BoardPlotConfig {
            mirror: true,
            ..Default::default()
        };
        assert!(mirrored_cfg.to_proto().mirror);
    }
}
