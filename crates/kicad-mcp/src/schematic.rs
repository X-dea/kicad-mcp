//! High-level schematic inspection, batched editing, pin remapping, ERC,
//! back-annotation, and export operations on [`crate::Session`].

use std::{
    collections::{HashMap, hash_map::Entry},
    time::Duration,
};

use anyhow::{Context, Result, bail, ensure};
use kicad_ipc_proto as proto;
use prost::Name;
use proto::kiapi::{
    common::{
        commands::{BackAnnotationReferenceMode, BackAnnotationSettings},
        types::{
            DocumentSpecifier, DocumentType, KiCadObjectType, Kiid, PageOrientation, PageSettings,
            PageSize, SheetPath, document_specifier::Identifier,
        },
    },
    schematic::types::{
        GlobalLabel, HierarchicalLabel, Junction, LocalLabel, NoConnectMarker, SchematicField,
        SchematicLine, SchematicLineType, SchematicNet, SchematicNetSheetContents,
        SchematicSymbolInstance, SheetInstance,
    },
};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{Session, default_true, kiid_str, rounded_mm};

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
    /// Returns a compact, agent-friendly summary of the schematic: sheet
    /// entries (each with its own `page`, `symbol_count`, and `symbols`),
    /// aggregate item counts, and net names.
    ///
    /// When `handle` is scoped to one sheet via `sch_select_sheet`, `sheets`,
    /// counts, and `nets` are all scoped to that sheet.
    pub(crate) fn sch_summary(&mut self, handle: &str) -> Result<Value> {
        let doc = self.require_document(handle, DocumentType::DoctypeSchematic)?;
        let hierarchy = self.client()?.schematic_hierarchy(&doc)?;
        let target_sheets = select_summary_sheets(&hierarchy, &doc)?;

        let mut sheet_summaries = Vec::with_capacity(target_sheets.len());
        let mut total_symbol_count: usize = 0;
        let mut wire_count: usize = 0;
        let mut label_count: usize = 0;
        let mut junction_count: usize = 0;
        let mut no_connect_count: usize = 0;

        for sheet in &target_sheets {
            let sheet_doc = match sheet.path.as_ref() {
                Some(path) => DocumentSpecifier {
                    identifier: Some(Identifier::SheetPath(path.clone())),
                    ..doc.clone()
                },
                None => doc.clone(),
            };
            let page = summarize_page_settings(&self.client()?.page_settings(&sheet_doc)?);

            let items = self.client()?.get_items(
                &sheet_doc,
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

            let mut symbols = Vec::new();
            for item in &items {
                let type_name = proto::parse_any_type_name(&item.type_url)?;
                if type_name == SchematicSymbolInstance::full_name() {
                    let sym: SchematicSymbolInstance = item.to_msg()?;
                    symbols.push(summarize_sheet_symbol(&sym));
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

            total_symbol_count = total_symbol_count.saturating_add(symbols.len());
            sheet_summaries.push(format_sheet_summary(sheet, page, symbols));
        }

        let nets = self.client()?.schematic_netlist(&doc, &[])?;
        let selected_uuid_path = match &doc.identifier {
            Some(Identifier::SheetPath(sp)) if !sp.path.is_empty() => Some(sp.path.as_slice()),
            _ => None,
        };
        let mut net_names = nets
            .into_iter()
            .filter(|net| match selected_uuid_path {
                Some(wanted) => net
                    .sheets
                    .iter()
                    .any(|s| s.path.as_ref().is_some_and(|p| p.path == wanted)),
                None => true,
            })
            .map(|n| n.name)
            .collect::<Vec<_>>();
        net_names.sort();

        let sheet_path = resolved_summary_sheet_path(&doc, &target_sheets);

        Ok(json!({
            "handle": handle,
            "sheet_path": sheet_path,
            "sheets": sheet_summaries,
            "symbol_count": total_symbol_count,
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

    /// Lists distinct `reference.pin` names per net and sheet instance.
    /// Compact output uses the same paths as `sch_summary` and fails if a
    /// child path cannot be resolved. Verbose output preserves the original
    /// protobuf `SheetPath` and all connected item UUIDs alongside the pins.
    pub(crate) fn sch_netlist(&mut self, handle: &str, verbose: bool) -> Result<Value> {
        let doc = self.require_document(handle, DocumentType::DoctypeSchematic)?;
        let nets = self.client()?.schematic_netlist(&doc, &[])?;
        let mut by_sheet: HashMap<&[Kiid], HashMap<String, String>> = HashMap::new();
        let mut needs_hierarchy = false;
        for net in &nets {
            for sheet in &net.sheets {
                let path = sheet.path.as_ref().context("net sheet has no path")?;
                needs_hierarchy |= path.path.len() > 1 && path.path_human_readable.is_empty();
                if let Entry::Vacant(entry) = by_sheet.entry(path.path.as_slice()) {
                    entry.insert(self.sheet_pin_names(&doc, path)?);
                }
            }
        }
        let mut sheet_paths = HashMap::new();
        if !verbose && needs_hierarchy {
            collect_sheet_paths(self.client()?.schematic_hierarchy(&doc)?, &mut sheet_paths);
        }
        let mut encoded = Vec::with_capacity(nets.len());
        for net in &nets {
            encoded.push(format_netlist_entry(net, &by_sheet, &sheet_paths, verbose)?);
        }
        Ok(Value::Array(encoded))
    }

    fn sheet_pin_names(
        &mut self,
        doc: &DocumentSpecifier,
        path: &SheetPath,
    ) -> Result<HashMap<String, String>> {
        let sheet = DocumentSpecifier {
            identifier: Some(Identifier::SheetPath(path.clone())),
            ..doc.clone()
        };
        let mut pins = HashMap::new();
        for item in self
            .client()?
            .get_items(&sheet, &[KiCadObjectType::KotSchSymbol])?
        {
            let sym: SchematicSymbolInstance = item.to_msg()?;
            let reference = sch_field_text(sym.reference_field.as_ref());
            symbols::visit_active_pins(&sym, sym.definition.as_ref(), |pin| {
                if let Some(id) = pin.id
                    && !id.value.is_empty()
                {
                    pins.insert(id.value, format!("{reference}.{}", pin.number));
                }
            })?;
        }
        Ok(pins)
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

// Repeated subsheets can share a leaf UUID under different parent instances.
fn collect_sheet_paths(sheets: Vec<SheetInstance>, out: &mut HashMap<Vec<Kiid>, String>) {
    for sheet in sheets {
        if let Some(path) = sheet.path
            && !path.path_human_readable.is_empty()
        {
            out.insert(path.path, path.path_human_readable);
        }
        collect_sheet_paths(sheet.children, out);
    }
}

fn format_netlist_entry(
    net: &SchematicNet,
    by_sheet: &HashMap<&[Kiid], HashMap<String, String>>,
    sheet_paths: &HashMap<Vec<Kiid>, String>,
    verbose: bool,
) -> Result<Value> {
    if verbose {
        let mut row = proto::encode_typed_json(net)?;
        if let Some(sheets) = row.get_mut("sheets").and_then(Value::as_array_mut) {
            for (sheet, output) in net.sheets.iter().zip(sheets) {
                let names = resolved_sheet_pins(sheet, by_sheet)?;
                output
                    .as_object_mut()
                    .context("invalid net sheet")?
                    .insert("pins".into(), json!(names));
            }
        }
        return Ok(row);
    }

    let mut sheets = Vec::with_capacity(net.sheets.len());
    for sheet in &net.sheets {
        let path = sheet.path.as_ref().context("net sheet has no path")?;
        let path_hr = match path.path_human_readable.as_str() {
            "" if path.path.len() == 1 => "/",
            "" => sheet_paths.get(&path.path).with_context(|| {
                format!(
                    "cannot resolve sheet path for net `{}`. Enable `verbose` to inspect sheet UUIDs",
                    net.name
                )
            })?,
            name => name,
        };
        let names = resolved_sheet_pins(sheet, by_sheet)?;
        sheets.push(json!({
            "path": path_hr,
            "pins": names,
        }));
    }
    Ok(json!({
        "name": net.name,
        "sheets": sheets,
    }))
}

fn resolved_sheet_pins<'a>(
    sheet: &SchematicNetSheetContents,
    by_sheet: &'a HashMap<&[Kiid], HashMap<String, String>>,
) -> Result<Vec<&'a str>> {
    let path = sheet.path.as_ref().context("net sheet has no path")?;
    let pins = by_sheet
        .get(path.path.as_slice())
        .context("missing cached sheet pin map")?;
    let mut names = sheet
        .items
        .iter()
        .filter_map(|id| pins.get(&id.value).map(String::as_str))
        .collect::<Vec<_>>();
    names.sort_unstable();
    // Each unit can contribute a different item UUID for the same physical pin.
    names.dedup();
    Ok(names)
}

fn sch_field_text(field: Option<&SchematicField>) -> String {
    field
        .and_then(|f| f.text.as_ref())
        .map(|t| t.text.clone())
        .unwrap_or_default()
}

fn sch_field_pos_mm(field: Option<&SchematicField>) -> Option<Value> {
    let pos = field?.text.as_ref()?.position?;
    Some(json!({
        "x_mm": rounded_mm(pos.x_nm),
        "y_mm": rounded_mm(pos.y_nm),
    }))
}

fn insert_field_positions(entry: &mut Value, sym: &SchematicSymbolInstance) {
    let Some(map) = entry.as_object_mut() else {
        return;
    };
    if let Some(pos) = sch_field_pos_mm(sym.reference_field.as_ref()) {
        map.insert("ref_pos_mm".to_owned(), pos);
    }
    if let Some(pos) = sch_field_pos_mm(sym.value_field.as_ref()) {
        map.insert("val_pos_mm".to_owned(), pos);
    }
}

fn summarize_page_settings(page: &PageSettings) -> Value {
    let size = page.page_size();
    let orientation = page.orientation();
    let mut out = json!({
        "size": size.as_str_name(),
        "orientation": orientation.as_str_name(),
    });
    if let Some(map) = out.as_object_mut() {
        if let Some((width_mm, height_mm)) = page_dimensions_mm(page) {
            map.insert("width_mm".to_owned(), json!(width_mm));
            map.insert("height_mm".to_owned(), json!(height_mm));
        }
        if !page.drawing_sheet.is_empty() {
            map.insert("drawing_sheet".to_owned(), json!(page.drawing_sheet));
        }
    }
    out
}

fn page_dimensions_mm(page: &PageSettings) -> Option<(f64, f64)> {
    if page.page_size() == PageSize::PsUser {
        let user = page.user_page_size?;
        return Some((rounded_mm(user.x_nm), rounded_mm(user.y_nm)));
    }
    // Standard KiCad sheet sizes in landscape orientation (width_mm,
    // height_mm).
    let (w, h) = match page.page_size() {
        PageSize::PsA5 => (210.0, 148.0),
        PageSize::PsA4 => (297.0, 210.0),
        PageSize::PsA3 => (420.0, 297.0),
        PageSize::PsA2 => (594.0, 420.0),
        PageSize::PsA1 => (841.0, 594.0),
        PageSize::PsA0 => (1189.0, 841.0),
        PageSize::PsAnsiA | PageSize::PsUsLetter => (279.4, 215.9),
        PageSize::PsAnsiB | PageSize::PsUsLedger => (431.8, 279.4),
        PageSize::PsAnsiC => (558.8, 431.8),
        PageSize::PsAnsiD => (863.6, 558.8),
        PageSize::PsAnsiE => (1117.6, 863.6),
        PageSize::PsGerber => (812.8, 812.8),
        PageSize::PsUsLegal => (355.6, 215.9),
        PageSize::PsUnknown | PageSize::PsUser => return None,
    };
    if page.orientation() == PageOrientation::PoPortrait {
        Some((h, w))
    } else {
        Some((w, h))
    }
}

fn summarize_sheet_symbol(sym: &SchematicSymbolInstance) -> Value {
    let pos = sym.position.unwrap_or_default();
    let lib_id = sym
        .lib_id
        .as_ref()
        .or_else(|| sym.definition.as_ref().and_then(|d| d.id.as_ref()))
        .map(|id| format!("{}:{}", id.library_nickname, id.entry_name))
        .unwrap_or_default();
    let mut entry = json!({
        "id": kiid_str(sym.id.as_ref()),
        "reference": sch_field_text(sym.reference_field.as_ref()),
        "unit": sym.unit.map_or(1, |u| u.unit),
        "value": sch_field_text(sym.value_field.as_ref()),
        "footprint": sch_field_text(sym.footprint_field.as_ref()),
        "library_id": lib_id,
        "x_mm": rounded_mm(pos.x_nm),
        "y_mm": rounded_mm(pos.y_nm),
        "orientation": sym.transform.map(|t| t.orientation().as_str_name()).unwrap_or("SSO_0"),
    });
    insert_field_positions(&mut entry, sym);
    entry
}

fn flatten_sheets<'a>(sheets: &'a [SheetInstance], out: &mut Vec<&'a SheetInstance>) {
    for sheet in sheets {
        out.push(sheet);
        flatten_sheets(&sheet.children, out);
    }
}

fn select_summary_sheets<'a>(
    hierarchy: &'a [SheetInstance],
    doc: &DocumentSpecifier,
) -> Result<Vec<&'a SheetInstance>> {
    let mut flat = Vec::new();
    flatten_sheets(hierarchy, &mut flat);
    ensure!(!flat.is_empty(), "schematic hierarchy returned no sheets");
    let Some(Identifier::SheetPath(selected)) = &doc.identifier else {
        return Ok(flat);
    };
    let matched = flat.into_iter().find(|sheet| {
        let Some(path) = sheet.path.as_ref() else {
            return false;
        };
        if !selected.path.is_empty() {
            path.path == selected.path
        } else {
            normalize_sheet_hr(&path.path_human_readable)
                == normalize_sheet_hr(&selected.path_human_readable)
        }
    });
    match matched {
        Some(sheet) => Ok(vec![sheet]),
        None => bail!(
            "selected sheet `{}` not found in schematic hierarchy",
            selected.path_human_readable
        ),
    }
}

fn resolved_summary_sheet_path<'a>(
    doc: &'a DocumentSpecifier,
    target_sheets: &[&'a SheetInstance],
) -> Option<&'a str> {
    let Identifier::SheetPath(sp) = doc.identifier.as_ref()? else {
        return None;
    };
    target_sheets
        .first()
        .and_then(|sheet| sheet.path.as_ref())
        .map(|path| path.path_human_readable.as_str())
        .filter(|path| !path.is_empty())
        .or_else(|| (!sp.path_human_readable.is_empty()).then_some(sp.path_human_readable.as_str()))
}

fn format_sheet_summary(sheet: &SheetInstance, page: Value, symbols: Vec<Value>) -> Value {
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
    json!({
        "path": path_hr,
        "uuids": uuids,
        "name": sheet.name,
        "filename": sheet.filename,
        "page_number": sheet.page_number,
        "page": page,
        "symbol_count": symbols.len(),
        "symbols": symbols,
    })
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
    use super::*;

    #[test]
    fn format_netlist_entry_defaults_to_compact_paths_and_pins_with_verbose_opt_in() {
        let sheet_key = ["root", "power"].map(kiid);
        let net = SchematicNet {
            name: "/VOUT".into(),
            sheets: vec![SchematicNetSheetContents {
                path: Some(SheetPath {
                    path: sheet_key.to_vec(),
                    path_human_readable: "/Power/".into(),
                }),
                items: ["wire-1", "pin-r2-1", "pin-r1-2"].map(kiid).into(),
            }],
        };
        let mut sheet_pins = HashMap::new();
        sheet_pins.insert("pin-r1-2".into(), "R1.2".into());
        sheet_pins.insert("pin-r2-1".into(), "R2.1".into());
        let mut by_sheet = HashMap::new();
        by_sheet.insert(sheet_key.as_slice(), sheet_pins);
        let paths = HashMap::new();

        let compact =
            format_netlist_entry(&net, &by_sheet, &paths, false).expect("compact netlist");
        assert_eq!(compact["name"], "/VOUT");
        assert_eq!(compact["sheets"][0]["path"], "/Power/");
        assert_eq!(compact["sheets"][0]["pins"], json!(["R1.2", "R2.1"]));
        assert!(compact["sheets"][0].get("items").is_none());

        let verbose = format_netlist_entry(&net, &by_sheet, &paths, true).expect("verbose netlist");
        assert_eq!(verbose["name"], "/VOUT");
        assert_eq!(verbose["sheets"][0]["pins"], json!(["R1.2", "R2.1"]));
        assert_eq!(
            verbose["sheets"][0]["items"]
                .as_array()
                .expect("raw item UUIDs")
                .len(),
            3
        );
        assert!(verbose["sheets"][0]["path"]["path"].is_array());
    }

    #[test]
    fn compact_netlist_resolves_repeated_subsheets_by_the_full_uuid_path() {
        let a = ["root", "A", "shared"].map(kiid);
        let b = ["root", "B", "shared"].map(kiid);
        let branch = |ids: &[Kiid], name: &str| SheetInstance {
            path: Some(SheetPath {
                path: ids[..2].to_vec(),
                path_human_readable: format!("/{name}/"),
            }),
            children: vec![SheetInstance {
                path: Some(SheetPath {
                    path: ids.to_vec(),
                    path_human_readable: format!("/{name}/Power/"),
                }),
                ..Default::default()
            }],
            ..Default::default()
        };
        let mut paths = HashMap::new();
        collect_sheet_paths(vec![branch(&a, "A"), branch(&b, "B")], &mut paths);
        let net = SchematicNet {
            name: "GND".into(),
            sheets: vec![net_sheet(&a, &["pin"]), net_sheet(&b, &["pin"])],
        };
        let pins = HashMap::from([
            (a.as_slice(), HashMap::from([("pin".into(), "U1.8".into())])),
            (b.as_slice(), HashMap::from([("pin".into(), "U2.8".into())])),
        ]);
        let compact = format_netlist_entry(&net, &pins, &paths, false).expect("compact netlist");
        assert_eq!(
            compact["sheets"],
            json!([
                {"path": "/A/Power/", "pins": ["U1.8"]},
                {"path": "/B/Power/", "pins": ["U2.8"]}
            ])
        );
    }

    #[test]
    fn compact_netlist_never_labels_an_unresolved_child_as_root() {
        let ids = ["root", "child"].map(kiid);
        let net = SchematicNet {
            name: "GND".into(),
            sheets: vec![net_sheet(&ids, &[])],
        };
        let pins = HashMap::from([(ids.as_slice(), HashMap::new())]);
        let paths = HashMap::new();
        assert!(format_netlist_entry(&net, &pins, &paths, false).is_err());
        let verbose = format_netlist_entry(&net, &pins, &paths, true).expect("raw sheet path");
        assert_eq!(verbose["sheets"][0]["path"]["path"][1]["value"], "child");
    }

    #[test]
    fn shared_pins_appear_once_per_sheet_without_losing_verbose_item_ids() {
        let root = [kiid("root")];
        let net = SchematicNet {
            name: "+12V".into(),
            sheets: vec![net_sheet(&root, &["unit-a", "unit-b"])],
        };
        let pins = HashMap::from([
            ("unit-a".into(), "U201.8".into()),
            ("unit-b".into(), "U201.8".into()),
        ]);
        let by_sheet = HashMap::from([(root.as_slice(), pins)]);
        let paths = HashMap::new();
        let compact =
            format_netlist_entry(&net, &by_sheet, &paths, false).expect("compact netlist");
        assert_eq!(compact["sheets"][0]["path"], "/");
        assert_eq!(compact["sheets"][0]["pins"], json!(["U201.8"]));
        let verbose = format_netlist_entry(&net, &by_sheet, &paths, true).expect("verbose netlist");
        assert_eq!(verbose["sheets"][0]["pins"], json!(["U201.8"]));
        assert_eq!(
            verbose["sheets"][0]["items"],
            json!([{"value": "unit-a"}, {"value": "unit-b"}])
        );
    }

    fn kiid(value: &str) -> Kiid {
        Kiid {
            value: value.into(),
        }
    }

    fn net_sheet(path: &[Kiid], items: &[&str]) -> SchematicNetSheetContents {
        SchematicNetSheetContents {
            path: Some(SheetPath {
                path: path.to_vec(),
                ..Default::default()
            }),
            items: items.iter().copied().map(kiid).collect(),
        }
    }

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

    #[test]
    fn summarize_page_settings_resolves_standard_portrait_user_and_unknown_pages() {
        let a4_landscape = PageSettings {
            page_size: PageSize::PsA4 as i32,
            orientation: PageOrientation::PoLandscape as i32,
            ..Default::default()
        };
        assert_eq!(
            summarize_page_settings(&a4_landscape),
            json!({
                "size": "PS_A4",
                "orientation": "PO_LANDSCAPE",
                "width_mm": 297.0,
                "height_mm": 210.0,
            })
        );

        let a4_portrait = PageSettings {
            page_size: PageSize::PsA4 as i32,
            orientation: PageOrientation::PoPortrait as i32,
            drawing_sheet: "custom.kicad_wks".into(),
            ..Default::default()
        };
        assert_eq!(
            summarize_page_settings(&a4_portrait),
            json!({
                "size": "PS_A4",
                "orientation": "PO_PORTRAIT",
                "width_mm": 210.0,
                "height_mm": 297.0,
                "drawing_sheet": "custom.kicad_wks",
            })
        );

        let user = PageSettings {
            page_size: PageSize::PsUser as i32,
            user_page_size: Some(proto::kiapi::common::types::Vector2 {
                x_nm: 320_000_000,
                y_nm: 180_000_000,
            }),
            orientation: PageOrientation::PoPortrait as i32,
            ..Default::default()
        };
        assert_eq!(
            summarize_page_settings(&user),
            json!({
                "size": "PS_USER",
                "orientation": "PO_PORTRAIT",
                "width_mm": 320.0,
                "height_mm": 180.0,
            })
        );

        let unknown = PageSettings::default();
        assert_eq!(
            summarize_page_settings(&unknown),
            json!({
                "size": "PS_UNKNOWN",
                "orientation": "PO_UNKNOWN",
            })
        );
    }

    #[test]
    fn select_summary_sheets_scopes_repeated_subsheets_by_full_uuid_path() {
        let root_id = kiid("root");
        let a_id = kiid("ch-a");
        let b_id = kiid("ch-b");
        let tree = vec![SheetInstance {
            path: Some(SheetPath {
                path: vec![root_id.clone()],
                path_human_readable: "/".into(),
            }),
            name: "root".into(),
            filename: "root.kicad_sch".into(),
            children: vec![
                SheetInstance {
                    path: Some(SheetPath {
                        path: vec![root_id.clone(), a_id.clone()],
                        path_human_readable: "/ChannelA/".into(),
                    }),
                    name: "ChannelA".into(),
                    filename: "channel.kicad_sch".into(),
                    ..Default::default()
                },
                SheetInstance {
                    path: Some(SheetPath {
                        path: vec![root_id.clone(), b_id.clone()],
                        path_human_readable: "/ChannelB/".into(),
                    }),
                    name: "ChannelB".into(),
                    filename: "channel.kicad_sch".into(),
                    ..Default::default()
                },
            ],
            ..Default::default()
        }];

        let root_doc = DocumentSpecifier {
            r#type: DocumentType::DoctypeSchematic as i32,
            ..Default::default()
        };
        let all = select_summary_sheets(&tree, &root_doc).expect("all sheets");
        assert_eq!(all.len(), 3);
        assert_eq!(resolved_summary_sheet_path(&root_doc, &all), None);

        // Even when a sheet handle carries a stale pre-rename path, UUID
        // matching resolves the live sheet and `resolved_summary_sheet_path`
        // reports its current path.
        let ch_b_doc = DocumentSpecifier {
            r#type: DocumentType::DoctypeSchematic as i32,
            identifier: Some(Identifier::SheetPath(SheetPath {
                path: vec![root_id.clone(), b_id],
                path_human_readable: "/OldChannelB/".into(),
            })),
            ..Default::default()
        };
        let selected = select_summary_sheets(&tree, &ch_b_doc).expect("selected sheet");
        assert_eq!(selected.len(), 1);
        assert_eq!(selected[0].name, "ChannelB");
        assert_eq!(
            resolved_summary_sheet_path(&ch_b_doc, &selected),
            Some("/ChannelB/")
        );

        let missing_doc = DocumentSpecifier {
            r#type: DocumentType::DoctypeSchematic as i32,
            identifier: Some(Identifier::SheetPath(SheetPath {
                path: vec![root_id, kiid("deleted")],
                path_human_readable: "/Deleted/".into(),
            })),
            ..Default::default()
        };
        assert!(select_summary_sheets(&tree, &missing_doc).is_err());
    }
}
