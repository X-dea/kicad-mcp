//! Silkscreen coverage, orientation, and via/pad visual-overlap audits.

use std::collections::HashMap;

use anyhow::{Context, Result, ensure};
use kicad_ipc_client::{Client, geometry};
use kicad_ipc_proto as proto;
use proto::kiapi::{
    board::types::{BoardLayer, BoardText, FootprintInstance, Via},
    common::types::{DocumentSpecifier, Text},
};
use serde_json::{Value, json};

use super::{SilkscreenAuditSpec, pads::PadTarget, routing::via_outer_radius_mm};
use crate::{
    kiid_str,
    pcb::{pcb_field_text, via_copper_layers},
    rounded_mm,
};

/// Summary and violation list produced by [`audit_silkscreen`].
pub(super) struct SilkscreenAuditReport {
    pub(super) required_footprints: usize,
    pub(super) visible_references: usize,
    pub(super) coverage_pct: f64,
    pub(super) violations: Vec<Value>,
}

/// KiCad's axis-aligned box includes rotation and text justification.
pub(super) struct Bounds {
    pub(super) left: f64,
    pub(super) top: f64,
    pub(super) right: f64,
    pub(super) bottom: f64,
}

struct SilkscreenObstacles<'a> {
    bounds: &'a HashMap<String, Bounds>,
    vias: &'a [Via],
    pads: Vec<(&'a PadTarget, &'a Bounds)>,
    spec: &'a SilkscreenAuditSpec,
}

struct SilkscreenLabel<'a> {
    text: &'a Text,
    text_id: &'a str,
    layer: BoardLayer,
    item_kind: &'static str,
    label: &'a str,
    item_id: &'a str,
}

/// Collect visible text and pad boxes in one request for the overlap check.
pub(super) fn load_bounds(
    client: &mut Client,
    board: &DocumentSpecifier,
    footprints: &[FootprintInstance],
    board_texts: &[BoardText],
    pads: &[PadTarget],
) -> Result<HashMap<String, Bounds>> {
    let mut ids = footprints
        .iter()
        .filter_map(visible_reference)
        .chain(board_texts.iter().filter(|bt| is_silk(bt)))
        .map(|bt| bt.id.clone().context("silkscreen text has no ID"))
        .collect::<Result<Vec<_>>>()?;
    if ids.is_empty() {
        return Ok(HashMap::new());
    }
    ids.extend(
        pads.iter()
            .filter(|p| {
                p.layers
                    .iter()
                    .any(|l| matches!(l, BoardLayer::BlFCu | BoardLayer::BlBCu))
            })
            .map(|p| p.id.clone()),
    );
    client
        .item_bounding_boxes(board, &ids)?
        .into_iter()
        .map(|(id, bbox)| {
            let pos = bbox.position.context("missing bounding box origin")?;
            let size = bbox.size.context("missing bounding box size")?;
            ensure!(
                size.x_nm >= 0 && size.y_nm >= 0,
                "invalid bounding box size for {id}"
            );
            let left = geometry::nm_to_mm(pos.x_nm);
            let top = geometry::nm_to_mm(pos.y_nm);
            Ok((
                id,
                Bounds {
                    left,
                    top,
                    right: left + geometry::nm_to_mm(size.x_nm),
                    bottom: top + geometry::nm_to_mm(size.y_nm),
                },
            ))
        })
        .collect()
}

fn visible_reference(fp: &FootprintInstance) -> Option<&BoardText> {
    fp.reference_field
        .as_ref()
        .filter(|f| f.visible)?
        .text
        .as_ref()
        .filter(|bt| is_silk(bt))
}

fn is_silk(bt: &BoardText) -> bool {
    matches!(bt.layer(), BoardLayer::BlFSilkS | BoardLayer::BlBSilkS)
        && bt.text.as_ref().is_some_and(|t| !t.text.trim().is_empty())
}

/// Audits silkscreen reference coverage, `0°` horizontal orientation, and
/// visual overlap with same-side vias and footprint pads.
pub(super) fn audit_silkscreen(
    footprints: &[FootprintInstance],
    board_texts: &[BoardText],
    vias: &[Via],
    pads: &[PadTarget],
    spec: &SilkscreenAuditSpec,
    bounds: &HashMap<String, Bounds>,
) -> SilkscreenAuditReport {
    let obstacles = SilkscreenObstacles {
        vias,
        pads: pads
            .iter()
            .filter_map(|p| Some((p, bounds.get(&p.id.value)?)))
            .collect(),
        spec,
        bounds,
    };
    let mut violations = Vec::new();
    let mut required_footprints: usize = 0;
    let mut visible_references: usize = 0;

    for fp in footprints {
        let reference = pcb_field_text(fp.reference_field.as_ref());
        let exempt = is_reference_exempt(fp);
        let visible = visible_reference(fp);

        if !exempt {
            required_footprints = required_footprints.saturating_add(1);
            if visible.is_some() {
                visible_references = visible_references.saturating_add(1);
            } else if spec.require_reference_visible {
                let pos = fp.position.unwrap_or_default();
                violations.push(json!({
                    "kind": "missing_reference_silkscreen",
                    "reference": reference,
                    "item_id": kiid_str(fp.id.as_ref()),
                    "x_mm": rounded_mm(pos.x_nm),
                    "y_mm": rounded_mm(pos.y_nm),
                }));
            }
        }

        if let Some(bt) = visible
            && let Some(text) = bt.text.as_ref()
        {
            check_silk_text(
                &SilkscreenLabel {
                    text,
                    text_id: kiid_str(bt.id.as_ref()),
                    layer: bt.layer(),
                    item_kind: "footprint_reference",
                    label: &reference,
                    item_id: kiid_str(fp.id.as_ref()),
                },
                &obstacles,
                &mut violations,
            );
        }
    }

    for bt in board_texts.iter().filter(|bt| is_silk(bt)) {
        let Some(text) = bt.text.as_ref() else {
            continue;
        };
        let silk_layer = bt.layer();
        check_silk_text(
            &SilkscreenLabel {
                text,
                text_id: kiid_str(bt.id.as_ref()),
                layer: silk_layer,
                item_kind: "board_text",
                label: &text.text,
                item_id: kiid_str(bt.id.as_ref()),
            },
            &obstacles,
            &mut violations,
        );
    }

    let coverage_pct = if required_footprints == 0 {
        100.0
    } else {
        ((visible_references as f64 / required_footprints as f64) * 10_000.0).round() / 100.0
    };

    SilkscreenAuditReport {
        required_footprints,
        visible_references,
        coverage_pct,
        violations,
    }
}

fn is_reference_exempt(fp: &FootprintInstance) -> bool {
    fp.attributes.as_ref().is_some_and(|a| {
        a.not_in_schematic || a.exclude_from_bill_of_materials || a.do_not_populate
    })
}

fn check_silk_text(
    item: &SilkscreenLabel<'_>,
    obstacles: &SilkscreenObstacles<'_>,
    violations: &mut Vec<Value>,
) {
    let text = item.text;
    let silk_layer = item.layer;
    let spec = obstacles.spec;
    let pos = text.position.unwrap_or_default();
    let attrs = text.attributes.as_ref();
    let angle_deg = attrs
        .and_then(|a| a.angle)
        .map_or(0.0, |a| a.value_degrees)
        .rem_euclid(180.0);

    if spec.require_horizontal {
        let dev = angle_deg.min(180.0 - angle_deg);
        if dev > 1.0 {
            violations.push(json!({
                "kind": "non_horizontal_silkscreen",
                "item_kind": item.item_kind,
                "label": item.label,
                "item_id": item.item_id,
                "layer": silk_layer.as_str_name(),
                "x_mm": rounded_mm(pos.x_nm),
                "y_mm": rounded_mm(pos.y_nm),
                "angle_deg": (angle_deg * 100.0).round() / 100.0,
            }));
        }
    }

    if !spec.check_via_pad_overlap {
        return;
    }

    let Some(bounds) = obstacles.bounds.get(item.text_id) else {
        return;
    };
    let side_copper = if silk_layer == BoardLayer::BlBSilkS {
        BoardLayer::BlBCu
    } else {
        BoardLayer::BlFCu
    };

    for via in obstacles.vias {
        let Some(vpos) = via.position else { continue };
        let vx = geometry::nm_to_mm(vpos.x_nm);
        let vy = geometry::nm_to_mm(vpos.y_nm);
        let vr = via_outer_radius_mm(via);
        let dx = vx - vx.clamp(bounds.left, bounds.right);
        let dy = vy - vy.clamp(bounds.top, bounds.bottom);
        if dx.hypot(dy) < vr && via_copper_layers(via, None).contains(&side_copper) {
            violations.push(json!({
                "kind": "silkscreen_over_via",
                "item_kind": item.item_kind,
                "label": item.label,
                "item_id": item.item_id,
                "layer": silk_layer.as_str_name(),
                "x_mm": rounded_mm(pos.x_nm),
                "y_mm": rounded_mm(pos.y_nm),
                "via_id": kiid_str(via.id.as_ref()),
                "via_mm": { "x_mm": geometry::round_mm(vx), "y_mm": geometry::round_mm(vy) },
            }));
            return;
        }
    }

    for &(pad, other) in &obstacles.pads {
        if !pad.layers.contains(&side_copper) {
            continue;
        }
        if bounds.left < other.right
            && bounds.right > other.left
            && bounds.top < other.bottom
            && bounds.bottom > other.top
        {
            violations.push(json!({
                "kind": "silkscreen_over_pad",
                "item_kind": item.item_kind,
                "label": item.label,
                "item_id": item.item_id,
                "layer": silk_layer.as_str_name(),
                "x_mm": rounded_mm(pos.x_nm),
                "y_mm": rounded_mm(pos.y_nm),
                "pad_reference": pad.reference,
                "pad_number": pad.number,
            }));
            return;
        }
    }
}
