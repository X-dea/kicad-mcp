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
            BomField, BomFieldSettings, BomFormatSettings, RunSchematicJobExportBom,
            RunSchematicJobExportNetlist, RunSchematicJobExportPdf, RunSchematicJobExportPng,
            RunSchematicJobExportSvg, SchematicJobPageSize, SchematicJobSheetMode,
            SchematicNetlistFormat, SchematicPlotSettings,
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

/// Configuration for [`Client::export_schematic_bom`].
#[derive(Debug, Clone)]
pub struct SchematicBomConfig {
    /// KiCad BOM format preset (built-ins: `"CSV"`, `"TSV"`, `"Semicolons"`;
    /// defaults to `"CSV"`).
    pub format_preset: String,
    /// Built-in column layout. Supported names are `"Grouped By Value and
    /// Footprint"`, `"Grouped By Value"`, `"Default Editing"` and
    /// `"Attributes"`.
    pub field_preset: String,
    /// Omit components marked do-not-populate (defaults to `true`).
    pub exclude_dnp: bool,
    /// Group symbols with matching `group_by` fields into a single row
    /// (defaults to `true`).
    pub group_symbols: bool,
}

impl Default for SchematicBomConfig {
    fn default() -> Self {
        Self {
            format_preset: "CSV".to_owned(),
            field_preset: "Grouped By Value and Footprint".to_owned(),
            exclude_dnp: true,
            group_symbols: true,
        }
    }
}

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
                plot_all: sheet_mode == SchematicJobSheetMode::SjsmAllSheets,
                plot_drawing_sheet: true,
                page_size: SchematicJobPageSize::SjpsAuto as i32,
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
                page_size: SchematicJobPageSize::SjpsAuto as i32,
                sheet_mode: SchematicJobSheetMode::SjsmAllSheets as i32,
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
                plot_all: sheet_mode == SchematicJobSheetMode::SjsmAllSheets,
                plot_drawing_sheet: true,
                page_size: SchematicJobPageSize::SjpsAuto as i32,
                sheet_mode: sheet_mode as i32,
                ..Default::default()
            }),
            dpi,
            antialiasing: AntialiasingMode::AamStandard as i32,
            plot_background_color: Some(true),
        })
    }

    /// Exports a schematic bill of materials (BOM) using KiCad's IPC job
    /// runner. Rejects unknown field layouts before submitting the job because
    /// a named KiCad preset can override the DNP and grouping options.
    pub fn export_schematic_bom(
        &mut self,
        document: &DocumentSpecifier,
        output_file: &str,
        config: &SchematicBomConfig,
    ) -> Result<RunJobResponse> {
        let format_preset = config.format_preset.trim();
        if format_preset.is_empty() {
            return Err(Error::InvalidArgument(
                "BOM format_preset must be non-empty".into(),
            ));
        }
        let fields = bom_fields(config.field_preset.trim())?;
        self.request(&RunSchematicJobExportBom {
            job_settings: Some(RunJobSettings {
                document: Some(document.clone()),
                output_path: output_file.to_owned(),
            }),
            format: Some(BomFormatSettings {
                preset_name: format_preset.to_owned(),
                ..Default::default()
            }),
            fields: Some(fields),
            exclude_dnp: config.exclude_dnp,
            group_symbols: config.group_symbols,
            variant_name: String::new(),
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

// A field preset makes KiCad use its saved grouping and DNP settings. Supply
// the columns explicitly and keep fitted and unpopulated parts in separate
// rows.
fn bom_fields(layout: &str) -> Result<BomFieldSettings> {
    let mut columns = vec![("Reference", "Reference", false)];
    match layout {
        "Grouped By Value and Footprint" | "Grouped By Value" => columns.extend([
            ("Value", "Value", true),
            ("Datasheet", "Datasheet", false),
            (
                "Footprint",
                "Footprint",
                layout == "Grouped By Value and Footprint",
            ),
            ("${QUANTITY}", "Qty", false),
            ("${DNP}", "DNP", true),
        ]),
        "Default Editing" | "Attributes" => {
            let editing = layout == "Default Editing";
            if editing {
                columns.push(("${QUANTITY}", "Qty", false));
            }
            columns.extend([
                ("Value", "Value", true),
                ("${DNP}", if editing { "DNP" } else { "Do Not Place" }, true),
                ("${EXCLUDE_FROM_BOM}", "Exclude from BOM", true),
                ("${EXCLUDE_FROM_BOARD}", "Exclude from Board", true),
                ("${EXCLUDE_FROM_SIM}", "Exclude from Simulation", true),
                (
                    "${EXCLUDE_FROM_POS_FILES}",
                    "Exclude from Position Files",
                    true,
                ),
            ]);
            if editing {
                columns.extend([
                    ("Footprint", "Footprint", true),
                    ("Datasheet", "Datasheet", true),
                ]);
            }
        }
        _ => {
            return Err(Error::InvalidArgument(format!(
                "unsupported BOM field preset `{layout}`. Use Grouped By Value and Footprint, Grouped By Value, Default Editing or Attributes"
            )));
        }
    }
    Ok(BomFieldSettings {
        fields: columns
            .into_iter()
            .map(|(name, label, group_by)| BomField {
                name: name.into(),
                label: label.into(),
                group_by,
            })
            .collect(),
        sort_field: "Reference".into(),
        ..Default::default()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn built_in_bom_layouts_preserve_population_groups_without_applying_a_saved_preset() {
        for name in [
            "Grouped By Value and Footprint",
            "Grouped By Value",
            "Default Editing",
            "Attributes",
        ] {
            let settings = bom_fields(name).expect("built-in layout");
            assert!(settings.preset_name.is_empty());
            assert!(
                settings
                    .fields
                    .iter()
                    .any(|f| f.name == "${DNP}" && f.group_by)
            );
            assert_eq!(
                settings
                    .fields
                    .iter()
                    .any(|f| f.name == "Footprint" && f.group_by),
                matches!(name, "Grouped By Value and Footprint" | "Default Editing")
            );
        }
        assert!(bom_fields("unknown").is_err());
    }
}
