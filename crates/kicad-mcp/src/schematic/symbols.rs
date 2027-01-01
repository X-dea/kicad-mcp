//! Placed symbol inspection, movement, and field updates.

use std::collections::HashSet;

use anyhow::{Context, Result, bail, ensure};
use kicad_ipc_client::geometry;
use kicad_ipc_proto as proto;
use prost_types::Any;
use proto::kiapi::{
    common::types::{Angle, DocumentType, KiCadObjectType, Text, TextAttributes, Vector2},
    schematic::types::{
        SchematicField, SchematicSymbol, SchematicSymbolInstance, SchematicSymbolOrientation,
    },
};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};

pub(super) use self::pins::visit_active_pins;
use self::pins::visit_transformed_pins;
use crate::{
    PointMm, Session, kiid_str, rounded_mm,
    schematic::{insert_field_positions, sch_field_text},
    session::items_json,
};

mod pins;
mod placement;

pub(crate) use pins::PinRemapRequest;
pub(crate) use placement::PlaceSymbolSpec;

/// Move, transform, or field update for one placed schematic symbol.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct SymbolMoveSpec {
    /// Reference designator (e.g. `R1`, `U2`; optional when `id` is supplied).
    reference: Option<String>,
    /// 1-based unit number for multi-unit symbols.
    unit: Option<i32>,
    /// Item UUID (optional when `reference` uniquely identifies the symbol).
    id: Option<String>,
    /// New X in mm (paired with `y_mm`).
    x_mm: Option<f64>,
    /// New Y in mm (paired with `x_mm`).
    y_mm: Option<f64>,
    /// Rotation in degrees (`0`, `90`, `180`, `270`).
    angle_deg: Option<f64>,
    /// Mirror across X axis (vertical flip after rotation).
    mirror_x: Option<bool>,
    /// Mirror across Y axis (horizontal flip after rotation).
    mirror_y: Option<bool>,
    /// Replacement `Value` text.
    value: Option<String>,
    /// Replacement `Footprint` (`Lib:Footprint`).
    footprint: Option<String>,
    /// Replacement `Datasheet` text.
    datasheet: Option<String>,
    /// Replacement `Description` text.
    description: Option<String>,
    /// Absolute sheet position for `Reference` field.
    ref_pos_mm: Option<PointMm>,
    /// Absolute sheet position for `Value` field.
    val_pos_mm: Option<PointMm>,
    /// Absolute sheet angle in degrees for `Reference` field (e.g. `0`
    /// horizontal).
    ref_angle_deg: Option<f64>,
    /// Absolute sheet angle in degrees for `Value` field (e.g. `0` horizontal).
    val_angle_deg: Option<f64>,
    /// Visibility toggle for `Reference` field.
    ref_visible: Option<bool>,
    /// Visibility toggle for `Value` field.
    val_visible: Option<bool>,
}

impl Session {
    /// Moves, rotates, mirrors, or updates fields (including
    /// `Reference`/`Value` label positions and visibility) on one or more
    /// placed schematic symbols in a single `GetItems` + `UpdateItems`
    /// round-trip.
    pub(crate) fn sch_move_symbols(
        &mut self,
        handle: &str,
        moves: &[SymbolMoveSpec],
        include_pins: bool,
        verbose: bool,
    ) -> Result<Value> {
        self.write_gate()?;
        ensure!(
            !moves.is_empty(),
            "moves must contain at least one symbol update"
        );
        let doc = self.require_document(handle, DocumentType::DoctypeSchematic)?;
        let items = self
            .client()?
            .get_items(&doc, &[KiCadObjectType::KotSchSymbol])?;

        let symbols: Vec<SchematicSymbolInstance> = items
            .into_iter()
            .map(|item| Ok(item.to_msg()?))
            .collect::<Result<_>>()?;

        let mut payloads = Vec::with_capacity(moves.len());
        let mut fallback_defs = Vec::with_capacity(moves.len());
        let mut seen_indices = HashSet::with_capacity(moves.len());
        for spec in moves {
            let target_label = spec
                .reference
                .as_deref()
                .or(spec.id.as_deref())
                .unwrap_or("<unspecified>");
            ensure!(
                spec.x_mm.is_some() == spec.y_mm.is_some(),
                "both x_mm and y_mm must be provided together when moving symbol `{target_label}`"
            );
            let idx = find_matching_symbol_index(
                &symbols,
                spec.reference.as_deref(),
                spec.unit,
                spec.id.as_deref(),
            )?;
            ensure!(
                seen_indices.insert(idx),
                "duplicate symbol target `{target_label}` in moves batch"
            );
            let mut sym = symbols
                .get(idx)
                .cloned()
                .context("matched symbol index out of bounds")?;
            fallback_defs.push(sym.definition.clone());

            if let (Some(x_mm), Some(y_mm)) = (spec.x_mm, spec.y_mm) {
                let target = geometry::vector2_mm(x_mm, y_mm)?;
                let current = sym.position.unwrap_or_default();
                let delta = Vector2 {
                    x_nm: target.x_nm.saturating_sub(current.x_nm),
                    y_nm: target.y_nm.saturating_sub(current.y_nm),
                };
                sym.position = Some(target);
                for field in [
                    &mut sym.reference_field,
                    &mut sym.value_field,
                    &mut sym.footprint_field,
                    &mut sym.datasheet_field,
                    &mut sym.description_field,
                ]
                .into_iter()
                .flatten()
                .chain(sym.user_fields.iter_mut())
                {
                    if let Some(text) = field.text.as_mut() {
                        let pos = text.position.get_or_insert_with(Vector2::default);
                        pos.x_nm = pos.x_nm.saturating_add(delta.x_nm);
                        pos.y_nm = pos.y_nm.saturating_add(delta.y_nm);
                    }
                }
            }

            if spec.angle_deg.is_some() || spec.mirror_x.is_some() || spec.mirror_y.is_some() {
                let transform = sym.transform.get_or_insert_with(Default::default);
                if let Some(angle_deg) = spec.angle_deg {
                    transform.orientation =
                        geometry::schematic_orientation_from_deg(angle_deg)? as i32;
                }
                if let Some(mx) = spec.mirror_x {
                    transform.mirror_x = mx;
                }
                if let Some(my) = spec.mirror_y {
                    transform.mirror_y = my;
                }
            }

            let updates = PreparedFieldUpdates::from_move_spec(spec)?;
            apply_symbol_field_updates(&mut sym, &updates);

            // Strip unchanged definition to prevent KiCad pin duplication.
            sym.definition = None;
            payloads.push(Any::from_msg(&sym)?);
        }

        let updated = self.client()?.update_items(&doc, payloads)?;
        if verbose {
            return items_json(&updated);
        }
        let mut summaries = Vec::with_capacity(updated.len());
        for (item, fallback_def) in updated.iter().zip(fallback_defs.iter()) {
            let sym: SchematicSymbolInstance = item.to_msg()?;
            summaries.push(summarize_symbol(&sym, fallback_def.as_ref(), include_pins)?);
        }
        Ok(Value::Array(summaries))
    }
}

fn summarize_symbol(
    sym: &SchematicSymbolInstance,
    fallback_def: Option<&SchematicSymbol>,
    include_pins: bool,
) -> Result<Value> {
    let pos = sym.position.unwrap_or_default();
    let transform = sym.transform.unwrap_or_default();
    let def = sym.definition.as_ref().or(fallback_def);
    let lib_id = sym
        .lib_id
        .as_ref()
        .or_else(|| def.and_then(|d| d.id.as_ref()))
        .map(|id| format!("{}:{}", id.library_nickname, id.entry_name))
        .unwrap_or_default();
    let mut obj = json!({
        "id": kiid_str(sym.id.as_ref()),
        "reference": sch_field_text(sym.reference_field.as_ref()),
        "unit": sym.unit.map_or(1, |u| u.unit),
        "value": sch_field_text(sym.value_field.as_ref()),
        "footprint": sch_field_text(sym.footprint_field.as_ref()),
        "library_id": lib_id,
        "x_mm": rounded_mm(pos.x_nm),
        "y_mm": rounded_mm(pos.y_nm),
        "angle_deg": orientation_to_deg(transform.orientation()),
        "mirror_x": transform.mirror_x,
        "mirror_y": transform.mirror_y,
    });
    insert_field_positions(&mut obj, sym);
    if include_pins {
        let mut pins = Vec::new();
        visit_transformed_pins(sym, def, |pin| pins.push(json!(pin)))?;
        if let Some(map) = obj.as_object_mut() {
            map.insert("pins".to_owned(), Value::Array(pins));
        }
    }
    Ok(obj)
}

fn find_matching_symbol_index(
    symbols: &[SchematicSymbolInstance],
    reference: Option<&str>,
    unit: Option<i32>,
    id: Option<&str>,
) -> Result<usize> {
    ensure!(
        reference.is_some() || id.is_some(),
        "symbol target requires `reference`, `id`, or both"
    );
    if let Some(wanted_id) = id {
        ensure!(!wanted_id.trim().is_empty(), "id must be non-empty");
    }
    let matching_indices: Vec<usize> = symbols
        .iter()
        .enumerate()
        .filter_map(|(idx, sym)| {
            if let Some(wanted_id) = id
                && kiid_str(sym.id.as_ref()) != wanted_id
            {
                return None;
            }
            if let Some(wanted_ref) = reference
                && sch_field_text(sym.reference_field.as_ref()) != wanted_ref
            {
                return None;
            }
            if let Some(wanted_unit) = unit {
                let sym_unit = sym.unit.map_or(1, |u| u.unit);
                if sym_unit != wanted_unit {
                    return None;
                }
            }
            Some(idx)
        })
        .collect();

    let label = match (reference, id) {
        (Some(r), Some(i)) => format!("{r} (id `{i}`)"),
        (Some(r), None) => r.to_owned(),
        (None, Some(i)) => format!("id `{i}`"),
        (None, None) => "<unspecified>".to_owned(),
    };
    match matching_indices.as_slice() {
        [] => bail!("symbol `{label}` not found on schematic"),
        [idx] => Ok(*idx),
        many => bail!(
            "reference `{label}` matches {} symbol instances on schematic; pass `unit` or `id` to disambiguate",
            many.len()
        ),
    }
}

#[derive(Default)]
struct PreparedFieldUpdates<'a> {
    value: Option<&'a str>,
    footprint: Option<&'a str>,
    datasheet: Option<&'a str>,
    description: Option<&'a str>,
    ref_pos: Option<Vector2>,
    val_pos: Option<Vector2>,
    ref_angle_deg: Option<f64>,
    val_angle_deg: Option<f64>,
    ref_visible: Option<bool>,
    val_visible: Option<bool>,
}

impl<'a> PreparedFieldUpdates<'a> {
    fn from_move_spec(spec: &'a SymbolMoveSpec) -> Result<Self> {
        Self {
            value: spec.value.as_deref(),
            footprint: spec.footprint.as_deref(),
            datasheet: spec.datasheet.as_deref(),
            description: spec.description.as_deref(),
            ref_visible: spec.ref_visible,
            val_visible: spec.val_visible,
            ..Default::default()
        }
        .with_layout(
            spec.ref_pos_mm,
            spec.val_pos_mm,
            spec.ref_angle_deg,
            spec.val_angle_deg,
        )
    }

    fn from_place_spec(spec: &'a PlaceSymbolSpec) -> Result<Self> {
        Self {
            value: spec.value.as_deref(),
            footprint: spec.footprint.as_deref(),
            datasheet: spec.datasheet.as_deref(),
            description: spec.description.as_deref(),
            ref_visible: spec.ref_visible,
            val_visible: spec.val_visible,
            ..Default::default()
        }
        .with_layout(
            spec.ref_pos_mm,
            spec.val_pos_mm,
            spec.ref_angle_deg,
            spec.val_angle_deg,
        )
    }

    fn with_layout(
        mut self,
        ref_pos_mm: Option<PointMm>,
        val_pos_mm: Option<PointMm>,
        ref_angle_deg: Option<f64>,
        val_angle_deg: Option<f64>,
    ) -> Result<Self> {
        self.ref_pos = ref_pos_mm
            .map(|p| geometry::vector2_mm(p.x_mm, p.y_mm))
            .transpose()?;
        self.val_pos = val_pos_mm
            .map(|p| geometry::vector2_mm(p.x_mm, p.y_mm))
            .transpose()?;
        if let Some(deg) = ref_angle_deg {
            ensure!(deg.is_finite(), "ref_angle_deg must be finite, got {deg}");
        }
        if let Some(deg) = val_angle_deg {
            ensure!(deg.is_finite(), "val_angle_deg must be finite, got {deg}");
        }
        self.ref_angle_deg = ref_angle_deg;
        self.val_angle_deg = val_angle_deg;
        Ok(self)
    }

    fn is_empty(&self) -> bool {
        self.value.is_none()
            && self.footprint.is_none()
            && self.datasheet.is_none()
            && self.description.is_none()
            && self.ref_pos.is_none()
            && self.val_pos.is_none()
            && self.ref_angle_deg.is_none()
            && self.val_angle_deg.is_none()
            && self.ref_visible.is_none()
            && self.val_visible.is_none()
    }
}

fn apply_symbol_field_updates(
    sym: &mut SchematicSymbolInstance,
    updates: &PreparedFieldUpdates<'_>,
) {
    if let Some(val) = updates.value {
        set_sch_field_text(&mut sym.value_field, "Value", val);
    }
    if let Some(fp) = updates.footprint {
        set_sch_field_text(&mut sym.footprint_field, "Footprint", fp);
    }
    if let Some(ds) = updates.datasheet {
        set_sch_field_text(&mut sym.datasheet_field, "Datasheet", ds);
    }
    if let Some(desc) = updates.description {
        set_sch_field_text(&mut sym.description_field, "Description", desc);
    }
    let ref_local_angle = updates
        .ref_angle_deg
        .map(|deg| sheet_angle_to_symbol_field_angle(sym, deg));
    let val_local_angle = updates
        .val_angle_deg
        .map(|deg| sheet_angle_to_symbol_field_angle(sym, deg));
    if updates.ref_pos.is_some()
        || updates.val_pos.is_some()
        || ref_local_angle.is_some()
        || val_local_angle.is_some()
    {
        sym.fields_autoplaced = false;
    }
    apply_field_layout(
        &mut sym.reference_field,
        "Reference",
        updates.ref_pos,
        ref_local_angle,
        updates.ref_visible,
    );
    apply_field_layout(
        &mut sym.value_field,
        "Value",
        updates.val_pos,
        val_local_angle,
        updates.val_visible,
    );
}

fn apply_field_layout(
    slot: &mut Option<SchematicField>,
    name: &str,
    position: Option<Vector2>,
    local_angle_deg: Option<f64>,
    visible: Option<bool>,
) {
    if position.is_none() && local_angle_deg.is_none() && visible.is_none() {
        return;
    }
    let field = slot.get_or_insert_with(|| SchematicField {
        name: name.to_owned(),
        visible: visible.unwrap_or(true),
        ..Default::default()
    });
    if let Some(pos) = position {
        field.allow_auto_place = false;
        field.text.get_or_insert_with(Text::default).position = Some(pos);
    }
    if let Some(angle) = local_angle_deg {
        field.allow_auto_place = false;
        let text = field.text.get_or_insert_with(Text::default);
        let attrs = text.attributes.get_or_insert_with(TextAttributes::default);
        attrs.angle = Some(Angle {
            value_degrees: angle,
        });
    }
    if let Some(vis) = visible {
        field.visible = vis;
    }
}

/// Converts a desired absolute sheet text angle (`0` = horizontal, `90` =
/// vertical) into the symbol-local angle KiCad stores in
/// `SchematicField.text.attributes.angle` (which KiCad rotates by the symbol's
/// transform when drawing on the sheet).
fn sheet_angle_to_symbol_field_angle(sym: &SchematicSymbolInstance, sheet_deg: f64) -> f64 {
    let transform = sym.transform.unwrap_or_default();
    let sym_deg = orientation_to_deg(transform.orientation());
    let pre_mirror_deg = match (transform.mirror_x, transform.mirror_y) {
        (false, false) => sheet_deg,
        (true, false) => -sheet_deg,
        (false, true) => 180.0 - sheet_deg,
        (true, true) => sheet_deg - 180.0,
    };
    (pre_mirror_deg - sym_deg).rem_euclid(360.0)
}

fn orientation_to_deg(orientation: SchematicSymbolOrientation) -> f64 {
    match orientation {
        SchematicSymbolOrientation::Sso90 => 90.0,
        SchematicSymbolOrientation::Sso180 => 180.0,
        SchematicSymbolOrientation::Sso270 => 270.0,
        _ => 0.0,
    }
}

fn set_sch_field_text(slot: &mut Option<SchematicField>, name: &str, value: &str) {
    let field = slot.get_or_insert_with(|| SchematicField {
        name: name.to_owned(),
        ..Default::default()
    });
    let text = field.text.get_or_insert_with(Text::default);
    text.text = value.to_owned();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn place_symbol_spec_deserializes_and_applies_field_positions_and_visibility() {
        let spec: PlaceSymbolSpec = serde_json::from_value(json!({
            "library_id": "Device:R",
            "x_mm": 88.9,
            "y_mm": 63.5,
            "reference": "R1",
            "value": "330",
            "ref_pos_mm": { "x_mm": 88.9, "y_mm": 59.69 },
            "val_pos_mm": { "x_mm": 88.9, "y_mm": 67.31 },
            "ref_angle_deg": 0.0,
            "val_angle_deg": -90.0,
            "ref_visible": true,
            "val_visible": false,
        }))
        .expect("deserialize PlaceSymbolSpec");
        assert_eq!(
            spec.ref_pos_mm,
            Some(PointMm {
                x_mm: 88.9,
                y_mm: 59.69,
            })
        );
        assert_eq!(spec.ref_angle_deg, Some(0.0));
        assert_eq!(spec.val_angle_deg, Some(-90.0));
        assert_eq!(spec.val_visible, Some(false));

        let mut sym = SchematicSymbolInstance {
            fields_autoplaced: true,
            ..Default::default()
        };
        let updates = PreparedFieldUpdates::from_place_spec(&spec).expect("prepare field updates");
        apply_symbol_field_updates(&mut sym, &updates);

        assert!(!sym.fields_autoplaced);
        // Symbol summaries include ref_pos_mm and val_pos_mm when present and
        // omit them when absent.
        let summary_with_fields = summarize_symbol(&sym, None, false).expect("summarize symbol");
        assert_eq!(
            summary_with_fields["ref_pos_mm"],
            json!({ "x_mm": 88.9, "y_mm": 59.69 })
        );
        assert_eq!(
            summary_with_fields["val_pos_mm"],
            json!({ "x_mm": 88.9, "y_mm": 67.31 })
        );
        let bare_summary =
            summarize_symbol(&SchematicSymbolInstance::default(), None, false).expect("bare");
        assert!(bare_summary.get("ref_pos_mm").is_none());
        assert!(bare_summary.get("val_pos_mm").is_none());

        let ref_field = sym.reference_field.expect("reference_field");
        assert!(!ref_field.allow_auto_place);
        assert!(ref_field.visible);
        let ref_text = ref_field.text.expect("reference text");
        assert_eq!(
            ref_text.position,
            Some(Vector2 {
                x_nm: 88_900_000,
                y_nm: 59_690_000,
            })
        );
        assert_eq!(
            ref_text
                .attributes
                .and_then(|a| a.angle)
                .map(|a| a.value_degrees),
            Some(0.0)
        );
        let val_field = sym.value_field.expect("value_field");
        assert!(!val_field.allow_auto_place);
        assert!(!val_field.visible);
        let val_text = val_field.text.expect("value text");
        assert_eq!(val_text.text, "330");
        assert_eq!(
            val_text.position,
            Some(Vector2 {
                x_nm: 88_900_000,
                y_nm: 67_310_000,
            })
        );
        assert_eq!(
            val_text
                .attributes
                .and_then(|a| a.angle)
                .map(|a| a.value_degrees),
            Some(270.0)
        );

        // On a 90-degree rotated symbol, requesting 0° horizontal sheet text
        // stores 270° in symbol-local coordinates so KiCad draws it horizontal.
        let mut rotated_sym = SchematicSymbolInstance {
            transform: Some(proto::kiapi::schematic::types::SchematicSymbolTransform {
                orientation: SchematicSymbolOrientation::Sso90 as i32,
                mirror_x: false,
                mirror_y: false,
            }),
            ..Default::default()
        };
        let rot_updates = PreparedFieldUpdates::default()
            .with_layout(None, None, Some(0.0), Some(90.0))
            .expect("prepare rotated field angles");
        apply_symbol_field_updates(&mut rotated_sym, &rot_updates);
        assert_eq!(
            rotated_sym
                .reference_field
                .and_then(|f| f.text)
                .and_then(|t| t.attributes)
                .and_then(|a| a.angle)
                .map(|a| a.value_degrees),
            Some(270.0)
        );
        assert_eq!(
            rotated_sym
                .value_field
                .and_then(|f| f.text)
                .and_then(|t| t.attributes)
                .and_then(|a| a.angle)
                .map(|a| a.value_degrees),
            Some(0.0)
        );

        // Verify exact inversion across all four mirror combinations at 45°.
        for (mirror_x, mirror_y, expected_local) in [
            (false, false, 315.0),
            (true, false, 225.0),
            (false, true, 45.0),
            (true, true, 135.0),
        ] {
            let sym = SchematicSymbolInstance {
                transform: Some(proto::kiapi::schematic::types::SchematicSymbolTransform {
                    orientation: SchematicSymbolOrientation::Sso90 as i32,
                    mirror_x,
                    mirror_y,
                }),
                ..Default::default()
            };
            assert_eq!(
                sheet_angle_to_symbol_field_angle(&sym, 45.0),
                expected_local
            );
        }
    }
}
