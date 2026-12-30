//! Footprint placement, pad queries, batched moves/rotations, and item flips.

use std::collections::HashSet;

use anyhow::{Context, Result, bail, ensure};
use kicad_ipc_client::{PlaceFootprintOptions, geometry};
use kicad_ipc_proto as proto;
use prost::Name;
use prost_types::Any;
use proto::kiapi::{
    board::{
        commands::BoardFlipDirection,
        types::{BoardLayer, Field, FootprintAttributes, FootprintInstance, Pad},
    },
    common::types::{DocumentType, KiCadObjectType, Kiid},
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use super::{pad_copper_layers, parse_board_layer, pcb_field_text, summarize_board_item};
use crate::{
    PointMm, Session, kiid_str, rounded_mm,
    session::{items_json, parse_library_id},
};

/// Partial update to footprint schematic-parity and manufacturing attributes.
#[derive(Debug, Clone, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct FootprintAttributesSpec {
    /// Exclude footprint from schematic-parity checks (`board_only`).
    not_in_schematic: Option<bool>,
    /// Exclude footprint from pick-and-place position files.
    exclude_from_position_files: Option<bool>,
    /// Exclude footprint from the bill of materials (BOM).
    exclude_from_bom: Option<bool>,
    /// Mark footprint as do-not-populate (DNP).
    do_not_populate: Option<bool>,
    /// Exempt footprint from DRC courtyard requirement.
    exempt_from_courtyard_requirement: Option<bool>,
}

impl FootprintAttributesSpec {
    const fn is_empty(&self) -> bool {
        self.not_in_schematic.is_none()
            && self.exclude_from_position_files.is_none()
            && self.exclude_from_bom.is_none()
            && self.do_not_populate.is_none()
            && self.exempt_from_courtyard_requirement.is_none()
    }
}

/// Library footprint placement specification.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct PlaceFootprintSpec {
    /// Library ID `<nickname>:<footprint>` (e.g.
    /// `"Resistor_SMD:R_0603_1608Metric"`).
    library_id: String,
    /// Placement X in mm.
    x_mm: f64,
    /// Placement Y in mm.
    y_mm: f64,
    /// Reference designator to assign (e.g. `"H1"`, `"TP1"`).
    reference: Option<String>,
    /// Replacement `Value` field text (e.g. `"M3"`, `"10k"`).
    value: Option<String>,
    /// Orientation in degrees (default `0`).
    angle_deg: Option<f64>,
    /// Target copper layer: `BL_F_Cu` or `BL_B_Cu` (default `BL_F_Cu`).
    layer: Option<String>,
    /// Partial footprint attribute overrides (e.g. `not_in_schematic: true`).
    attributes: Option<FootprintAttributesSpec>,
}

/// Move, rotation, attribute, or silkscreen field update for one PCB footprint.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct FootprintMoveSpec {
    /// Footprint reference designator (e.g. `R1`, `U1`; optional when `id` is
    /// supplied).
    reference: Option<String>,
    /// Item UUID (optional when `reference` uniquely identifies the footprint).
    id: Option<String>,
    /// Replacement reference designator (e.g. `H1`).
    new_reference: Option<String>,
    /// New X in mm (paired with `y_mm`).
    x_mm: Option<f64>,
    /// New Y in mm (paired with `x_mm`).
    y_mm: Option<f64>,
    /// Board orientation in degrees (normalized to `(-180, 180]`).
    angle_deg: Option<f64>,
    /// Replacement `Value` field text.
    value: Option<String>,
    /// Partial footprint attribute overrides (e.g. `not_in_schematic`,
    /// `do_not_populate`).
    attributes: Option<FootprintAttributesSpec>,
    /// Absolute board position for `Reference` silkscreen.
    ref_pos_mm: Option<PointMm>,
    /// Absolute board position for `Value` silkscreen.
    val_pos_mm: Option<PointMm>,
    /// Visibility toggle for `Reference` field.
    ref_visible: Option<bool>,
    /// Visibility toggle for `Value` field.
    val_visible: Option<bool>,
}

/// Flip mirror axis.
#[derive(Debug, Clone, Copy, Default, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub(crate) enum FlipDirection {
    /// Mirror around Y axis (`BFD_LEFT_RIGHT`).
    #[default]
    LeftRight,
    /// Mirror around X axis (`BFD_TOP_BOTTOM`).
    TopBottom,
}

impl Session {
    /// Reads footprint pad numbers, net names, and board coordinates in
    /// millimetres (optionally filtered by `reference`).
    pub(crate) fn pcb_pads(&mut self, handle: &str, reference: Option<&str>) -> Result<Value> {
        let board = self.require_document(handle, DocumentType::DoctypePcb)?;
        let enabled_copper = self.enabled_copper_layers(&board)?;
        let items = self
            .client()?
            .get_items(&board, &[KiCadObjectType::KotPcbFootprint])?;
        let mut pads = Vec::new();
        for item in items {
            let fp: FootprintInstance = item.to_msg()?;
            let fp_ref = pcb_field_text(fp.reference_field.as_ref());
            if reference.is_some_and(|wanted| wanted != fp_ref) {
                continue;
            }
            visit_footprint_pads(&fp, Some(&enabled_copper), |pad| {
                pads.push(json!(PlacedPad {
                    reference: &fp_ref,
                    pad,
                }));
            })?;
        }
        Ok(Value::Array(pads))
    }

    /// Places one or more footprints from loaded libraries onto the PCB
    /// atomically (deleting already-placed footprints on error; KiCad's
    /// `PlaceFootprintFromLibrary` commits directly to the board so cleanup
    /// uses `DeleteItems`).
    pub(crate) fn pcb_place_footprints(
        &mut self,
        handle: &str,
        specs: &[PlaceFootprintSpec],
        include_pads: bool,
        verbose: bool,
    ) -> Result<Value> {
        self.write_gate()?;
        ensure!(
            !specs.is_empty(),
            "footprints must contain at least one placement"
        );

        let mut prepared = Vec::with_capacity(specs.len());
        let mut seen_refs = HashSet::with_capacity(specs.len());
        for spec in specs {
            let lib_id = parse_library_id(&spec.library_id)?;
            let position = geometry::vector2_mm(spec.x_mm, spec.y_mm)?;
            let layer_enum = parse_board_layer(spec.layer.as_deref().unwrap_or("BL_F_Cu"))?;
            ensure!(
                matches!(layer_enum, BoardLayer::BlFCu | BoardLayer::BlBCu),
                "footprint placement layer must be `BL_F_Cu` or `BL_B_Cu`"
            );
            if let Some(deg) = spec.angle_deg {
                ensure!(deg.is_finite(), "angle_deg must be finite, got {deg}");
            }
            let trimmed_ref = spec
                .reference
                .as_deref()
                .map(|new_ref| {
                    let trimmed = new_ref.trim();
                    ensure!(!trimmed.is_empty(), "reference must be non-empty");
                    ensure!(
                        seen_refs.insert(trimmed),
                        "duplicate footprint reference `{trimmed}` in placement batch"
                    );
                    Ok(trimmed)
                })
                .transpose()?;
            prepared.push((
                PlaceFootprintOptions {
                    lib_id,
                    position,
                    orientation_deg: spec.angle_deg,
                    layer: layer_enum,
                },
                trimmed_ref,
                spec.value.as_deref(),
                spec.attributes.as_ref().filter(|a| !a.is_empty()),
            ));
        }

        let board = self.require_document(handle, DocumentType::DoctypePcb)?;

        self.ensure_libraries()?;
        let enabled_copper = if !verbose && include_pads {
            Some(self.enabled_copper_layers(&board)?)
        } else {
            None
        };
        struct PendingPlacementUpdate<'a> {
            idx: usize,
            reference: Option<&'a str>,
            value: Option<&'a str>,
            attributes: Option<&'a FootprintAttributesSpec>,
        }

        let mut placed: Vec<FootprintInstance> = Vec::with_capacity(prepared.len());
        let batch_result: Result<()> = (|| {
            let mut pending_updates: Vec<PendingPlacementUpdate<'_>> = Vec::new();
            for (opts, new_ref, new_val, attrs) in prepared {
                let fp = self.client()?.place_footprint_from_library(&board, opts)?;
                if new_ref.is_some() || new_val.is_some() || attrs.is_some() {
                    pending_updates.push(PendingPlacementUpdate {
                        idx: placed.len(),
                        reference: new_ref,
                        value: new_val,
                        attributes: attrs,
                    });
                }
                placed.push(fp);
            }

            if !pending_updates.is_empty() {
                let mut payloads = Vec::with_capacity(pending_updates.len());
                for update in &pending_updates {
                    if let Some(fp) = placed.get_mut(update.idx) {
                        if let Some(reference) = update.reference {
                            set_pcb_field_text(&mut fp.reference_field, reference);
                        }
                        if let Some(val) = update.value {
                            set_pcb_field_text(&mut fp.value_field, val);
                        }
                        if let Some(attr_spec) = update.attributes {
                            apply_footprint_attributes(&mut fp.attributes, attr_spec);
                        }
                        payloads.push(Any::from_msg(fp)?);
                    }
                }
                let updated = self.client()?.update_items(&board, payloads)?;
                for (update, raw) in pending_updates.iter().zip(updated.iter()) {
                    let decoded: FootprintInstance = raw.to_msg()?;
                    if let Some(slot) = placed.get_mut(update.idx) {
                        *slot = decoded;
                    }
                }
            }
            Ok(())
        })();
        if let Err(err) = batch_result {
            let ids = placed.iter().filter_map(|f| f.id.clone()).collect();
            return Err(self.rollback_placed_items(&board, ids, "footprint", err));
        }

        if verbose {
            let mut rows = Vec::with_capacity(placed.len());
            for fp in &placed {
                rows.push(json!({
                    "type": FootprintInstance::full_name(),
                    "data": proto::encode_typed_json(fp)?,
                }));
            }
            return Ok(Value::Array(rows));
        }
        let mut summaries = Vec::with_capacity(placed.len());
        for fp in &placed {
            summaries.push(summarize_footprint(
                fp,
                include_pads,
                enabled_copper.as_ref(),
            )?);
        }
        Ok(Value::Array(summaries))
    }

    /// Moves, rotates, or adjusts `Reference`/`Value` silkscreen fields on one
    /// or more footprints in a single `GetItems` + `UpdateItems` round-trip.
    pub(crate) fn pcb_move_footprints(
        &mut self,
        handle: &str,
        moves: &[FootprintMoveSpec],
        include_pads: bool,
        verbose: bool,
    ) -> Result<Value> {
        self.write_gate()?;
        ensure!(
            !moves.is_empty(),
            "moves must contain at least one footprint update"
        );
        let board = self.require_document(handle, DocumentType::DoctypePcb)?;
        let items = self
            .client()?
            .get_items(&board, &[KiCadObjectType::KotPcbFootprint])?;

        let footprints: Vec<FootprintInstance> = items
            .into_iter()
            .map(|item| Ok(item.to_msg()?))
            .collect::<Result<_>>()?;

        let mut payloads = Vec::with_capacity(moves.len());
        let mut seen_indices = HashSet::with_capacity(moves.len());
        for spec in moves {
            let target_label = spec
                .reference
                .as_deref()
                .or(spec.id.as_deref())
                .unwrap_or("<unspecified>");
            ensure!(
                spec.x_mm.is_some() == spec.y_mm.is_some(),
                "both x_mm and y_mm must be provided together when moving footprint `{target_label}`"
            );
            let idx = find_matching_footprint_index(
                &footprints,
                spec.reference.as_deref(),
                spec.id.as_deref(),
            )?;
            ensure!(
                seen_indices.insert(idx),
                "duplicate footprint target `{target_label}` in moves batch"
            );
            let mut fp = footprints
                .get(idx)
                .cloned()
                .context("matched footprint index out of bounds")?;

            if let (Some(x_mm), Some(y_mm)) = (spec.x_mm, spec.y_mm) {
                let target = geometry::vector2_mm(x_mm, y_mm)?;
                fp = geometry::translate_footprint(fp, &target)?;
            }
            if let Some(angle_deg) = spec.angle_deg {
                fp = geometry::rotate_footprint(fp, angle_deg)?;
            }
            if let Some(new_ref) = spec.new_reference.as_deref() {
                let trimmed = new_ref.trim();
                ensure!(!trimmed.is_empty(), "new_reference must be non-empty");
                set_pcb_field_text(&mut fp.reference_field, trimmed);
            }
            if let Some(val) = spec.value.as_deref() {
                set_pcb_field_text(&mut fp.value_field, val);
            }
            if let Some(attr_spec) = spec.attributes.as_ref().filter(|a| !a.is_empty()) {
                apply_footprint_attributes(&mut fp.attributes, attr_spec);
            }
            apply_pcb_field_layout(&mut fp.reference_field, spec.ref_pos_mm, spec.ref_visible)?;
            apply_pcb_field_layout(&mut fp.value_field, spec.val_pos_mm, spec.val_visible)?;
            payloads.push(Any::from_msg(&fp)?);
        }

        let enabled_copper = if !verbose && include_pads {
            Some(self.enabled_copper_layers(&board)?)
        } else {
            None
        };
        let updated = self.client()?.update_items(&board, payloads)?;
        if verbose {
            return items_json(&updated);
        }
        let mut summaries = Vec::with_capacity(updated.len());
        for item in &updated {
            let fp: FootprintInstance = item.to_msg()?;
            summaries.push(summarize_footprint(
                &fp,
                include_pads,
                enabled_copper.as_ref(),
            )?);
        }
        Ok(Value::Array(summaries))
    }

    /// Flips one or more board items (footprints, tracks, etc.) to the opposite
    /// side of the board using KiCad's official `FlipItems` command.
    pub(crate) fn pcb_flip_items(
        &mut self,
        handle: &str,
        ids: &[String],
        direction: FlipDirection,
        include_pads: bool,
        verbose: bool,
    ) -> Result<Value> {
        self.write_gate()?;
        ensure!(!ids.is_empty(), "ids must contain at least one item UUID");
        let board = self.require_document(handle, DocumentType::DoctypePcb)?;
        let dir = match direction {
            FlipDirection::LeftRight => BoardFlipDirection::BfdLeftRight,
            FlipDirection::TopBottom => BoardFlipDirection::BfdTopBottom,
        };
        let kiids = ids
            .iter()
            .map(|value| {
                ensure!(!value.trim().is_empty(), "item UUID must be non-empty");
                Ok(Kiid {
                    value: value.clone(),
                })
            })
            .collect::<Result<Vec<_>>>()?;
        let enabled_copper = if !verbose && include_pads {
            Some(self.enabled_copper_layers(&board)?)
        } else {
            None
        };
        let flipped = self.client()?.flip_items(&board, kiids, dir)?;
        if verbose {
            return items_json(&flipped);
        }
        let mut summaries = Vec::with_capacity(flipped.len());
        for item in &flipped {
            summaries.push(summarize_board_item(
                item,
                include_pads,
                enabled_copper.as_ref(),
            )?);
        }
        Ok(Value::Array(summaries))
    }
}

pub(super) fn summarize_footprint(
    fp: &FootprintInstance,
    include_pads: bool,
    enabled_copper: Option<&HashSet<BoardLayer>>,
) -> Result<Value> {
    let pos = fp.position.unwrap_or_default();
    let fp_layer = fp.layer();
    let lib_id = fp
        .definition
        .as_ref()
        .and_then(|d| d.id.as_ref())
        .map(|id| format!("{}:{}", id.library_nickname, id.entry_name))
        .unwrap_or_default();
    let mut obj = json!({
        "id": kiid_str(fp.id.as_ref()),
        "reference": pcb_field_text(fp.reference_field.as_ref()),
        "value": pcb_field_text(fp.value_field.as_ref()),
        "library_id": lib_id,
        "layer": fp_layer.as_str_name(),
        "x_mm": rounded_mm(pos.x_nm),
        "y_mm": rounded_mm(pos.y_nm),
        "orientation_deg": fp.orientation.map_or(0.0, |a| a.value_degrees),
        "ref_angle_deg": field_angle(fp.reference_field.as_ref()),
        "val_angle_deg": field_angle(fp.value_field.as_ref()),
    });
    if let Some(attrs) = summarize_footprint_attributes(fp.attributes.as_ref())
        && let Some(map) = obj.as_object_mut()
    {
        map.insert("attributes".into(), Value::Object(attrs));
    }
    if include_pads {
        let mut pads = Vec::new();
        visit_footprint_pads(fp, enabled_copper, |pad| pads.push(json!(pad)))?;
        if let Some(map) = obj.as_object_mut() {
            map.insert("pads".into(), Value::Array(pads));
        }
    }
    Ok(obj)
}

fn apply_footprint_attributes(
    slot: &mut Option<FootprintAttributes>,
    spec: &FootprintAttributesSpec,
) {
    let attrs = slot.get_or_insert_with(Default::default);
    if let Some(v) = spec.not_in_schematic {
        attrs.not_in_schematic = v;
    }
    if let Some(v) = spec.exclude_from_position_files {
        attrs.exclude_from_position_files = v;
    }
    if let Some(v) = spec.exclude_from_bom {
        attrs.exclude_from_bill_of_materials = v;
    }
    if let Some(v) = spec.do_not_populate {
        attrs.do_not_populate = v;
    }
    if let Some(v) = spec.exempt_from_courtyard_requirement {
        attrs.exempt_from_courtyard_requirement = v;
    }
}

fn summarize_footprint_attributes(
    attrs: Option<&FootprintAttributes>,
) -> Option<Map<String, Value>> {
    let a = attrs?;
    let mut map = Map::new();
    for (key, active) in [
        ("not_in_schematic", a.not_in_schematic),
        ("exclude_from_position_files", a.exclude_from_position_files),
        ("exclude_from_bom", a.exclude_from_bill_of_materials),
        ("do_not_populate", a.do_not_populate),
        (
            "exempt_from_courtyard_requirement",
            a.exempt_from_courtyard_requirement,
        ),
    ] {
        if active {
            map.insert(key.into(), Value::Bool(true));
        }
    }
    (!map.is_empty()).then_some(map)
}

#[derive(Serialize)]
struct BoardPad {
    pad: String,
    r#type: &'static str,
    layers: Vec<&'static str>,
    net: String,
    x_mm: f64,
    y_mm: f64,
}

#[derive(Serialize)]
struct PlacedPad<'a> {
    reference: &'a str,
    #[serde(flatten)]
    pad: BoardPad,
}

fn visit_footprint_pads(
    fp: &FootprintInstance,
    enabled_copper: Option<&HashSet<BoardLayer>>,
    mut visit: impl FnMut(BoardPad),
) -> Result<()> {
    let Some(def) = fp.definition.as_ref() else {
        return Ok(());
    };
    let fp_layer = fp.layer();
    for child in &def.items {
        if proto::parse_any_type_name(&child.type_url).ok() != Some(Pad::full_name().as_str()) {
            continue;
        }
        let pad: Pad = child.to_msg()?;
        let pos = pad.position.unwrap_or_default();
        let r#type = pad.r#type().as_str_name();
        let layers = pad_copper_layers(&pad, fp_layer, enabled_copper)
            .into_iter()
            .map(|l| l.as_str_name())
            .collect();
        visit(BoardPad {
            pad: pad.number,
            r#type,
            layers,
            net: pad.net.map(|n| n.name).unwrap_or_default(),
            x_mm: rounded_mm(pos.x_nm),
            y_mm: rounded_mm(pos.y_nm),
        });
    }
    Ok(())
}

fn set_pcb_field_text(slot: &mut Option<Field>, value: &str) {
    let field = slot.get_or_insert_with(Default::default);
    let bt = field.text.get_or_insert_with(Default::default);
    let text = bt.text.get_or_insert_with(Default::default);
    text.text = value.to_owned();
}

fn field_angle(field: Option<&Field>) -> Option<f64> {
    Some(
        field?
            .text
            .as_ref()?
            .text
            .as_ref()?
            .attributes
            .as_ref()?
            .angle?
            .value_degrees,
    )
}

fn apply_pcb_field_layout(
    slot: &mut Option<Field>,
    pos_mm: Option<PointMm>,
    visible: Option<bool>,
) -> Result<()> {
    if let Some(pos) = pos_mm {
        let v = geometry::vector2_mm(pos.x_mm, pos.y_mm)?;
        let field = slot.get_or_insert_with(Default::default);
        let bt = field.text.get_or_insert_with(Default::default);
        let text = bt.text.get_or_insert_with(Default::default);
        text.position = Some(v);
    }
    if let Some(vis) = visible {
        let field = slot.get_or_insert_with(Default::default);
        field.visible = vis;
        if let Some(attrs) = field
            .text
            .as_mut()
            .and_then(|bt| bt.text.as_mut())
            .and_then(|t| t.attributes.as_mut())
        {
            attrs.visible = vis;
        }
    }
    Ok(())
}

fn find_matching_footprint_index(
    footprints: &[FootprintInstance],
    reference: Option<&str>,
    id: Option<&str>,
) -> Result<usize> {
    ensure!(
        reference.is_some() || id.is_some(),
        "footprint move requires `reference`, `id`, or both"
    );
    if let Some(wanted_id) = id {
        ensure!(!wanted_id.trim().is_empty(), "id must be non-empty");
    }
    let matching_indices: Vec<usize> = footprints
        .iter()
        .enumerate()
        .filter_map(|(idx, fp)| {
            if let Some(wanted_id) = id
                && kiid_str(fp.id.as_ref()) != wanted_id
            {
                return None;
            }
            if let Some(wanted_ref) = reference
                && pcb_field_text(fp.reference_field.as_ref()) != wanted_ref
            {
                return None;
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
        [] => bail!("footprint `{label}` not found on board"),
        [idx] => Ok(*idx),
        many => bail!(
            "reference `{label}` matches {} footprints on board; pass `id` to disambiguate",
            many.len()
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pcb_place_footprints_rejects_duplicate_references_before_ipc() {
        let mut session = Session::new(crate::Config {
            allow_writes: true,
            ..Default::default()
        })
        .expect("create writable session");
        let mk = |reference: &str| PlaceFootprintSpec {
            library_id: "MountingHole:MountingHole_3.2mm_M3".into(),
            x_mm: 10.0,
            y_mm: 10.0,
            reference: Some(reference.into()),
            value: None,
            angle_deg: None,
            layer: None,
            attributes: None,
        };
        let err = session
            .pcb_place_footprints("1", &[mk("H1"), mk(" H1 ")], true, false)
            .expect_err("duplicate footprint reference must fail closed");
        assert!(err.to_string().contains("duplicate footprint reference"));
    }

    #[test]
    fn footprint_attributes_apply_selectively_and_surface_in_summary() {
        let mut fp = FootprintInstance {
            id: Some(Kiid {
                value: "uuid-h1".into(),
            }),
            attributes: Some(FootprintAttributes {
                exclude_from_bill_of_materials: true,
                exclude_from_position_files: true,
                ..Default::default()
            }),
            ..Default::default()
        };
        set_pcb_field_text(&mut fp.reference_field, "H1");
        set_pcb_field_text(&mut fp.value_field, "M3");

        let spec: FootprintAttributesSpec =
            serde_json::from_value(json!({ "not_in_schematic": true }))
                .expect("deserialize attributes");
        apply_footprint_attributes(&mut fp.attributes, &spec);

        let attrs = fp.attributes.as_ref().expect("attributes set");
        assert!(attrs.not_in_schematic);
        assert!(attrs.exclude_from_bill_of_materials);
        assert!(attrs.exclude_from_position_files);
        assert!(!attrs.do_not_populate);

        let summary = summarize_footprint(&fp, false, None).expect("summarize footprint");
        assert_eq!(
            summary["attributes"],
            json!({
                "not_in_schematic": true,
                "exclude_from_position_files": true,
                "exclude_from_bom": true,
            })
        );

        let plain = FootprintInstance::default();
        let plain_summary = summarize_footprint(&plain, false, None).expect("summarize plain");
        assert!(plain_summary.get("attributes").is_none());
    }

    #[test]
    fn find_matching_footprint_index_rejects_blank_id_and_reports_ref_id_mismatch() {
        let mut r1 = FootprintInstance {
            id: Some(Kiid {
                value: "uuid-r1".into(),
            }),
            ..Default::default()
        };
        set_pcb_field_text(&mut r1.reference_field, "R1");
        let unset_id = FootprintInstance::default();
        let fps = [r1, unset_id];

        assert!(find_matching_footprint_index(&fps, None, Some("")).is_err());
        assert!(find_matching_footprint_index(&fps, None, Some("   ")).is_err());
        assert_eq!(
            find_matching_footprint_index(&fps, None, Some("uuid-r1")).expect("match by id"),
            0
        );
        let mismatch = find_matching_footprint_index(&fps, Some("R1"), Some("uuid-other"))
            .expect_err("mismatched reference and id must fail closed");
        let msg = mismatch.to_string();
        assert!(msg.contains("R1") && msg.contains("uuid-other"), "{msg}");
    }

    #[test]
    fn pcb_flip_items_rejects_blank_uuids_before_ipc() {
        let mut session = Session::new(crate::Config {
            allow_writes: true,
            ..Default::default()
        })
        .expect("create writable session");
        let board = proto::kiapi::common::types::DocumentSpecifier {
            r#type: DocumentType::DoctypePcb as i32,
            ..Default::default()
        };
        let handle = session.remember(board).expect("remember board")["handle"]
            .as_str()
            .expect("handle")
            .to_owned();
        let err = session
            .pcb_flip_items(
                &handle,
                &["   ".to_owned()],
                FlipDirection::LeftRight,
                true,
                false,
            )
            .expect_err("blank UUID must fail closed before IPC");
        assert!(err.to_string().contains("non-empty"));
    }
}
