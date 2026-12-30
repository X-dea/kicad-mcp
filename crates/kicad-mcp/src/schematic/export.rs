//! Schematic graphical, BOM, and netlist exports.

use std::path::Path;

use anyhow::{Context, Result, ensure};
use kicad_ipc_client::SchematicBomConfig;
use kicad_ipc_proto as proto;
use proto::kiapi::{
    common::types::DocumentType,
    schematic::jobs::{SchematicJobSheetMode, SchematicNetlistFormat},
};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{
    Session,
    session::{ExportOutputs, ExportTargetKind, ensure_job_succeeded, validate_export_target},
};

/// Schematic export format.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub(crate) enum SchematicExportFormat {
    /// SVG files in `output_path` directory (all sheets).
    Svg,
    /// PNG file (active sheet when `output_path` ends with `.png`) or directory
    /// (all sheets otherwise); optional `dpi`.
    Png,
    /// Single PDF file at `output_path`.
    Pdf,
    /// Bill of materials (BOM) file (CSV by default; optional `exclude_dnp`,
    /// `group_symbols`, `bom_preset`).
    Bom,
    /// KiCad XML netlist file.
    NetlistXml,
    /// KiCad S-expression (`.net`) netlist file.
    NetlistSexpr,
}

impl SchematicExportFormat {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Svg => "svg",
            Self::Png => "png",
            Self::Pdf => "pdf",
            Self::Bom => "bom",
            Self::NetlistXml => "netlist_xml",
            Self::NetlistSexpr => "netlist_sexpr",
        }
    }
}

/// Request payload for schematic graphical, BOM, and netlist exports.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct SchematicExportRequest {
    /// Active schematic handle.
    handle: String,
    /// Output directory (`svg`, multi-sheet `png`) or file path (`.png`
    /// single-sheet `png`, `pdf`, `bom`, `netlist_*`), resolved relative to the
    /// project directory (not server cwd) unless absolute.
    output_path: String,
    /// Export format.
    format: SchematicExportFormat,
    /// Raster DPI for `png` (`72..=2400`, default `200`).
    dpi: Option<i32>,
    /// Omit do-not-populate components for `bom` (default `true`).
    exclude_dnp: Option<bool>,
    /// Group matching components into one row for `bom` (default `true`).
    group_symbols: Option<bool>,
    /// BOM column layout: "Grouped By Value and Footprint" (default),
    /// "Grouped By Value", "Default Editing" or "Attributes".
    bom_preset: Option<String>,
}

impl Session {
    /// Exports the schematic as SVG, PNG, PDF, BOM, XML netlist, or
    /// S-expression netlist.
    ///
    /// Headless exports read the saved schematic. Netlist exports save pending
    /// edits first; headless SVG, PNG, PDF, and BOM exports fail if there are
    /// unsaved edits.
    pub(crate) fn sch_export(&mut self, req: SchematicExportRequest) -> Result<Value> {
        let SchematicExportRequest {
            handle,
            output_path,
            format,
            dpi,
            exclude_dnp,
            group_symbols,
            bom_preset,
        } = req;
        self.write_gate()?;
        if let Some(res) = dpi {
            ensure!(
                matches!(format, SchematicExportFormat::Png),
                "dpi is only supported when format is `png`"
            );
            ensure!(
                (72..=2400).contains(&res),
                "PNG dpi must be within 72..=2400, got {res}"
            );
        }
        if exclude_dnp.is_some() || group_symbols.is_some() || bom_preset.is_some() {
            ensure!(
                matches!(format, SchematicExportFormat::Bom),
                "exclude_dnp, group_symbols, and bom_preset are only supported when format is `bom`"
            );
        }
        if let Some(preset) = bom_preset.as_deref() {
            ensure!(!preset.trim().is_empty(), "bom_preset must be non-empty");
        }

        let doc = self.require_document(&handle, DocumentType::DoctypeSchematic)?;
        let resolved = self.resolve_doc_path(&doc, &output_path)?;
        let target_kind = resolve_schematic_export_target(format, &output_path, &resolved)?;
        if self.config().headless
            && matches!(
                format,
                SchematicExportFormat::NetlistXml | SchematicExportFormat::NetlistSexpr
            )
        {
            self.client()?.save_document(&doc)?;
        }

        let (mut response, outputs) = self.run_export_job(
            &doc,
            || ExportOutputs::prepare(&resolved, target_kind),
            |client, doc, outputs| {
                let path = outputs.job_path();
                match format {
                    SchematicExportFormat::Svg => {
                        client.export_schematic_svg(doc, path, SchematicJobSheetMode::SjsmAllSheets)
                    }
                    SchematicExportFormat::Png => {
                        let mode = match target_kind {
                            ExportTargetKind::Directory { .. } => {
                                SchematicJobSheetMode::SjsmAllSheets
                            }
                            ExportTargetKind::File => SchematicJobSheetMode::SjsmSingleSheet,
                        };
                        client.export_schematic_png(doc, path, mode, Some(dpi.unwrap_or(200)))
                    }
                    SchematicExportFormat::Pdf => client.export_schematic_pdf(doc, path),
                    SchematicExportFormat::Bom => {
                        let mut config = SchematicBomConfig::default();
                        if let Some(v) = exclude_dnp {
                            config.exclude_dnp = v;
                        }
                        if let Some(v) = group_symbols {
                            config.group_symbols = v;
                        }
                        if let Some(preset) = bom_preset {
                            config.field_preset = preset;
                        }
                        client.export_schematic_bom(doc, path, &config)
                    }
                    SchematicExportFormat::NetlistXml => client.export_schematic_netlist(
                        doc,
                        path,
                        SchematicNetlistFormat::SnfKicadXml,
                    ),
                    SchematicExportFormat::NetlistSexpr => client.export_schematic_netlist(
                        doc,
                        path,
                        SchematicNetlistFormat::SnfKicadSexpr,
                    ),
                }
            },
        )?;
        ensure_job_succeeded("sch_export", &response)?;
        let files = outputs.finish("sch_export", &response.output_path)?;
        response.output_path = files.iter().map(|(path, _)| path.clone()).collect();
        let mut payload = proto::encode_typed_json(&response)?;
        let output_files = Value::Array(
            files
                .into_iter()
                .map(|(path, bytes)| json!({ "path": path, "bytes": bytes }))
                .collect(),
        );
        payload
            .as_object_mut()
            .context("expected a KiCad job response object")?
            .insert("output_files".into(), output_files);
        Ok(payload)
    }
}

fn resolve_schematic_export_target(
    format: SchematicExportFormat,
    raw_path: &str,
    resolved: &Path,
) -> Result<ExportTargetKind> {
    let trailing_sep = raw_path.ends_with('/') || raw_path.ends_with('\\');
    if matches!(format, SchematicExportFormat::Svg) && !resolved.is_dir() && !trailing_sep {
        ensure!(
            !resolved
                .extension()
                .is_some_and(|e| e.eq_ignore_ascii_case("svg")),
            "sch_export format `svg` expects an output directory, not a `.svg` file path (`{}`)",
            resolved.display()
        );
    }
    let target_kind = match format {
        SchematicExportFormat::Svg => ExportTargetKind::Directory {
            extension: Some("svg"),
        },
        SchematicExportFormat::Png
            if resolved.is_dir()
                || trailing_sep
                || !resolved
                    .extension()
                    .is_some_and(|e| e.eq_ignore_ascii_case("png")) =>
        {
            ExportTargetKind::Directory {
                extension: Some("png"),
            }
        }
        _ => ExportTargetKind::File,
    };
    validate_export_target(
        "sch_export",
        format.as_str(),
        raw_path,
        resolved,
        target_kind,
    )?;
    Ok(target_kind)
}

#[cfg(test)]
mod tests {
    use std::fs;

    use proto::kiapi::common::types::{DocumentSpecifier, ProjectSpecifier};

    use super::*;
    use crate::Config;

    #[test]
    fn sch_export_rejects_bom_options_on_non_bom_formats_and_blank_preset() {
        let mut session = Session::new(Config {
            allow_writes: true,
            ..Default::default()
        })
        .expect("writable session");
        let err = session
            .sch_export(SchematicExportRequest {
                handle: "1".into(),
                output_path: "out/sch.pdf".into(),
                format: SchematicExportFormat::Pdf,
                dpi: None,
                exclude_dnp: Some(true),
                group_symbols: None,
                bom_preset: None,
            })
            .expect_err("BOM options on non-BOM export must fail closed");
        assert!(
            err.to_string()
                .contains("only supported when format is `bom`")
        );

        let blank_err = session
            .sch_export(SchematicExportRequest {
                handle: "1".into(),
                output_path: "out/bom.csv".into(),
                format: SchematicExportFormat::Bom,
                dpi: None,
                exclude_dnp: None,
                group_symbols: None,
                bom_preset: Some("   ".into()),
            })
            .expect_err("blank bom_preset must fail closed");
        assert!(blank_err.to_string().contains("bom_preset"));
    }

    #[test]
    fn sch_export_rejects_svg_file_path_and_directory_for_file_format() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut session = Session::new(Config {
            allow_writes: true,
            ..Default::default()
        })
        .expect("writable session");
        let handle = session
            .remember(DocumentSpecifier {
                r#type: DocumentType::DoctypeSchematic as i32,
                project: Some(ProjectSpecifier {
                    name: "demo".into(),
                    path: dir.path().to_string_lossy().into_owned(),
                }),
                ..Default::default()
            })
            .expect("remember schematic")["handle"]
            .as_str()
            .expect("handle")
            .to_owned();

        let svg_file_err = session
            .sch_export(SchematicExportRequest {
                handle: handle.clone(),
                output_path: "out/schematic.svg".into(),
                format: SchematicExportFormat::Svg,
                dpi: None,
                exclude_dnp: None,
                group_symbols: None,
                bom_preset: None,
            })
            .expect_err(".svg file path must be rejected for directory-based svg export");
        assert!(svg_file_err.to_string().contains("output directory"));

        let pdf_dir_err = session
            .sch_export(SchematicExportRequest {
                handle,
                output_path: "out/pdf_dir/".into(),
                format: SchematicExportFormat::Pdf,
                dpi: None,
                exclude_dnp: None,
                group_symbols: None,
                bom_preset: None,
            })
            .expect_err("trailing slash must be rejected for pdf file export");
        assert!(pdf_dir_err.to_string().contains("output file path"));
    }

    #[test]
    fn resolve_schematic_export_target_allows_existing_or_slashed_svg_and_png_directories() {
        let dir = tempfile::tempdir().expect("tempdir");
        let svg_dir = dir.path().join("plots.svg");
        fs::create_dir(&svg_dir).expect("create plots.svg directory");
        let png_dir = dir.path().join("plots.png");
        fs::create_dir(&png_dir).expect("create plots.png directory");
        let existing_svg_file = dir.path().join("existing.svg");
        fs::write(&existing_svg_file, b"<svg/>").expect("create existing.svg file");

        assert_eq!(
            resolve_schematic_export_target(SchematicExportFormat::Svg, "plots.svg", &svg_dir)
                .expect("existing directory named *.svg should be allowed"),
            ExportTargetKind::Directory {
                extension: Some("svg"),
            }
        );
        assert_eq!(
            resolve_schematic_export_target(
                SchematicExportFormat::Svg,
                "new_plots.svg/",
                &dir.path().join("new_plots.svg"),
            )
            .expect("explicit trailing slash should be allowed as svg directory"),
            ExportTargetKind::Directory {
                extension: Some("svg"),
            }
        );
        assert!(
            resolve_schematic_export_target(
                SchematicExportFormat::Svg,
                "existing.svg/",
                &existing_svg_file,
            )
            .expect_err("existing file with trailing slash must still be rejected")
            .to_string()
            .contains("output directory")
        );
        assert!(
            resolve_schematic_export_target(
                SchematicExportFormat::Svg,
                "schematic.svg",
                &dir.path().join("schematic.svg"),
            )
            .expect_err("non-existent .svg path without slash must be rejected")
            .to_string()
            .contains("output directory")
        );

        assert_eq!(
            resolve_schematic_export_target(SchematicExportFormat::Png, "plots.png", &png_dir)
                .expect("existing directory named *.png should export all sheets"),
            ExportTargetKind::Directory {
                extension: Some("png"),
            }
        );
        assert_eq!(
            resolve_schematic_export_target(
                SchematicExportFormat::Png,
                "plots.png/",
                &dir.path().join("new_plots.png"),
            )
            .expect("explicit trailing slash should export all png sheets"),
            ExportTargetKind::Directory {
                extension: Some("png"),
            }
        );
        assert_eq!(
            resolve_schematic_export_target(
                SchematicExportFormat::Png,
                "sheet.png",
                &dir.path().join("sheet.png"),
            )
            .expect("single-sheet .png file path"),
            ExportTargetKind::File
        );
    }
}
