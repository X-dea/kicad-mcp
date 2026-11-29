//! Schematic graphical and netlist exports.

use std::fs;

use anyhow::{Context, Result, ensure};
use kicad_ipc_proto as proto;
use proto::kiapi::{
    common::types::DocumentType,
    schematic::jobs::{SchematicJobSheetMode, SchematicNetlistFormat},
};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::Value;

use crate::{Session, session::ensure_job_succeeded};

/// Schematic export format.
#[derive(Debug, Clone, Copy, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub(crate) enum SchematicExportFormat {
    /// SVG files in `output_path` directory.
    Svg,
    /// PNG file (active sheet) or directory (all sheets); optional `dpi`.
    Png,
    /// Single PDF file at `output_path`.
    Pdf,
    /// KiCad XML netlist file.
    NetlistXml,
    /// KiCad S-expression (`.net`) netlist file.
    NetlistSexpr,
}

impl Session {
    /// Exports the schematic as SVG, PNG, PDF, XML netlist, or S-expression
    /// netlist.
    ///
    /// Headless exports read the saved schematic. Netlist exports save pending
    /// edits first; headless SVG, PNG, and PDF exports fail if there are
    /// unsaved edits.
    pub(crate) fn sch_export(
        &mut self,
        handle: &str,
        output_path: &str,
        format: SchematicExportFormat,
        dpi: Option<i32>,
    ) -> Result<Value> {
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
        let doc = self.require_document(handle, DocumentType::DoctypeSchematic)?;
        let resolved = self.resolve_doc_path(&doc, output_path)?;
        let out_str = resolved
            .to_str()
            .context("output path must be valid UTF-8")?;

        let mut response = match format {
            SchematicExportFormat::Svg => self.run_export_job(
                &doc,
                || {
                    fs::create_dir_all(&resolved)?;
                    Ok(())
                },
                |client, doc| {
                    client.export_schematic_svg(doc, out_str, SchematicJobSheetMode::SjsmAllSheets)
                },
            )?,
            SchematicExportFormat::Png => {
                let single_file = resolved
                    .extension()
                    .and_then(|e| e.to_str())
                    .is_some_and(|e| e.eq_ignore_ascii_case("png"));
                let sheet_mode = if single_file {
                    SchematicJobSheetMode::SjsmSingleSheet
                } else {
                    SchematicJobSheetMode::SjsmAllSheets
                };
                let effective_dpi = Some(dpi.unwrap_or(200));
                self.run_export_job(
                    &doc,
                    || {
                        if single_file {
                            if let Some(parent) = resolved.parent() {
                                fs::create_dir_all(parent)?;
                            }
                        } else {
                            fs::create_dir_all(&resolved)?;
                        }
                        Ok(())
                    },
                    |client, doc| {
                        client.export_schematic_png(doc, out_str, sheet_mode, effective_dpi)
                    },
                )?
            }
            SchematicExportFormat::Pdf => self.run_export_job(
                &doc,
                || {
                    if let Some(parent) = resolved.parent() {
                        fs::create_dir_all(parent)?;
                    }
                    Ok(())
                },
                |client, doc| client.export_schematic_pdf(doc, out_str),
            )?,
            SchematicExportFormat::NetlistXml | SchematicExportFormat::NetlistSexpr => {
                if self.config().headless {
                    self.client()?.save_document(&doc)?;
                }
                let net_fmt = match format {
                    SchematicExportFormat::NetlistXml => SchematicNetlistFormat::SnfKicadXml,
                    _ => SchematicNetlistFormat::SnfKicadSexpr,
                };
                self.run_export_job(
                    &doc,
                    || {
                        if let Some(parent) = resolved.parent() {
                            fs::create_dir_all(parent)?;
                        }
                        Ok(())
                    },
                    |client, doc| client.export_schematic_netlist(doc, out_str, net_fmt),
                )?
            }
        };
        ensure_job_succeeded("sch_export", &response)?;
        if response.output_path.is_empty() && resolved.is_file() {
            response.output_path = vec![out_str.to_owned()];
        }
        Ok(proto::encode_typed_json(&response)?)
    }
}
