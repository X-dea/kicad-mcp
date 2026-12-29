//! Execution of KiCad IPC export jobs and long-operation timeouts.

use std::{path::Path, time::Duration};

use anyhow::{Context, Result, bail, ensure};
use kicad_ipc_client::Client;
use kicad_ipc_proto as proto;
use proto::kiapi::common::types::{DocumentSpecifier, DocumentType, JobStatus, RunJobResponse};

use super::Session;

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
    use std::fs;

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
}
