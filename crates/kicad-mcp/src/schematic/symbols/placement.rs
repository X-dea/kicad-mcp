//! Library symbol placement, batch validation, and placement rollback.

use std::collections::HashSet;

use anyhow::{Result, bail, ensure};
use kicad_ipc_client::{PlaceSymbolOptions, geometry};
use kicad_ipc_proto as proto;
use prost::Name;
use prost_types::Any;
use proto::kiapi::{
    common::types::DocumentType,
    schematic::types::{SchematicSymbol, SchematicSymbolInstance},
};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};

use super::{PreparedFieldUpdates, apply_symbol_field_updates, summarize_symbol};
use crate::{PointMm, Session, session::parse_library_id};

/// Library symbol placement specification (prefer 1.27 mm grid).
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct PlaceSymbolSpec {
    /// Library ID `<nickname>:<symbol>` (e.g. `"Device:R"`).
    library_id: String,
    /// Placement X in mm.
    x_mm: f64,
    /// Placement Y in mm.
    y_mm: f64,
    /// Unique reference designator (e.g. `"R1"`).
    reference: String,
    /// `Value` field text (e.g. `"10k"`).
    pub(super) value: Option<String>,
    /// `Footprint` field (`Lib:Footprint`).
    pub(super) footprint: Option<String>,
    /// `Datasheet` field text.
    pub(super) datasheet: Option<String>,
    /// `Description` field text.
    pub(super) description: Option<String>,
    /// Rotation in degrees (`0`, `90`, `180`, `270`).
    angle_deg: Option<f64>,
    /// Mirror across X axis (vertical flip after rotation).
    mirror_x: Option<bool>,
    /// Mirror across Y axis (horizontal flip after rotation).
    mirror_y: Option<bool>,
    /// 1-based multi-unit number.
    unit: Option<i32>,
    /// Absolute sheet position for `Reference` field.
    pub(super) ref_pos_mm: Option<PointMm>,
    /// Absolute sheet position for `Value` field.
    pub(super) val_pos_mm: Option<PointMm>,
    /// Absolute sheet angle in degrees for `Reference` field (e.g. `0`
    /// horizontal).
    pub(super) ref_angle_deg: Option<f64>,
    /// Absolute sheet angle in degrees for `Value` field (e.g. `0` horizontal).
    pub(super) val_angle_deg: Option<f64>,
    /// Visibility toggle for `Reference` field.
    pub(super) ref_visible: Option<bool>,
    /// Visibility toggle for `Value` field.
    pub(super) val_visible: Option<bool>,
}

impl Session {
    /// Places one or more library symbols onto the schematic sheet.
    ///
    /// Validates every specification before mutating the schematic, applies
    /// any `value`/`footprint`/`datasheet`/`description`/mirror/field overrides
    /// in one batched `UpdateItems` call, and deletes already-placed symbols
    /// if a later step fails.
    pub(crate) fn sch_place_symbols(
        &mut self,
        handle: &str,
        specs: &[PlaceSymbolSpec],
        include_pins: bool,
        verbose: bool,
    ) -> Result<Value> {
        self.write_gate()?;
        ensure!(
            !specs.is_empty(),
            "symbols must contain at least one symbol placement"
        );
        let doc = self.require_document(handle, DocumentType::DoctypeSchematic)?;

        // Pre-validate every placement, batch reference uniqueness, and field
        // override before mutating KiCad.
        validate_symbol_batch_references(specs)?;
        let mut place_opts = Vec::with_capacity(specs.len());
        let mut overrides = Vec::with_capacity(specs.len());
        for spec in specs {
            let field_updates = PreparedFieldUpdates::from_place_spec(spec)?;
            let lib_id = parse_library_id(&spec.library_id)?;
            let position = geometry::vector2_mm(spec.x_mm, spec.y_mm)?;
            let orientation = spec
                .angle_deg
                .map(geometry::schematic_orientation_from_deg)
                .transpose()?;
            place_opts.push(PlaceSymbolOptions {
                lib_id,
                position,
                orientation,
                unit: spec.unit,
                reference: Some(spec.reference.trim().to_owned()),
            });
            overrides.push((spec.mirror_x, spec.mirror_y, field_updates));
        }

        self.ensure_libraries()?;

        let mut placed: Vec<SchematicSymbolInstance> = Vec::with_capacity(place_opts.len());
        let mut fallback_defs: Vec<Option<SchematicSymbol>> = Vec::with_capacity(place_opts.len());
        let batch_result: Result<()> = (|| {
            for opts in place_opts {
                let sym = self.client()?.place_symbol_from_library(&doc, opts)?;
                placed.push(sym);
            }

            let mut update_indices = Vec::new();
            let mut update_payloads = Vec::new();
            for (idx, (sym, (mirror_x, mirror_y, field_updates))) in
                placed.iter_mut().zip(&overrides).enumerate()
            {
                fallback_defs.push(sym.definition.clone());
                if mirror_x.is_none() && mirror_y.is_none() && field_updates.is_empty() {
                    continue;
                }
                if mirror_x.is_some() || mirror_y.is_some() {
                    let transform = sym.transform.get_or_insert_with(Default::default);
                    if let Some(mx) = *mirror_x {
                        transform.mirror_x = mx;
                    }
                    if let Some(my) = *mirror_y {
                        transform.mirror_y = my;
                    }
                }
                apply_symbol_field_updates(sym, field_updates);
                // Strip unchanged definition before UpdateItems to avoid KiCad
                // pin duplication.
                let mut stripped = sym.clone();
                stripped.definition = None;
                update_indices.push(idx);
                update_payloads.push(Any::from_msg(&stripped)?);
            }

            if !update_payloads.is_empty() {
                let updated = self.client()?.update_items(&doc, update_payloads)?;
                for (slot_idx, item) in update_indices.into_iter().zip(updated) {
                    let decoded: SchematicSymbolInstance = item.to_msg()?;
                    if let Some(sym_slot) = placed.get_mut(slot_idx) {
                        *sym_slot = decoded;
                    }
                }
            }
            Ok(())
        })();
        if let Err(err) = batch_result {
            let ids = placed.iter().filter_map(|s| s.id.clone()).collect();
            return Err(self.rollback_placed_items(&doc, ids, "symbol", err));
        }

        let mut out = Vec::with_capacity(placed.len());
        for (sym, fallback_def) in placed.into_iter().zip(fallback_defs) {
            if verbose {
                out.push(json!({
                    "type": SchematicSymbolInstance::full_name(),
                    "data": proto::encode_typed_json(&sym)?,
                }));
            } else {
                out.push(summarize_symbol(&sym, fallback_def.as_ref(), include_pins)?);
            }
        }
        Ok(Value::Array(out))
    }
}

fn validate_symbol_batch_references(specs: &[PlaceSymbolSpec]) -> Result<()> {
    let mut seen_annotated: HashSet<(&str, i32)> = HashSet::with_capacity(specs.len());
    for spec in specs {
        let trimmed = spec.reference.trim();
        ensure!(!trimmed.is_empty(), "reference must be non-empty");
        let unit = spec.unit.unwrap_or(1);
        ensure!(unit >= 1, "symbol unit must be >= 1, got {unit}");
        // Unannotated placeholders (e.g. `R?`, `U?`, `#PWR?`) may legitimately
        // repeat in a batch, whereas annotated `(reference, unit)` pairs must
        // be unique (multi-unit symbols share `reference` with distinct
        // `unit`).
        if !trimmed.ends_with('?') && !seen_annotated.insert((trimmed, unit)) {
            bail!(
                "duplicate annotated symbol reference `{trimmed}` (unit {unit}) in batch; \
                 use distinct references or distinct `unit` numbers for multi-unit symbols"
            );
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_symbol_batch_references_rejects_duplicate_annotated_units_and_allows_multi_unit_or_unannotated()
     {
        let mk = |reference: &str, unit: Option<i32>| PlaceSymbolSpec {
            library_id: "Device:R".into(),
            x_mm: 10.0,
            y_mm: 10.0,
            reference: reference.into(),
            value: None,
            footprint: None,
            datasheet: None,
            description: None,
            angle_deg: None,
            unit,
            mirror_x: None,
            mirror_y: None,
            ref_pos_mm: None,
            val_pos_mm: None,
            ref_angle_deg: None,
            val_angle_deg: None,
            ref_visible: None,
            val_visible: None,
        };

        // Duplicate annotated reference with implicit unit 1 fails closed.
        let dup_implicit = [mk("R3", None), mk("R3", None)];
        assert!(validate_symbol_batch_references(&dup_implicit).is_err());

        // Implicit unit 1 collides with explicit unit 1 for the same reference.
        let dup_mixed = [mk("R3", None), mk(" R3 ", Some(1))];
        assert!(validate_symbol_batch_references(&dup_mixed).is_err());

        // Multi-unit symbol sharing a reference across distinct units is
        // allowed.
        let multi_unit = [mk("U1", Some(1)), mk("U1", Some(2))];
        assert!(validate_symbol_batch_references(&multi_unit).is_ok());

        // Unannotated placeholders may repeat in a batch.
        let unannotated = [
            mk("R?", None),
            mk("R?", None),
            mk("#PWR?", None),
            mk("#PWR?", None),
        ];
        assert!(validate_symbol_batch_references(&unannotated).is_ok());
    }
}
