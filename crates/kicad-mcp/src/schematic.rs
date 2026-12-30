//! High-level schematic inspection, batched editing, pin remapping, ERC,
//! back-annotation, and export operations on [`crate::Session`].

use std::time::Duration;

use anyhow::{Context, Result, ensure};
use kicad_ipc_proto as proto;
use prost::Name;
use proto::kiapi::{
    common::{
        commands::{BackAnnotationReferenceMode, BackAnnotationSettings},
        types::{
            DocumentSpecifier, DocumentType, KiCadObjectType, SheetPath,
            document_specifier::Identifier,
        },
    },
    schematic::types::{
        GlobalLabel, HierarchicalLabel, Junction, LocalLabel, NoConnectMarker, SchematicField,
        SchematicLine, SchematicLineType, SchematicSymbolInstance, SheetInstance,
    },
};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{Session, default_true, rounded_mm};

mod annotations;
mod erc;
mod export;
mod symbols;

pub(crate) use annotations::{LabelSpec, SchematicTextSpec, WireSegmentSpec};
pub(crate) use export::SchematicExportRequest;
pub(crate) use symbols::{PinRemapRequest, PlaceSymbolSpec, SymbolMoveSpec};

/// Back-annotation reference reconciliation mode.
#[derive(Debug, Clone, Copy, Default, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum BackAnnotationRefMode {
    /// Update schematic references to match the PCB.
    #[default]
    UpdateReferences,
    /// Re-link footprints by matching references without renaming symbols.
    RelinkFootprints,
}

/// Request payload for back-annotating a schematic from an open PCB.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct SchematicSyncRequest {
    /// Active schematic handle.
    handle: String,
    /// Active PCB handle in the same project.
    pcb_handle: String,
    /// Propagate footprint changes (default `true`).
    #[serde(default = "default_true")]
    update_footprints: bool,
    /// Propagate value changes (default `true`).
    #[serde(default = "default_true")]
    update_values: bool,
    /// Propagate net name changes (default `true`).
    #[serde(default = "default_true")]
    update_net_names: bool,
    /// Propagate DNP/BOM attributes (default `false`).
    #[serde(default)]
    update_attributes: bool,
    /// Propagate custom fields (default `false`).
    #[serde(default)]
    update_other_fields: bool,
    /// Prefer unit swaps over renaming references (default `false`).
    #[serde(default)]
    prefer_unit_swaps: bool,
    /// Prefer pin swaps over net name edits (default `false`).
    #[serde(default)]
    prefer_pin_swaps: bool,
    /// Reference reconciliation mode (default `update_references`).
    #[serde(default)]
    reference_mode: BackAnnotationRefMode,
    /// Preview changes without mutating the schematic (default `false`).
    #[serde(default)]
    dry_run: bool,
    /// Include full KiCad sync report text (default `false`; always included on
    /// dry-run/warnings/errors).
    #[serde(default)]
    verbose: bool,
}

impl Session {
    /// Returns a compact, agent-friendly summary of the schematic: sheets,
    /// placed symbols, item counts, and net names.
    pub(crate) fn sch_summary(&mut self, handle: &str) -> Result<Value> {
        let doc = self.require_document(handle, DocumentType::DoctypeSchematic)?;
        let sheets = self.client()?.schematic_hierarchy(&doc)?;
        let items = self.client()?.get_items(
            &doc,
            &[
                KiCadObjectType::KotSchSymbol,
                KiCadObjectType::KotSchLine,
                KiCadObjectType::KotSchLabel,
                KiCadObjectType::KotSchGlobalLabel,
                KiCadObjectType::KotSchHierLabel,
                KiCadObjectType::KotSchJunction,
                KiCadObjectType::KotSchNoConnect,
            ],
        )?;
        let nets = self.client()?.schematic_netlist(&doc, &[])?;

        let mut symbols = Vec::new();
        let mut wire_count: usize = 0;
        let mut label_count: usize = 0;
        let mut junction_count: usize = 0;
        let mut no_connect_count: usize = 0;

        for item in &items {
            let type_name = proto::parse_any_type_name(&item.type_url)?;
            if type_name == SchematicSymbolInstance::full_name() {
                let sym: SchematicSymbolInstance = item.to_msg()?;
                let pos = sym.position.unwrap_or_default();
                let lib_id = sym
                    .lib_id
                    .as_ref()
                    .or_else(|| sym.definition.as_ref().and_then(|d| d.id.as_ref()))
                    .map(|id| format!("{}:{}", id.library_nickname, id.entry_name))
                    .unwrap_or_default();
                symbols.push(json!({
                    "id": sym.id.map(|i| i.value).unwrap_or_default(),
                    "reference": sch_field_text(sym.reference_field.as_ref()),
                    "unit": sym.unit.map_or(1, |u| u.unit),
                    "value": sch_field_text(sym.value_field.as_ref()),
                    "footprint": sch_field_text(sym.footprint_field.as_ref()),
                    "library_id": lib_id,
                    "x_mm": rounded_mm(pos.x_nm),
                    "y_mm": rounded_mm(pos.y_nm),
                    "orientation": sym.transform.map(|t| t.orientation().as_str_name()).unwrap_or("SSO_0"),
                }));
            } else if type_name == SchematicLine::full_name() {
                let line: SchematicLine = item.to_msg()?;
                if line.r#type() == SchematicLineType::SltWire {
                    wire_count = wire_count.saturating_add(1);
                }
            } else if type_name == LocalLabel::full_name()
                || type_name == GlobalLabel::full_name()
                || type_name == HierarchicalLabel::full_name()
            {
                label_count = label_count.saturating_add(1);
            } else if type_name == Junction::full_name() {
                junction_count = junction_count.saturating_add(1);
            } else if type_name == NoConnectMarker::full_name() {
                no_connect_count = no_connect_count.saturating_add(1);
            }
        }

        let mut sheet_paths = Vec::new();
        collect_sheet_summaries(&sheets, &mut sheet_paths);

        let mut net_names = nets.into_iter().map(|n| n.name).collect::<Vec<_>>();
        net_names.sort();

        let sheet_path = match &doc.identifier {
            Some(Identifier::SheetPath(sp)) if !sp.path_human_readable.is_empty() => {
                Some(sp.path_human_readable.as_str())
            }
            _ => None,
        };

        Ok(json!({
            "handle": handle,
            "sheet_path": sheet_path,
            "sheets": sheet_paths,
            "symbol_count": symbols.len(),
            "symbols": symbols,
            "wire_count": wire_count,
            "label_count": label_count,
            "junction_count": junction_count,
            "no_connect_count": no_connect_count,
            "net_count": net_names.len(),
            "nets": net_names,
        }))
    }

    /// Returns a session handle scoped to a specific sheet path.
    ///
    /// Accepts a human-readable path (e.g. `"/"`, `"/Power"`) or leaf sheet
    /// UUID from `sch_summary`, verifying the sheet exists in the hierarchy.
    /// The returned handle is a lightweight sheet view sharing the underlying
    /// schematic with its parent handle.
    pub(crate) fn sch_select_sheet(&mut self, handle: &str, sheet_path: &str) -> Result<Value> {
        let doc = self.require_document(handle, DocumentType::DoctypeSchematic)?;
        let parent_handle = self
            .root_handle_for(&doc)
            .unwrap_or_else(|| handle.to_owned());
        let sheets = self.client()?.schematic_hierarchy(&doc)?;
        let resolved_path = find_sheet_path(&sheets, sheet_path)
            .with_context(|| format!("sheet `{sheet_path}` not found in schematic hierarchy"))?;
        let sheet_path_hr = resolved_path.path_human_readable.clone();

        let scoped = DocumentSpecifier {
            r#type: DocumentType::DoctypeSchematic as i32,
            identifier: Some(Identifier::SheetPath(resolved_path)),
            project: doc.project,
        };
        let mut out = self.remember(scoped)?;
        if let Some(obj) = out.as_object_mut() {
            obj.insert("sheet_view".into(), Value::Bool(true));
            obj.insert("sheet_path".into(), Value::String(sheet_path_hr));
            obj.insert("parent_handle".into(), Value::String(parent_handle));
        }
        Ok(out)
    }

    /// Reads KiCad's computed electrical schematic nets.
    pub(crate) fn sch_netlist(&mut self, handle: &str) -> Result<Value> {
        let doc = self.require_document(handle, DocumentType::DoctypeSchematic)?;
        let nets = self.client()?.schematic_netlist(&doc, &[])?;
        let encoded = nets
            .iter()
            .map(proto::encode_typed_json)
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(Value::Array(encoded))
    }

    /// Updates the schematic directly from an open PCB in the same project via
    /// KiCad's native back-annotation command (`UpdateSchematicFromBoard`).
    pub(crate) fn sch_update_from_pcb(&mut self, req: SchematicSyncRequest) -> Result<Value> {
        self.write_gate()?;
        let schematic = self.require_document(&req.handle, DocumentType::DoctypeSchematic)?;
        let board = self.require_document(&req.pcb_handle, DocumentType::DoctypePcb)?;
        let reference_mode = match req.reference_mode {
            BackAnnotationRefMode::UpdateReferences => {
                BackAnnotationReferenceMode::BarmUpdateReferences
            }
            BackAnnotationRefMode::RelinkFootprints => {
                BackAnnotationReferenceMode::BarmRelinkFootprints
            }
        };
        let timeout = self.long_op_timeout(Duration::from_secs(60));
        let result = self.client()?.with_timeout(timeout, |client| {
            client.update_schematic_from_board(
                &schematic,
                &board,
                BackAnnotationSettings {
                    dry_run: req.dry_run,
                    update_footprints: req.update_footprints,
                    update_values: req.update_values,
                    update_net_names: req.update_net_names,
                    update_attributes: req.update_attributes,
                    update_other_fields: req.update_other_fields,
                    prefer_unit_swaps: req.prefer_unit_swaps,
                    prefer_pin_swaps: req.prefer_pin_swaps,
                    reference_mode: reference_mode as i32,
                },
            )
        })?;
        ensure!(
            result.error_count == 0,
            "back annotation reported {} error(s):\n{}",
            result.error_count,
            result.report
        );
        let mut out = json!({
            "error_count": result.error_count,
            "warning_count": result.warning_count,
            "change_count": result.change_count,
        });
        if (req.verbose || req.dry_run || result.warning_count > 0)
            && let Some(obj) = out.as_object_mut()
        {
            obj.insert("report".to_owned(), Value::String(result.report));
        }
        Ok(out)
    }
}

fn sch_field_text(field: Option<&SchematicField>) -> String {
    field
        .and_then(|f| f.text.as_ref())
        .map(|t| t.text.clone())
        .unwrap_or_default()
}

fn collect_sheet_summaries(sheets: &[SheetInstance], out: &mut Vec<Value>) {
    for sheet in sheets {
        let path_hr = sheet
            .path
            .as_ref()
            .map(|p| p.path_human_readable.as_str())
            .unwrap_or("/");
        let uuids: Vec<&str> = sheet
            .path
            .as_ref()
            .map(|p| p.path.iter().map(|u| u.value.as_str()).collect())
            .unwrap_or_default();
        out.push(json!({
            "path": path_hr,
            "uuids": uuids,
            "name": sheet.name,
            "filename": sheet.filename,
            "page_number": sheet.page_number,
        }));
        collect_sheet_summaries(&sheet.children, out);
    }
}

fn normalize_sheet_hr(path: &str) -> &str {
    let trimmed = path.trim_end_matches('/');
    if trimmed.is_empty() && path.starts_with('/') {
        "/"
    } else {
        trimmed
    }
}

fn find_sheet_path(sheets: &[SheetInstance], needle: &str) -> Option<SheetPath> {
    let norm_needle = normalize_sheet_hr(needle);
    if norm_needle.is_empty() {
        return None;
    }
    for sheet in sheets {
        if let Some(path) = &sheet.path {
            let hr_matches = normalize_sheet_hr(&path.path_human_readable) == norm_needle;
            let leaf_uuid_matches = path.path.last().is_some_and(|u| u.value == needle);
            if hr_matches || leaf_uuid_matches {
                return Some(path.clone());
            }
        }
        if let Some(found) = find_sheet_path(&sheet.children, needle) {
            return Some(found);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use proto::kiapi::common::types::Kiid;

    use super::*;

    #[test]
    fn find_sheet_path_normalizes_trailing_slashes_and_matches_leaf_uuid() {
        let root_id = Kiid {
            value: "root-uuid".into(),
        };
        let child_id = Kiid {
            value: "child-uuid".into(),
        };
        let tree = vec![SheetInstance {
            path: Some(SheetPath {
                path: vec![root_id.clone()],
                path_human_readable: "/".into(),
            }),
            children: vec![SheetInstance {
                path: Some(SheetPath {
                    path: vec![root_id, child_id],
                    path_human_readable: "/Power/".into(),
                }),
                ..Default::default()
            }],
            ..Default::default()
        }];

        assert_eq!(
            find_sheet_path(&tree, "/Power")
                .expect("match without trailing slash")
                .path_human_readable,
            "/Power/"
        );
        assert_eq!(
            find_sheet_path(&tree, "child-uuid")
                .expect("match leaf uuid")
                .path_human_readable,
            "/Power/"
        );
        assert_eq!(
            find_sheet_path(&tree, "root-uuid")
                .expect("match root uuid")
                .path_human_readable,
            "/"
        );
    }
}
