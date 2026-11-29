//! Schematic hierarchy, netlist, symbol placement, ERC, back-annotation, and
//! export job commands on [`crate::Client`].

use std::time::Duration;

use kicad_ipc_proto as proto;
use proto::kiapi::{
    common::{
        commands::{
            BackAnnotationReferenceMode, BackAnnotationResponse, BackAnnotationSettings,
            PlaceFromLibraryResponse, UpdateSchematicFromBoard,
        },
        tasks::StartTaskResponse,
        types::{
            AntialiasingMode, DocumentSpecifier, KiCadObjectType, LibraryIdentifier,
            RunJobResponse, RunJobSettings, Vector2,
        },
    },
    schematic::{
        commands::{
            GetSchematicHierarchy, GetSchematicNetlist, PlaceSymbolFromLibrary,
            SchematicHierarchyResponse, SchematicNetlistResponse,
        },
        jobs::{
            RunSchematicJobExportNetlist, RunSchematicJobExportPdf, RunSchematicJobExportPng,
            RunSchematicJobExportSvg, SchematicJobSheetMode, SchematicNetlistFormat,
            SchematicPlotSettings,
        },
        tasks::{ErcTaskResult, GetErcTaskResult, StartErcTask},
        types::{
            SchematicNet, SchematicSymbolInstance, SchematicSymbolOrientation, SchematicSymbolUnit,
            SheetInstance,
        },
    },
};

use crate::{
    Client, Error, Result,
    editor::item_header,
    tasks::{extract_task_token, validate_task_timeout},
};

/// Parameters for [`Client::place_symbol_from_library`].
#[derive(Debug, Clone)]
pub struct PlaceSymbolOptions {
    /// Library nickname and entry name (e.g. `Device` + `R`).
    pub lib_id: LibraryIdentifier,
    /// Placement coordinates on the target sheet (nanometres).
    pub position: Vector2,
    /// Optional 90-degree multiple symbol orientation.
    pub orientation: Option<SchematicSymbolOrientation>,
    /// Optional 1-based multi-unit number.
    pub unit: Option<i32>,
    /// Optional reference designator (e.g. `R1`, `U2`).
    pub reference: Option<String>,
}

impl Client {
    /// Reads the hierarchical sheet tree of a schematic document.
    pub fn schematic_hierarchy(
        &mut self,
        document: &DocumentSpecifier,
    ) -> Result<Vec<SheetInstance>> {
        let reply: SchematicHierarchyResponse = self.request(&GetSchematicHierarchy {
            document: Some(document.clone()),
        })?;
        Ok(reply.top_level_sheets)
    }

    /// Reads KiCad's computed schematic electrical nets and connected item IDs.
    pub fn schematic_netlist(
        &mut self,
        document: &DocumentSpecifier,
        types: &[KiCadObjectType],
    ) -> Result<Vec<SchematicNet>> {
        let reply: SchematicNetlistResponse = self.request(&GetSchematicNetlist {
            document: Some(document.clone()),
            types: types.iter().map(|t| *t as i32).collect(),
        })?;
        Ok(reply.nets)
    }

    /// Places a library symbol onto the schematic sheet identified by
    /// `document` and returns the created [`SchematicSymbolInstance`].
    pub fn place_symbol_from_library(
        &mut self,
        document: &DocumentSpecifier,
        options: PlaceSymbolOptions,
    ) -> Result<SchematicSymbolInstance> {
        if let Some(unit) = options.unit
            && unit < 1
        {
            return Err(Error::InvalidArgument(
                "symbol unit must be a positive integer (>= 1)".into(),
            ));
        }
        let reply: PlaceFromLibraryResponse = self.request(&PlaceSymbolFromLibrary {
            header: Some(item_header(document)),
            lib_id: Some(options.lib_id),
            position: Some(options.position),
            orientation: options.orientation.map(|o| o as i32),
            unit: options.unit.map(|unit| SchematicSymbolUnit { unit }),
            reference: options.reference,
        })?;
        let any = reply
            .item
            .ok_or_else(|| Error::Response("missing item in PlaceFromLibraryResponse".into()))?;
        any.to_msg::<SchematicSymbolInstance>()
            .map_err(|err| Error::Response(format!("decoding placed symbol instance: {err}")))
    }

    /// Runs electrical rules check (ERC) via KiCad's asynchronous ERC task
    /// (`StartErcTask` → `GetTaskStatus` → `GetErcTaskResult`).
    ///
    /// Rejects invalid `max_wait` values before starting the task. If
    /// `max_wait` elapses while KiCad is still running the task, KiCad may
    /// reject subsequent requests with `AS_BUSY` until the task finishes.
    pub fn run_erc(
        &mut self,
        document: &DocumentSpecifier,
        max_wait: Duration,
    ) -> Result<ErcTaskResult> {
        validate_task_timeout("schematic ERC", max_wait)?;
        let started: StartTaskResponse = self.request(&StartErcTask {
            document: Some(document.clone()),
        })?;
        let token = extract_task_token("StartErcTask", started)?;
        self.wait_for_task(&token, "schematic ERC", max_wait)?;
        self.request(&GetErcTaskResult { token: Some(token) })
    }

    /// Updates `schematic` directly from an open `board` in the same KiCad
    /// project (back annotation).
    ///
    /// `settings.reference_mode` must be explicitly set to
    /// `BARM_UPDATE_REFERENCES` or `BARM_RELINK_FOOTPRINTS` (the protobuf
    /// default `BARM_UNKNOWN` is rejected).
    pub fn update_schematic_from_board(
        &mut self,
        schematic: &DocumentSpecifier,
        board: &DocumentSpecifier,
        settings: BackAnnotationSettings,
    ) -> Result<BackAnnotationResponse> {
        if !matches!(
            BackAnnotationReferenceMode::try_from(settings.reference_mode),
            Ok(BackAnnotationReferenceMode::BarmUpdateReferences
                | BackAnnotationReferenceMode::BarmRelinkFootprints)
        ) {
            return Err(Error::InvalidArgument(format!(
                "back annotation reference_mode must be BARM_UPDATE_REFERENCES or BARM_RELINK_FOOTPRINTS, got {}",
                settings.reference_mode
            )));
        }
        self.request(&UpdateSchematicFromBoard {
            schematic: Some(schematic.clone()),
            board: Some(board.clone()),
            settings: Some(settings),
        })
    }

    /// Exports schematic sheets to SVG using KiCad's IPC job runner.
    pub fn export_schematic_svg(
        &mut self,
        document: &DocumentSpecifier,
        output_path: &str,
        sheet_mode: SchematicJobSheetMode,
    ) -> Result<RunJobResponse> {
        self.request(&RunSchematicJobExportSvg {
            job_settings: Some(RunJobSettings {
                document: Some(document.clone()),
                output_path: output_path.to_owned(),
            }),
            plot_settings: Some(SchematicPlotSettings {
                sheet_mode: sheet_mode as i32,
                ..Default::default()
            }),
        })
    }

    /// Exports the schematic to a single PDF file using KiCad's IPC job runner.
    pub fn export_schematic_pdf(
        &mut self,
        document: &DocumentSpecifier,
        output_file: &str,
    ) -> Result<RunJobResponse> {
        self.request(&RunSchematicJobExportPdf {
            job_settings: Some(RunJobSettings {
                document: Some(document.clone()),
                output_path: output_file.to_owned(),
            }),
            plot_settings: Some(SchematicPlotSettings {
                plot_all: true,
                plot_drawing_sheet: true,
                ..Default::default()
            }),
            property_popups: false,
            hierarchical_links: true,
            include_metadata: true,
        })
    }

    /// Exports schematic sheets to PNG using KiCad's IPC job runner.
    pub fn export_schematic_png(
        &mut self,
        document: &DocumentSpecifier,
        output_path: &str,
        sheet_mode: SchematicJobSheetMode,
        dpi: Option<i32>,
    ) -> Result<RunJobResponse> {
        if let Some(res) = dpi
            && !(72..=2400).contains(&res)
        {
            return Err(Error::InvalidArgument(format!(
                "PNG dpi must be within 72..=2400, got {res}"
            )));
        }
        self.request(&RunSchematicJobExportPng {
            job_settings: Some(RunJobSettings {
                document: Some(document.clone()),
                output_path: output_path.to_owned(),
            }),
            plot_settings: Some(SchematicPlotSettings {
                plot_drawing_sheet: true,
                sheet_mode: sheet_mode as i32,
                ..Default::default()
            }),
            dpi,
            antialiasing: AntialiasingMode::AamStandard as i32,
            plot_background_color: Some(true),
        })
    }

    /// Exports a schematic netlist (`SNF_KICAD_XML`, `SNF_KICAD_SEXPR`, etc.)
    /// using KiCad's IPC job runner.
    pub fn export_schematic_netlist(
        &mut self,
        document: &DocumentSpecifier,
        output_file: &str,
        format: SchematicNetlistFormat,
    ) -> Result<RunJobResponse> {
        self.request(&RunSchematicJobExportNetlist {
            job_settings: Some(RunJobSettings {
                document: Some(document.clone()),
                output_path: output_file.to_owned(),
            }),
            format: format as i32,
            variant_name: String::new(),
        })
    }
}
