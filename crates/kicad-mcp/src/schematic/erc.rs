//! Schematic electrical rules check (ERC) via KiCad IPC.

use std::time::Duration;

use anyhow::Result;
use kicad_ipc_proto as proto;
use proto::kiapi::{
    common::types::{DocumentType, RuleSeverity},
    schematic::{ErcMarker, tasks::ErcTaskResult},
};
use serde_json::{Value, json};

use crate::{Session, rounded_mm, session::rule_severity_str};

impl Session {
    /// Runs schematic ERC on the live in-memory schematic via KiCad's native
    /// IPC task API (`StartErcTask` → `GetErcTaskResult`).
    pub(crate) fn sch_erc(&mut self, handle: &str) -> Result<Value> {
        let doc = self.require_document(handle, DocumentType::DoctypeSchematic)?;
        let unsaved_changes = self.document_modified_state(&doc)?;
        let timeout = self.long_op_timeout(Duration::from_secs(60));
        let result = self.client()?.run_erc(&doc, timeout)?;
        Ok(format_ipc_erc_report(&result, unsaved_changes))
    }
}

fn format_ipc_erc_report(result: &ErcTaskResult, unsaved_changes: Option<bool>) -> Value {
    let mut violations = Vec::new();
    let mut error_count: usize = 0;
    let mut warning_count: usize = 0;

    for marker in &result.violations {
        if marker.excluded {
            continue;
        }
        match marker.severity() {
            RuleSeverity::RsError => error_count = error_count.saturating_add(1),
            RuleSeverity::RsWarning => warning_count = warning_count.saturating_add(1),
            _ => {}
        }
        violations.push(format_erc_marker(marker));
    }

    json!({
        "violation_count": violations.len(),
        "error_count": error_count,
        "warning_count": warning_count,
        "ignored_count": result.ignored_count,
        "excluded_count": result.excluded_count,
        "unsaved_changes": unsaved_changes,
        "violations": violations,
    })
}

fn format_erc_marker(marker: &ErcMarker) -> Value {
    let pos = marker.position.unwrap_or_default();
    let items = marker
        .items
        .iter()
        .map(|k| k.value.as_str())
        .collect::<Vec<_>>();
    let sheet = marker
        .sheet_specific_path
        .as_ref()
        .or(marker.main_item_sheet_path.as_ref())
        .map(|p| p.path_human_readable.as_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("/");
    let mut obj = serde_json::Map::new();
    obj.insert("type".into(), json!(marker.error_type().as_str_name()));
    obj.insert(
        "severity".into(),
        json!(rule_severity_str(marker.severity())),
    );
    obj.insert("description".into(), json!(marker.description));
    obj.insert("sheet".into(), json!(sheet));
    obj.insert("x_mm".into(), json!(rounded_mm(pos.x_nm)));
    obj.insert("y_mm".into(), json!(rounded_mm(pos.y_nm)));
    if !items.is_empty() {
        obj.insert("items".into(), json!(items));
    }
    Value::Object(obj)
}

#[cfg(test)]
mod tests {
    use proto::kiapi::common::types::{SheetPath, Vector2};

    use super::*;

    #[test]
    fn format_ipc_erc_report_counts_active_errors_warnings_and_skips_excluded() {
        let report = format_ipc_erc_report(
            &ErcTaskResult {
                violations: vec![
                    ErcMarker {
                        severity: RuleSeverity::RsError as i32,
                        description: "Pin not connected".into(),
                        sheet_specific_path: Some(SheetPath {
                            path: Vec::new(),
                            path_human_readable: "/Power/".into(),
                        }),
                        position: Some(Vector2 {
                            x_nm: 5_080_000,
                            y_nm: 2_540_000,
                        }),
                        ..Default::default()
                    },
                    ErcMarker {
                        severity: RuleSeverity::RsWarning as i32,
                        description: "Label not connected".into(),
                        ..Default::default()
                    },
                    ErcMarker {
                        severity: RuleSeverity::RsError as i32,
                        description: "Excluded ERC".into(),
                        excluded: true,
                        ..Default::default()
                    },
                ],
                ignored_count: 1,
                excluded_count: 1,
            },
            Some(true),
        );

        assert!(report.get("source").is_none());
        assert_eq!(report["violation_count"], json!(2));
        assert_eq!(report["error_count"], json!(1));
        assert_eq!(report["warning_count"], json!(1));
        assert_eq!(report["ignored_count"], json!(1));
        assert_eq!(report["excluded_count"], json!(1));
        assert_eq!(report["violations"][0]["sheet"], json!("/Power/"));
    }
}
