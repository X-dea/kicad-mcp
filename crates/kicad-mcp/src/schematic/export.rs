//! Schematic graphical, BOM, and netlist exports.

use std::{fs, path::Path};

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

use crate::{Session, session::ensure_job_succeeded};

/// Schematic export format.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub(crate) enum SchematicExportFormat {
    /// SVG files in `output_path` directory.
    Svg,
    /// PNG file (active sheet) or directory (all sheets); optional `dpi`.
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

/// Request payload for schematic graphical, BOM, and netlist exports.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct SchematicExportRequest {
    /// Active schematic handle.
    handle: String,
    /// Output directory (`svg`/multi-sheet `png`) or file path (relative to
    /// project).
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
        let extension = match format {
            SchematicExportFormat::Svg => Some("svg"),
            SchematicExportFormat::Png
                if !resolved
                    .extension()
                    .is_some_and(|e| e.eq_ignore_ascii_case("png")) =>
            {
                Some("png")
            }
            _ => None,
        };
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
            || ExportOutputs::prepare(&resolved, extension),
            |client, doc, outputs| {
                let path = &outputs.job_path;
                match format {
                    SchematicExportFormat::Svg => {
                        client.export_schematic_svg(doc, path, SchematicJobSheetMode::SjsmAllSheets)
                    }
                    SchematicExportFormat::Png => {
                        let mode = if extension.is_some() {
                            SchematicJobSheetMode::SjsmAllSheets
                        } else {
                            SchematicJobSheetMode::SjsmSingleSheet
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
        let files = outputs.finish(&response.output_path)?;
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

/// A fresh directory on the destination filesystem isolates this job from
/// stale files, even when KiCad reports only a directory or no paths at all.
struct ExportOutputs<'a> {
    directory: tempfile::TempDir,
    destination: &'a Path,
    extension: Option<&'static str>,
    job_path: String,
}

impl<'a> ExportOutputs<'a> {
    fn prepare(destination: &'a Path, extension: Option<&'static str>) -> Result<Self> {
        let parent = if extension.is_some() {
            destination
        } else {
            destination
                .parent()
                .context("expected an output filename")?
        };
        fs::create_dir_all(parent)?;
        let directory = tempfile::tempdir_in(parent)?;
        let mut path = directory.path().to_path_buf();
        if extension.is_none() {
            path.push(
                destination
                    .file_name()
                    .context("expected an output filename")?,
            );
        }
        let job_path = path
            .to_str()
            .context("output path must be valid UTF-8")?
            .to_owned();
        Ok(Self {
            directory,
            destination,
            extension,
            job_path,
        })
    }

    /// Validates the entire job before replacing individual files. If a later
    /// rename fails, the error reports how many files were already replaced.
    fn finish(self, reported: &[String]) -> Result<Vec<(String, u64)>> {
        let root = self.directory.path();
        let mut files = Vec::new();
        for entry in fs::read_dir(root)? {
            let entry = entry?;
            let path = entry.path();
            let expected = match self.extension {
                Some(ext) => path
                    .extension()
                    .is_some_and(|e| e.eq_ignore_ascii_case(ext)),
                None => path == Path::new(&self.job_path),
            };
            if !expected {
                continue;
            }
            ensure!(
                entry.file_type()?.is_file(),
                "expected a regular export file at {}",
                path.display()
            );
            let size = entry.metadata()?.len();
            ensure!(
                size > 0,
                "schematic export `{}` is empty (0 bytes)",
                path.display()
            );
            let destination = if self.extension.is_some() {
                self.destination.join(entry.file_name())
            } else {
                self.destination.to_owned()
            };
            ensure!(
                !destination.is_dir(),
                "export target is a directory: {}",
                destination.display()
            );
            let final_path = destination
                .to_str()
                .context("output path must be valid UTF-8")?
                .to_owned();
            files.push((path, final_path, size));
        }
        ensure!(
            !files.is_empty(),
            "sch_export produced no output files for `{}`",
            self.destination.display()
        );
        for name in reported.iter().filter(|s| !s.is_empty()) {
            let path = root.join(name);
            ensure!(
                path == root || files.iter().any(|(src, _, _)| src == &path),
                "missing or unexpected schematic export `{name}`"
            );
        }
        files.sort();
        let mut published = Vec::with_capacity(files.len());
        for (source, target, size) in files {
            fs::rename(&source, &target).with_context(|| {
                format!(
                    "could not install schematic export `{target}` after writing {} file(s)",
                    published.len()
                )
            })?;
            published.push((target, size));
        }
        Ok(published)
    }
}

#[cfg(test)]
mod tests {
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
    fn missing_and_empty_outputs_leave_the_previous_export_intact() {
        let dir = tempfile::tempdir().expect("destination");
        let path = dir.path().join("file.pdf");
        fs::write(&path, b"previous").expect("existing file");
        let outputs = ExportOutputs::prepare(&path, None).expect("prepare empty job");
        assert!(outputs.finish(&[]).is_err());
        let outputs = ExportOutputs::prepare(&path, None).expect("prepare PDF job");
        fs::write(&outputs.job_path, b"").expect("write blank");
        assert!(
            outputs
                .finish(&[])
                .expect_err("empty PDF")
                .to_string()
                .contains("0 bytes")
        );
        assert_eq!(fs::read(&path).expect("old export"), b"previous");
        let outputs = ExportOutputs::prepare(&path, None).expect("prepare replacement");
        fs::write(&outputs.job_path, b"current").expect("write replacement");
        let files = outputs
            .finish(&[])
            .expect("single file without a reported path");
        assert_eq!(files[0].1, 7);
        assert_eq!(fs::read(path).expect("new export"), b"current");
    }

    #[test]
    fn directory_exports_verify_only_the_current_sheets_and_all_reported_paths() {
        let dir = tempfile::tempdir().expect("destination");
        let path = dir.path();
        fs::write(path.join("old.svg"), b"old").expect("previous output");
        fs::write(path.join("empty.txt"), b"").expect("unrelated file");
        let prepare = || ExportOutputs::prepare(path, Some("svg")).expect("prepare SVG");
        assert!(prepare().finish(&[]).is_err());
        let outputs = prepare();
        fs::write(outputs.directory.path().join("new.svg"), b"new").expect("write sheet");
        assert!(
            outputs
                .finish(&["new.svg".into(), "missing.svg".into()])
                .is_err()
        );
        assert!(!path.join("new.svg").exists());
        for reported_dir in [true, false] {
            let outputs = prepare();
            let mut reported = Vec::new();
            if reported_dir {
                reported.push(outputs.job_path.clone());
            }
            let root = outputs.directory.path();
            fs::write(root.join("junk.txt"), b"").expect("unrelated file");
            fs::write(root.join("sheet.svg"), b"sheet").expect("write sheet");
            let files = outputs.finish(&reported).expect("verify SVG");
            assert_eq!(
                files,
                vec![(path.join("sheet.svg").to_string_lossy().into_owned(), 5)]
            );
        }
    }
}
