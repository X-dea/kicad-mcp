//! Execution of KiCad IPC export jobs, staged output verification, and
//! long-operation timeouts.

use std::{fs, path::Path, time::Duration};

use anyhow::{Context, Result, bail, ensure};
use kicad_ipc_client::Client;
use kicad_ipc_proto as proto;
use proto::kiapi::common::types::{DocumentSpecifier, DocumentType, JobStatus, RunJobResponse};

use super::Session;

/// Expected filesystem shape of an export destination.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ExportTargetKind {
    /// Single output file at the resolved destination path.
    File,
    /// Output directory receiving regular files matching `extension` (or all
    /// regular files when `extension` is `None`).
    Directory { extension: Option<&'static str> },
}

/// Validates that `raw_path`/`resolved` matches the file-vs-directory contract
/// of `format` before launching an export job or creating directories.
pub(crate) fn validate_export_target(
    operation: &str,
    format: &str,
    raw_path: &str,
    resolved: &Path,
    kind: ExportTargetKind,
) -> Result<()> {
    match kind {
        ExportTargetKind::File => {
            ensure!(
                !raw_path.ends_with('/') && !raw_path.ends_with('\\') && !resolved.is_dir(),
                "{operation} format `{format}` expects an output file path, not a directory (`{}`)",
                resolved.display()
            );
            ensure!(
                resolved.file_name().is_some(),
                "{operation} format `{format}` expects an output filename (`{}`)",
                resolved.display()
            );
        }
        ExportTargetKind::Directory { .. } => {
            ensure!(
                !resolved.is_file(),
                "{operation} format `{format}` expects an output directory, not an existing file (`{}`)",
                resolved.display()
            );
        }
    }
    Ok(())
}

/// A fresh directory on the destination filesystem isolates an export job from
/// stale files, even when KiCad reports only a directory or no paths at all.
pub(crate) struct ExportOutputs<'a> {
    directory: tempfile::TempDir,
    destination: &'a Path,
    kind: ExportTargetKind,
    job_path: String,
}

impl<'a> ExportOutputs<'a> {
    /// Creates a staging directory beside (for files) or inside (for
    /// directories) `destination` and returns the UTF-8 path to pass to KiCad.
    pub(crate) fn prepare(destination: &'a Path, kind: ExportTargetKind) -> Result<Self> {
        let parent = match kind {
            ExportTargetKind::Directory { .. } => destination,
            ExportTargetKind::File => destination
                .parent()
                .context("expected an output filename")?,
        };
        fs::create_dir_all(parent)?;
        let directory = tempfile::tempdir_in(parent)?;
        let mut path = directory.path().to_path_buf();
        if kind == ExportTargetKind::File {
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
            kind,
            job_path,
        })
    }

    /// Returns the staged path to pass to the KiCad export job.
    pub(crate) fn job_path(&self) -> &str {
        &self.job_path
    }

    /// Validates the entire job before replacing individual files. If a later
    /// rename fails, the error reports how many files were already replaced.
    pub(crate) fn finish(self, operation: &str, reported: &[String]) -> Result<Vec<(String, u64)>> {
        let root = self.directory.path();
        let mut files = Vec::new();
        for entry in fs::read_dir(root)? {
            let entry = entry?;
            let path = entry.path();
            let expected = match self.kind {
                ExportTargetKind::Directory {
                    extension: Some(ext),
                } => path
                    .extension()
                    .is_some_and(|e| e.eq_ignore_ascii_case(ext)),
                ExportTargetKind::Directory { extension: None } => entry.file_type()?.is_file(),
                ExportTargetKind::File => path == Path::new(&self.job_path),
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
                "{operation} output `{}` is empty (0 bytes)",
                path.display()
            );
            let destination = match self.kind {
                ExportTargetKind::Directory { .. } => self.destination.join(entry.file_name()),
                ExportTargetKind::File => self.destination.to_owned(),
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
            "{operation} produced no output files for `{}`",
            self.destination.display()
        );
        for name in reported.iter().filter(|s| !s.is_empty()) {
            let path = root.join(name);
            ensure!(
                path == root || files.iter().any(|(src, _, _)| src == &path),
                "missing or unexpected {operation} output `{name}`"
            );
        }
        files.sort();
        let mut published = Vec::with_capacity(files.len());
        for (source, target, size) in files {
            fs::rename(&source, &target).with_context(|| {
                format!(
                    "could not install {operation} output `{target}` after writing {} file(s)",
                    published.len()
                )
            })?;
            published.push((target, size));
        }
        Ok(published)
    }
}

impl Session {
    /// Runs one export job. Headless KiCad caches the first design it plots, so
    /// each headless job opens the saved design in its own short-lived process.
    ///
    /// Runs `prepare` (such as creating output directories) only after
    /// verifying the document is saved and opened so rejected exports leave no
    /// filesystem side effects. Returns the prepared resources alongside the
    /// response so callers can verify the job's files before releasing them.
    pub(crate) fn run_export_job<T>(
        &mut self,
        doc: &DocumentSpecifier,
        prepare: impl FnOnce() -> Result<T>,
        job: impl FnOnce(
            &mut Client,
            &DocumentSpecifier,
            &T,
        ) -> kicad_ipc_client::Result<RunJobResponse>,
    ) -> Result<(RunJobResponse, T)> {
        let timeout = self.long_op_timeout(Duration::from_secs(60));
        if !self.config.headless {
            let prepared = prepare()?;
            let response = self
                .client()?
                .with_timeout(timeout, |client| job(client, doc, &prepared))?;
            return Ok((response, prepared));
        }
        let path = self.doc_file_path(doc)?;
        let modified_state = self.document_modified_state(doc)?;
        ensure_headless_export_saved(&path, modified_state)?;
        let mut exporter = Client::launch(
            self.config.kicad_cli.as_deref(),
            "kicad-mcp-export",
            timeout,
        )?;
        let filename = path.to_str().context("document path must be valid UTF-8")?;
        let mut saved = exporter.open_document(filename, doc.r#type())?;
        if doc.r#type() == DocumentType::DoctypeSchematic || doc.identifier.is_some() {
            saved.identifier.clone_from(&doc.identifier);
        }
        let prepared = prepare()?;
        Ok((job(&mut exporter, &saved, &prepared)?, prepared))
    }

    /// Timeout for long-running IPC jobs (exports, sync, DRC/ERC, zone fills):
    /// respects `--timeout-ms` while ensuring at least `floor`.
    pub(crate) fn long_op_timeout(&self, floor: Duration) -> Duration {
        Duration::from_millis(self.config.timeout_ms).max(floor)
    }
}

/// Accepts completed jobs with success or warnings and reports other KiCad
/// statuses.
pub(crate) fn ensure_job_succeeded(operation: &str, response: &RunJobResponse) -> Result<()> {
    match response.status() {
        JobStatus::JsSuccess | JobStatus::JsWarning => Ok(()),
        other => bail!(
            "{operation} failed ({}): {}",
            other.as_str_name(),
            response.message
        ),
    }
}

fn ensure_headless_export_saved(path: &Path, modified_state: Option<bool>) -> Result<()> {
    ensure!(
        path.is_file(),
        "save the document with save_document before exporting `{}`",
        path.display()
    );
    match modified_state {
        Some(false) => Ok(()),
        Some(true) => bail!(
            "save the document with save_document before exporting `{}`",
            path.display()
        ),
        None => bail!(
            "cannot confirm saved state for `{}` (KiCad reported DMS_UNKNOWN); save the document with save_document before exporting",
            path.display()
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn headless_export_requires_existing_file_with_confirmed_unmodified_state() {
        let dir = tempfile::tempdir().expect("tempdir");
        let missing = dir.path().join("missing.kicad_pcb");
        assert!(ensure_headless_export_saved(&missing, Some(false)).is_err());

        let saved = dir.path().join("board.kicad_pcb");
        fs::write(&saved, "(kicad_pcb)").expect("write fixture");
        assert!(ensure_headless_export_saved(&saved, Some(false)).is_ok());

        let dirty_err = ensure_headless_export_saved(&saved, Some(true))
            .expect_err("modified document must be rejected");
        assert!(dirty_err.to_string().contains("save_document"));

        let unknown_err = ensure_headless_export_saved(&saved, None)
            .expect_err("unknown modified state must fail closed");
        assert!(unknown_err.to_string().contains("DMS_UNKNOWN"));
        assert!(unknown_err.to_string().contains("save_document"));
    }

    #[test]
    fn validate_export_target_rejects_file_and_directory_mismatches() {
        let dir = tempfile::tempdir().expect("tempdir");
        let existing_dir = dir.path().join("subdir");
        fs::create_dir(&existing_dir).expect("create subdir");
        let existing_file = dir.path().join("file.bin");
        fs::write(&existing_file, b"ok").expect("create file");

        assert!(
            validate_export_target(
                "pcb_export",
                "png",
                "subdir/",
                &dir.path().join("subdir"),
                ExportTargetKind::File,
            )
            .expect_err("trailing slash on file format")
            .to_string()
            .contains("output file path")
        );
        assert!(
            validate_export_target(
                "pcb_export",
                "png",
                "subdir",
                &existing_dir,
                ExportTargetKind::File,
            )
            .expect_err("existing dir on file format")
            .to_string()
            .contains("output file path")
        );
        assert!(
            validate_export_target(
                "pcb_export",
                "gerbers",
                "file.bin",
                &existing_file,
                ExportTargetKind::Directory { extension: None },
            )
            .expect_err("existing file on directory format")
            .to_string()
            .contains("output directory")
        );
        assert!(
            validate_export_target(
                "pcb_export",
                "png",
                "out/board.png",
                &dir.path().join("out/board.png"),
                ExportTargetKind::File,
            )
            .is_ok()
        );
        assert!(
            validate_export_target(
                "pcb_export",
                "gerbers",
                "out/gerbers",
                &dir.path().join("out/gerbers"),
                ExportTargetKind::Directory { extension: None },
            )
            .is_ok()
        );
    }

    #[test]
    fn missing_and_empty_outputs_leave_the_previous_export_intact() {
        let dir = tempfile::tempdir().expect("destination");
        let path = dir.path().join("file.pdf");
        fs::write(&path, b"previous").expect("existing file");
        let outputs = ExportOutputs::prepare(&path, ExportTargetKind::File).expect("prepare empty");
        assert!(outputs.finish("sch_export", &[]).is_err());
        let outputs = ExportOutputs::prepare(&path, ExportTargetKind::File).expect("prepare PDF");
        fs::write(outputs.job_path(), b"").expect("write blank");
        assert!(
            outputs
                .finish("sch_export", &[])
                .expect_err("empty PDF")
                .to_string()
                .contains("0 bytes")
        );
        assert_eq!(fs::read(&path).expect("old export"), b"previous");
        let outputs =
            ExportOutputs::prepare(&path, ExportTargetKind::File).expect("prepare replacement");
        fs::write(outputs.job_path(), b"current").expect("write replacement");
        let files = outputs
            .finish("sch_export", &[])
            .expect("single file without a reported path");
        assert_eq!(files[0].1, 7);
        assert_eq!(fs::read(path).expect("new export"), b"current");
    }

    #[test]
    fn directory_exports_verify_filtered_and_mixed_extension_outputs() {
        let dir = tempfile::tempdir().expect("destination");
        let path = dir.path();
        fs::write(path.join("old.svg"), b"old").expect("previous output");
        fs::write(path.join("empty.txt"), b"").expect("unrelated file");
        let prepare_svg = || {
            ExportOutputs::prepare(
                path,
                ExportTargetKind::Directory {
                    extension: Some("svg"),
                },
            )
            .expect("prepare SVG")
        };
        assert!(prepare_svg().finish("sch_export", &[]).is_err());
        let outputs = prepare_svg();
        fs::write(outputs.directory.path().join("new.svg"), b"new").expect("write sheet");
        assert!(
            outputs
                .finish("sch_export", &["new.svg".into(), "missing.svg".into()])
                .is_err()
        );
        assert!(!path.join("new.svg").exists());
        for reported_dir in [true, false] {
            let outputs = prepare_svg();
            let mut reported = Vec::new();
            if reported_dir {
                reported.push(outputs.job_path().to_owned());
            }
            let root = outputs.directory.path();
            fs::write(root.join("junk.txt"), b"").expect("unrelated file");
            fs::write(root.join("sheet.svg"), b"sheet").expect("write sheet");
            let files = outputs.finish("sch_export", &reported).expect("verify SVG");
            assert_eq!(
                files,
                vec![(path.join("sheet.svg").to_string_lossy().into_owned(), 5)]
            );
        }

        // Unfiltered directory exports (e.g. Gerbers/drill) publish all
        // non-empty files regardless of extension.
        let gerber_dir = dir.path().join("gerbers");
        let outputs =
            ExportOutputs::prepare(&gerber_dir, ExportTargetKind::Directory { extension: None })
                .expect("prepare gerbers");
        fs::write(outputs.directory.path().join("board-F_Cu.gtl"), b"G04*").expect("gtl");
        fs::write(outputs.directory.path().join("board-job.gbrjob"), b"{}").expect("gbrjob");
        let files = outputs.finish("pcb_export", &[]).expect("verify gerbers");
        assert_eq!(
            files,
            vec![
                (
                    gerber_dir
                        .join("board-F_Cu.gtl")
                        .to_string_lossy()
                        .into_owned(),
                    4
                ),
                (
                    gerber_dir
                        .join("board-job.gbrjob")
                        .to_string_lossy()
                        .into_owned(),
                    2
                ),
            ]
        );
    }
}
