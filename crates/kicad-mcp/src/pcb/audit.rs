//! Native audits of PCB track/arc angles and circular copper keepouts.

use std::{
    collections::{BTreeMap, HashSet},
    f64::consts::TAU,
};

use anyhow::{Result, ensure};
use kicad_ipc_client::geometry;
use kicad_ipc_proto as proto;
use prost::Name;
use proto::kiapi::{
    board::types::{Arc as BoardArc, BoardLayer, FootprintInstance, Pad, Track, Via},
    common::types::{DocumentType, KiCadObjectType},
};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};

use super::{pad_copper_layers, pcb_field_text, via_copper_layers};
use crate::{PointMm, Session, kiid_str, rounded_mm};

/// Circular copper keepout zone.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct KeepoutCircleSpec {
    /// Label (e.g. `H1`, `M3_TL`).
    label: String,
    /// Center in mm.
    center_mm: PointMm,
    /// Minimum clearance radius from tracks/vias in mm.
    radius_mm: f64,
}

/// Native DFM geometry audit request.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct GeometryAuditRequest {
    /// Active PCB handle.
    handle: String,
    /// Min interior bend angle between same-layer tracks in degrees (default
    /// `130`).
    min_angle_deg: Option<f64>,
    /// Explicit circular keepouts to check against tracks and vias.
    #[serde(default)]
    keepouts: Vec<KeepoutCircleSpec>,
    /// Auto keepout radius in mm around detected mounting holes (e.g. `3.5` for
    /// M3).
    auto_mounting_hole_radius_mm: Option<f64>,
}

impl Session {
    /// Runs native Rust DFM geometry checks that KiCad DRC does not perform:
    ///
    /// 1. Flags degree-2 same-layer track/arc bends sharper than
    ///    `min_angle_deg` (catching 90° right angles and acute acid traps) and
    ///    degree-3+ junctions with acute angles (`< 89.5°`).
    /// 2. Flags copper tracks, arc tracks, and vias encroaching inside circular
    ///    keepout regions (explicit `keepouts` plus optional auto-detected
    ///    mounting holes).
    pub(crate) fn pcb_audit_geometry(&mut self, req: GeometryAuditRequest) -> Result<Value> {
        let min_angle_deg = req.min_angle_deg.unwrap_or(130.0);
        ensure!(
            min_angle_deg.is_finite() && (0.0..=180.0).contains(&min_angle_deg),
            "min_angle_deg must be within [0, 180]"
        );
        if let Some(r) = req.auto_mounting_hole_radius_mm {
            ensure!(
                r.is_finite() && r > 0.0,
                "auto_mounting_hole_radius_mm must be positive"
            );
        }
        for k in &req.keepouts {
            ensure!(
                k.radius_mm.is_finite()
                    && k.radius_mm > 0.0
                    && k.center_mm.x_mm.is_finite()
                    && k.center_mm.y_mm.is_finite(),
                "keepout `{}` must have finite center coordinates and positive radius_mm",
                k.label
            );
        }
        let board = self.require_document(&req.handle, DocumentType::DoctypePcb)?;
        let items = self.client()?.get_items(
            &board,
            &[
                KiCadObjectType::KotPcbTrace,
                KiCadObjectType::KotPcbArc,
                KiCadObjectType::KotPcbVia,
                KiCadObjectType::KotPcbFootprint,
            ],
        )?;

        let mut tracks = Vec::new();
        let mut arcs = Vec::new();
        let mut vias = Vec::new();
        let mut keepouts = req.keepouts;
        let mut covered_vertices: HashSet<(i32, i64, i64)> = HashSet::new();

        for item in items {
            let type_name = proto::parse_any_type_name(&item.type_url)?;
            if type_name == Track::full_name() {
                tracks.push(item.to_msg::<Track>()?);
            } else if type_name == BoardArc::full_name() {
                arcs.push(item.to_msg::<BoardArc>()?);
            } else if type_name == Via::full_name() {
                let via: Via = item.to_msg()?;
                record_via_covered_vertices(&via, &mut covered_vertices);
                vias.push(via);
            } else if type_name == FootprintInstance::full_name() {
                let fp: FootprintInstance = item.to_msg()?;
                let fp_layer = fp.layer();
                if let Some(def) = fp.definition.as_ref() {
                    for child in &def.items {
                        if proto::parse_any_type_name(&child.type_url).ok()
                            == Some(Pad::full_name().as_str())
                        {
                            let pad: Pad = child.to_msg()?;
                            if let Some(pos) = pad.position {
                                for layer in pad_copper_layers(&pad, fp_layer, None) {
                                    covered_vertices.insert((layer as i32, pos.x_nm, pos.y_nm));
                                }
                            }
                        }
                    }
                }
                if let Some(radius_mm) = req.auto_mounting_hole_radius_mm {
                    let reference = pcb_field_text(fp.reference_field.as_ref());
                    let lib_name = fp
                        .definition
                        .as_ref()
                        .and_then(|d| d.id.as_ref())
                        .map(|id| format!("{}:{}", id.library_nickname, id.entry_name))
                        .unwrap_or_default();
                    if lib_name.to_lowercase().contains("mountinghole") {
                        let pos = fp.position.unwrap_or_default();
                        keepouts.push(KeepoutCircleSpec {
                            label: reference,
                            center_mm: PointMm {
                                x_mm: geometry::nm_to_mm(pos.x_nm),
                                y_mm: geometry::nm_to_mm(pos.y_nm),
                            },
                            radius_mm,
                        });
                    }
                }
            }
        }

        let angle_violations = audit_track_angles(&tracks, &arcs, min_angle_deg, &covered_vertices);
        let keepout_violations = audit_keepout_circles(&tracks, &arcs, &vias, &keepouts);

        Ok(json!({
            "passed": angle_violations.is_empty() && keepout_violations.is_empty(),
            "min_angle_deg": min_angle_deg,
            "checked_tracks": tracks.len(),
            "checked_arcs": arcs.len(),
            "checked_vias": vias.len(),
            "checked_keepouts": keepouts.len(),
            "angle_violation_count": angle_violations.len(),
            "angle_violations": angle_violations,
            "keepout_violation_count": keepout_violations.len(),
            "keepout_violations": keepout_violations,
        }))
    }
}

struct OutgoingSegment {
    ux: f64,
    uy: f64,
    net: String,
}

type VertexKey = (i32, i64, i64);

fn record_via_covered_vertices(via: &Via, covered_vertices: &mut HashSet<VertexKey>) {
    if let Some(pos) = via.position {
        for layer in via_copper_layers(via, None) {
            covered_vertices.insert((layer as i32, pos.x_nm, pos.y_nm));
        }
    }
}

fn audit_track_angles(
    tracks: &[Track],
    arcs: &[BoardArc],
    min_angle_deg: f64,
    covered_vertices: &HashSet<VertexKey>,
) -> Vec<Value> {
    // Group outgoing direction vectors by (layer, exact nanometre vertex).
    let mut vertices: BTreeMap<VertexKey, Vec<OutgoingSegment>> = BTreeMap::new();
    for track in tracks {
        let Some(start) = track.start else { continue };
        let Some(end) = track.end else { continue };
        let dx = geometry::nm_to_mm(end.x_nm.saturating_sub(start.x_nm));
        let dy = geometry::nm_to_mm(end.y_nm.saturating_sub(start.y_nm));
        let len = dx.hypot(dy);
        if len < 1e-6 {
            continue;
        }
        let net = track
            .net
            .as_ref()
            .map(|n| n.name.clone())
            .unwrap_or_default();
        vertices
            .entry((track.layer, start.x_nm, start.y_nm))
            .or_default()
            .push(OutgoingSegment {
                ux: dx / len,
                uy: dy / len,
                net: net.clone(),
            });
        vertices
            .entry((track.layer, end.x_nm, end.y_nm))
            .or_default()
            .push(OutgoingSegment {
                ux: -dx / len,
                uy: -dy / len,
                net,
            });
    }

    for arc in arcs {
        let (Some(start), Some(end)) = (arc.start, arc.end) else {
            continue;
        };
        let Some(geom) = arc_geometry(arc) else {
            continue;
        };
        let Some(((sux, suy), (eux, euy))) = arc_endpoint_tangents(&geom) else {
            continue;
        };
        let net = arc.net.as_ref().map(|n| n.name.clone()).unwrap_or_default();
        vertices
            .entry((arc.layer, start.x_nm, start.y_nm))
            .or_default()
            .push(OutgoingSegment {
                ux: sux,
                uy: suy,
                net: net.clone(),
            });
        vertices
            .entry((arc.layer, end.x_nm, end.y_nm))
            .or_default()
            .push(OutgoingSegment {
                ux: eux,
                uy: euy,
                net,
            });
    }

    let mut violations = Vec::new();
    for ((layer_raw, x_nm, y_nm), dirs) in vertices {
        let key = (layer_raw, x_nm, y_nm);
        let layer_name = BoardLayer::try_from(layer_raw)
            .map(|l| l.as_str_name())
            .unwrap_or("BL_UNKNOWN");
        // Degree-2 free trace bends are checked against min_angle_deg (e.g.
        // 130°). Bends centered inside a via or pad, and degree-3+ T/Y
        // junctions, only flag acute acid traps (< 89.5°).
        let threshold = if dirs.len() == 2 && !covered_vertices.contains(&key) {
            min_angle_deg
        } else {
            min_angle_deg.min(89.5)
        };
        for (i, seg_a) in dirs.iter().enumerate() {
            for seg_b in dirs.iter().skip(i.saturating_add(1)) {
                let dot = (seg_a.ux * seg_b.ux + seg_a.uy * seg_b.uy).clamp(-1.0, 1.0);
                let angle_deg = dot.acos().to_degrees();
                if angle_deg < threshold {
                    violations.push(json!({
                        "layer": layer_name,
                        "net": seg_a.net,
                        "x_mm": rounded_mm(x_nm),
                        "y_mm": rounded_mm(y_nm),
                        "angle_deg": (angle_deg * 100.0).round() / 100.0,
                        "min_angle_deg": threshold,
                    }));
                }
            }
        }
    }
    violations
}

fn audit_keepout_circles(
    tracks: &[Track],
    arcs: &[BoardArc],
    vias: &[Via],
    keepouts: &[KeepoutCircleSpec],
) -> Vec<Value> {
    let mut violations = Vec::new();
    for keepout in keepouts {
        let cx = keepout.center_mm.x_mm;
        let cy = keepout.center_mm.y_mm;

        for track in tracks {
            let (Some(start), Some(end)) = (track.start, track.end) else {
                continue;
            };
            let x1 = geometry::nm_to_mm(start.x_nm);
            let y1 = geometry::nm_to_mm(start.y_nm);
            let x2 = geometry::nm_to_mm(end.x_nm);
            let y2 = geometry::nm_to_mm(end.y_nm);
            let half_w = track
                .width
                .map_or(0.0, |w| geometry::nm_to_mm(w.value_nm) / 2.0);
            let edge_dist = point_to_segment_distance(cx, cy, x1, y1, x2, y2) - half_w;
            if edge_dist < keepout.radius_mm {
                violations.push(json!({
                    "keepout": keepout.label,
                    "item_type": "track",
                    "item_id": kiid_str(track.id.as_ref()),
                    "net": track.net.as_ref().map(|n| n.name.as_str()).unwrap_or(""),
                    "layer": track.layer().as_str_name(),
                    "edge_distance_mm": (edge_dist * 1000.0).round() / 1000.0,
                    "required_radius_mm": keepout.radius_mm,
                }));
            }
        }

        for arc in arcs {
            let Some(geom) = arc_geometry(arc) else {
                continue;
            };
            let half_w = arc
                .width
                .map_or(0.0, |w| geometry::nm_to_mm(w.value_nm) / 2.0);
            let edge_dist = point_to_arc_distance(cx, cy, &geom) - half_w;
            if edge_dist < keepout.radius_mm {
                violations.push(json!({
                    "keepout": keepout.label,
                    "item_type": "arc",
                    "item_id": kiid_str(arc.id.as_ref()),
                    "net": arc.net.as_ref().map(|n| n.name.as_str()).unwrap_or(""),
                    "layer": arc.layer().as_str_name(),
                    "edge_distance_mm": (edge_dist * 1000.0).round() / 1000.0,
                    "required_radius_mm": keepout.radius_mm,
                }));
            }
        }

        for via in vias {
            let Some(pos) = via.position else { continue };
            let vx = geometry::nm_to_mm(pos.x_nm);
            let vy = geometry::nm_to_mm(pos.y_nm);
            let via_radius = via
                .pad_stack
                .as_ref()
                .map(|ps| {
                    ps.copper_layers
                        .iter()
                        .filter_map(|l| l.size)
                        .map(|sz| geometry::nm_to_mm(sz.x_nm.max(sz.y_nm)) / 2.0)
                        .fold(0.0_f64, f64::max)
                })
                .unwrap_or(0.0);
            let edge_dist = (vx - cx).hypot(vy - cy) - via_radius;
            if edge_dist < keepout.radius_mm {
                violations.push(json!({
                    "keepout": keepout.label,
                    "item_type": "via",
                    "item_id": kiid_str(via.id.as_ref()),
                    "net": via.net.as_ref().map(|n| n.name.as_str()).unwrap_or(""),
                    "x_mm": geometry::round_mm(vx),
                    "y_mm": geometry::round_mm(vy),
                    "edge_distance_mm": (edge_dist * 1000.0).round() / 1000.0,
                    "required_radius_mm": keepout.radius_mm,
                }));
            }
        }
    }
    violations
}

enum ArcGeometry {
    Circular {
        cx: f64,
        cy: f64,
        radius: f64,
        start: (f64, f64),
        end: (f64, f64),
        /// `+1.0` when `start -> mid -> end` proceeds CCW, `-1.0` for CW.
        winding: f64,
        full_circle: bool,
    },
    Segment {
        start: (f64, f64),
        end: (f64, f64),
    },
}

fn arc_geometry(arc: &BoardArc) -> Option<ArcGeometry> {
    let (start, mid, end) = (arc.start?, arc.mid?, arc.end?);
    let x1 = geometry::nm_to_mm(start.x_nm);
    let y1 = geometry::nm_to_mm(start.y_nm);
    let x2 = geometry::nm_to_mm(mid.x_nm);
    let y2 = geometry::nm_to_mm(mid.y_nm);
    let x3 = geometry::nm_to_mm(end.x_nm);
    let y3 = geometry::nm_to_mm(end.y_nm);

    let bx = x2 - x1;
    let by = y2 - y1;
    let cx = x3 - x1;
    let cy = y3 - y1;
    let b_len = bx.hypot(by);
    let c_len = cx.hypot(cy);

    if c_len < 1e-6 {
        if b_len < 1e-6 {
            return None;
        }
        return Some(ArcGeometry::Circular {
            cx: x1 + bx * 0.5,
            cy: y1 + by * 0.5,
            radius: b_len * 0.5,
            start: (x1, y1),
            end: (x3, y3),
            winding: 1.0,
            full_circle: true,
        });
    }

    let cross = bx * cy - by * cx;
    let det = 2.0 * cross;
    if det.abs() <= 1e-12 * b_len * c_len {
        return Some(ArcGeometry::Segment {
            start: (x1, y1),
            end: (x3, y3),
        });
    }

    let b_sq = bx * bx + by * by;
    let c_sq = cx * cx + cy * cy;
    let ux = (cy * b_sq - by * c_sq) / det;
    let uy = (bx * c_sq - cx * b_sq) / det;
    let radius = ux.hypot(uy);
    if !radius.is_finite() || radius < 1e-6 {
        return Some(ArcGeometry::Segment {
            start: (x1, y1),
            end: (x3, y3),
        });
    }

    Some(ArcGeometry::Circular {
        cx: x1 + ux,
        cy: y1 + uy,
        radius,
        start: (x1, y1),
        end: (x3, y3),
        winding: if cross > 0.0 { 1.0 } else { -1.0 },
        full_circle: false,
    })
}

fn arc_endpoint_tangents(geom: &ArcGeometry) -> Option<((f64, f64), (f64, f64))> {
    match *geom {
        ArcGeometry::Circular {
            cx,
            cy,
            radius,
            start,
            end,
            winding,
            full_circle,
        } => {
            if radius < 1e-6 {
                return None;
            }
            let rax = (start.0 - cx) / radius;
            let ray = (start.1 - cy) / radius;
            if full_circle {
                return Some(((-ray, rax), (ray, -rax)));
            }
            let rcx = (end.0 - cx) / radius;
            let rcy = (end.1 - cy) / radius;
            Some((
                (-winding * ray, winding * rax),
                (winding * rcy, -winding * rcx),
            ))
        }
        ArcGeometry::Segment { start, end } => {
            let dx = end.0 - start.0;
            let dy = end.1 - start.1;
            let len = dx.hypot(dy);
            if len < 1e-6 {
                return None;
            }
            Some(((dx / len, dy / len), (-dx / len, -dy / len)))
        }
    }
}

fn point_to_arc_distance(px: f64, py: f64, geom: &ArcGeometry) -> f64 {
    match *geom {
        ArcGeometry::Segment { start, end } => {
            point_to_segment_distance(px, py, start.0, start.1, end.0, end.1)
        }
        ArcGeometry::Circular {
            cx,
            cy,
            radius,
            start,
            end,
            winding,
            full_circle,
        } => {
            let dx = px - cx;
            let dy = py - cy;
            if full_circle {
                return (dx.hypot(dy) - radius).abs();
            }
            if dx == 0.0 && dy == 0.0 {
                return radius;
            }
            let theta_a = (start.1 - cy).atan2(start.0 - cx);
            let theta_c = (end.1 - cy).atan2(end.0 - cx);
            let theta_p = dy.atan2(dx);
            let (arc_sweep, p_sweep) = if winding > 0.0 {
                (
                    (theta_c - theta_a).rem_euclid(TAU),
                    (theta_p - theta_a).rem_euclid(TAU),
                )
            } else {
                (
                    (theta_a - theta_c).rem_euclid(TAU),
                    (theta_a - theta_p).rem_euclid(TAU),
                )
            };
            if p_sweep <= arc_sweep {
                (dx.hypot(dy) - radius).abs()
            } else {
                (px - start.0)
                    .hypot(py - start.1)
                    .min((px - end.0).hypot(py - end.1))
            }
        }
    }
}

fn point_to_segment_distance(px: f64, py: f64, x1: f64, y1: f64, x2: f64, y2: f64) -> f64 {
    let dx = x2 - x1;
    let dy = y2 - y1;
    let len_sq = dx * dx + dy * dy;
    if len_sq == 0.0 {
        return (px - x1).hypot(py - y1);
    }
    let t = (((px - x1) * dx + (py - y1) * dy) / len_sq).clamp(0.0, 1.0);
    let proj_x = x1 + t * dx;
    let proj_y = y1 + t * dy;
    (px - proj_x).hypot(py - proj_y)
}

#[cfg(test)]
mod tests {
    use proto::kiapi::board::types::Net;

    use super::*;
    use crate::pcb::routing::{TrackSpec, expand_track_segments};

    fn mk_track(x1: f64, y1: f64, x2: f64, y2: f64, width_mm: f64, layer: BoardLayer) -> Track {
        Track {
            start: Some(geometry::vector2_mm(x1, y1).expect("start")),
            end: Some(geometry::vector2_mm(x2, y2).expect("end")),
            width: Some(geometry::distance_mm(width_mm).expect("width")),
            layer: layer as i32,
            net: Some(Net {
                name: "/SIG".into(),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    fn mk_arc(
        start: (f64, f64),
        mid: (f64, f64),
        end: (f64, f64),
        width_mm: f64,
        layer: BoardLayer,
    ) -> BoardArc {
        BoardArc {
            start: Some(geometry::vector2_mm(start.0, start.1).expect("start")),
            mid: Some(geometry::vector2_mm(mid.0, mid.1).expect("mid")),
            end: Some(geometry::vector2_mm(end.0, end.1).expect("end")),
            width: Some(geometry::distance_mm(width_mm).expect("width")),
            layer: layer as i32,
            net: Some(Net {
                name: "/SIG".into(),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    #[test]
    fn angle_audit_flags_right_angle_bends_and_accepts_135_degree_miters() {
        let none = HashSet::new();
        let right_angle = vec![
            mk_track(0.0, 0.0, 10.0, 0.0, 0.25, BoardLayer::BlFCu),
            mk_track(10.0, 0.0, 10.0, 10.0, 0.25, BoardLayer::BlFCu),
        ];
        let violations = audit_track_angles(&right_angle, &[], 130.0, &none);
        assert_eq!(violations.len(), 1);
        assert_eq!(violations[0]["angle_deg"], 90.0);

        // Same 90-degree turn covered by a via/pad center passes.
        let mut covered = HashSet::new();
        covered.insert((BoardLayer::BlFCu as i32, 10_000_000, 0));
        assert!(audit_track_angles(&right_angle, &[], 130.0, &covered).is_empty());

        let mitered = vec![
            mk_track(0.0, 0.0, 8.0, 0.0, 0.25, BoardLayer::BlFCu),
            mk_track(8.0, 0.0, 10.0, 2.0, 0.25, BoardLayer::BlFCu),
            mk_track(10.0, 2.0, 10.0, 10.0, 0.25, BoardLayer::BlFCu),
        ];
        assert!(audit_track_angles(&mitered, &[], 130.0, &none).is_empty());

        // Standard 90-degree T-junction (degree 3) passes; acute 45-degree
        // branch fails.
        let tee = vec![
            mk_track(0.0, 0.0, 10.0, 0.0, 0.25, BoardLayer::BlFCu),
            mk_track(10.0, 0.0, 20.0, 0.0, 0.25, BoardLayer::BlFCu),
            mk_track(10.0, 0.0, 10.0, 10.0, 0.25, BoardLayer::BlFCu),
        ];
        assert!(audit_track_angles(&tee, &[], 130.0, &none).is_empty());

        let acute_tee = vec![
            mk_track(0.0, 0.0, 10.0, 0.0, 0.25, BoardLayer::BlFCu),
            mk_track(10.0, 0.0, 20.0, 0.0, 0.25, BoardLayer::BlFCu),
            mk_track(10.0, 0.0, 5.0, 5.0, 0.25, BoardLayer::BlFCu),
        ];
        assert_eq!(audit_track_angles(&acute_tee, &[], 130.0, &none).len(), 1);

        // Multiple violations are emitted in deterministic (layer, x, y) order.
        let multi = vec![
            mk_track(20.0, 0.0, 30.0, 0.0, 0.25, BoardLayer::BlFCu),
            mk_track(30.0, 0.0, 30.0, 10.0, 0.25, BoardLayer::BlFCu),
            mk_track(0.0, 0.0, 10.0, 0.0, 0.25, BoardLayer::BlFCu),
            mk_track(10.0, 0.0, 10.0, 10.0, 0.25, BoardLayer::BlFCu),
        ];
        let ordered = audit_track_angles(&multi, &[], 130.0, &none);
        assert_eq!(ordered.len(), 2);
        assert_eq!(ordered[0]["x_mm"], 10.0);
        assert_eq!(ordered[1]["x_mm"], 30.0);
    }

    #[test]
    fn angle_audit_includes_arc_endpoint_tangents_and_junction_degrees() {
        let none = HashSet::new();
        let inv_sqrt2 = std::f64::consts::FRAC_1_SQRT_2;
        // Quarter-circle arc centered at (10, 5) with radius 5 from (10, 0) to
        // (15, 5): start tangent is (+1, 0), end tangent back into arc is (0,
        // -1).
        let smooth_arc = mk_arc(
            (10.0, 0.0),
            (10.0 + 5.0 * inv_sqrt2, 5.0 - 5.0 * inv_sqrt2),
            (15.0, 5.0),
            0.25,
            BoardLayer::BlFCu,
        );

        // Smooth tangent joins at both arc endpoints pass.
        let smooth_tracks = vec![
            mk_track(0.0, 0.0, 10.0, 0.0, 0.25, BoardLayer::BlFCu),
            mk_track(15.0, 5.0, 15.0, 15.0, 0.25, BoardLayer::BlFCu),
        ];
        assert!(
            audit_track_angles(
                &smooth_tracks,
                std::slice::from_ref(&smooth_arc),
                130.0,
                &none
            )
            .is_empty()
        );

        // Track meeting the arc at a non-tangent 90-degree corner fails.
        let sharp_track = vec![mk_track(10.0, 10.0, 10.0, 0.0, 0.25, BoardLayer::BlFCu)];
        let sharp = audit_track_angles(
            &sharp_track,
            std::slice::from_ref(&smooth_arc),
            130.0,
            &none,
        );
        assert_eq!(sharp.len(), 1);
        assert_eq!(sharp[0]["angle_deg"], 90.0);

        // Track + track + arc forming a 90-degree T-junction at (10, 0) has
        // degree 3 and passes instead of falsely triggering the 130-degree
        // rule.
        let tee_tracks = vec![
            mk_track(0.0, 0.0, 10.0, 0.0, 0.25, BoardLayer::BlFCu),
            mk_track(10.0, 0.0, 10.0, 10.0, 0.25, BoardLayer::BlFCu),
        ];
        assert!(audit_track_angles(&tee_tracks, &[smooth_arc], 130.0, &none).is_empty());
    }

    #[test]
    fn blind_via_only_covers_its_spanned_copper_layers_in_angle_audit() {
        use proto::kiapi::board::types::{PadStack, PadStackLayer, ViaType};

        let blind_via = Via {
            position: Some(geometry::vector2_mm(10.0, 0.0).expect("via pos")),
            r#type: ViaType::VtBlindBuried as i32,
            pad_stack: Some(PadStack {
                copper_layers: vec![
                    PadStackLayer {
                        layer: BoardLayer::BlFCu as i32,
                        ..Default::default()
                    },
                    PadStackLayer {
                        layer: BoardLayer::BlIn1Cu as i32,
                        ..Default::default()
                    },
                ],
                ..Default::default()
            }),
            ..Default::default()
        };
        let mut covered = HashSet::new();
        record_via_covered_vertices(&blind_via, &mut covered);

        let top_bend = vec![
            mk_track(0.0, 0.0, 10.0, 0.0, 0.25, BoardLayer::BlFCu),
            mk_track(10.0, 0.0, 10.0, 10.0, 0.25, BoardLayer::BlFCu),
        ];
        assert!(audit_track_angles(&top_bend, &[], 130.0, &covered).is_empty());

        let bottom_bend = vec![
            mk_track(0.0, 0.0, 10.0, 0.0, 0.25, BoardLayer::BlBCu),
            mk_track(10.0, 0.0, 10.0, 10.0, 0.25, BoardLayer::BlBCu),
        ];
        let violations = audit_track_angles(&bottom_bend, &[], 130.0, &covered);
        assert_eq!(violations.len(), 1);
        assert_eq!(violations[0]["layer"], "BL_B_Cu");
    }

    #[test]
    fn keepout_audit_flags_tracks_and_arcs_entering_mounting_hole_courtyard() {
        let tracks = vec![
            mk_track(0.0, 2.0, 10.0, 2.0, 0.4, BoardLayer::BlFCu),
            mk_track(0.0, 8.0, 10.0, 8.0, 0.4, BoardLayer::BlFCu),
        ];
        let keepouts = vec![KeepoutCircleSpec {
            label: "H1".into(),
            center_mm: PointMm {
                x_mm: 5.0,
                y_mm: 0.0,
            },
            radius_mm: 3.5,
        }];
        let violations = audit_keepout_circles(&tracks, &[], &[], &keepouts);
        assert_eq!(violations.len(), 1);
        assert_eq!(violations[0]["keepout"], "H1");
        assert_eq!(violations[0]["edge_distance_mm"], 1.8);

        // Semicircle arc centered at (5, 0) with radius 2.0 (CCW) passes inside
        // the 3.5 mm keepout; semicircle with radius 5.0 stays outside.
        let inner_arc = mk_arc((7.0, 0.0), (5.0, 2.0), (3.0, 0.0), 0.4, BoardLayer::BlFCu);
        let outer_arc = mk_arc((10.0, 0.0), (5.0, -5.0), (0.0, 0.0), 0.4, BoardLayer::BlFCu);
        let arc_violations = audit_keepout_circles(&[], &[inner_arc, outer_arc], &[], &keepouts);
        assert_eq!(arc_violations.len(), 1);
        assert_eq!(arc_violations[0]["item_type"], "arc");
        assert_eq!(arc_violations[0]["keepout"], "H1");
        assert_eq!(arc_violations[0]["edge_distance_mm"], 1.8);

        // Keepout outside the arc's angular sweep measures distance to the
        // nearest endpoint rather than the full circle.
        let side_keepout = vec![KeepoutCircleSpec {
            label: "H2".into(),
            center_mm: PointMm {
                x_mm: 5.0,
                y_mm: -2.0,
            },
            radius_mm: 2.5,
        }];
        let upper_arc = mk_arc((7.0, 0.0), (5.0, 2.0), (3.0, 0.0), 0.4, BoardLayer::BlFCu);
        // Nearest points on upper_arc to (5, -2) are endpoints (7, 0) and
        // (3, 0) at sqrt(8) ~= 2.828 mm; minus 0.2 mm half-width = 2.628 mm >=
        // 2.5.
        assert!(audit_keepout_circles(&[], &[upper_arc], &[], &side_keepout).is_empty());
    }

    #[test]
    fn expand_track_segments_miters_right_angle_polylines_to_pass_angle_audit() {
        let spec = TrackSpec {
            start_mm: None,
            end_mm: None,
            points_mm: Some(vec![
                PointMm {
                    x_mm: 0.0,
                    y_mm: 0.0,
                },
                PointMm {
                    x_mm: 10.0,
                    y_mm: 0.0,
                },
                PointMm {
                    x_mm: 10.0,
                    y_mm: 10.0,
                },
            ]),
            miter_mm: Some(1.0),
            width_mm: Some(0.25),
            layer: None,
            net: None,
        };
        let segs = expand_track_segments(&spec).expect("mitered polyline");
        assert_eq!(segs.len(), 3);
        let tracks: Vec<Track> = segs
            .into_iter()
            .map(|(s, e)| Track {
                start: Some(s),
                end: Some(e),
                width: Some(geometry::distance_mm(0.25).expect("width")),
                layer: BoardLayer::BlFCu as i32,
                ..Default::default()
            })
            .collect();
        assert!(audit_track_angles(&tracks, &[], 130.0, &HashSet::new()).is_empty());

        // Short U-turn polyline also passes 130-degree angle audit without
        // collapsing into a 90-degree corner.
        let u_turn = TrackSpec {
            start_mm: None,
            end_mm: None,
            points_mm: Some(vec![
                PointMm {
                    x_mm: 0.0,
                    y_mm: 0.0,
                },
                PointMm {
                    x_mm: 5.0,
                    y_mm: 0.0,
                },
                PointMm {
                    x_mm: 5.0,
                    y_mm: 1.0,
                },
                PointMm {
                    x_mm: 0.0,
                    y_mm: 1.0,
                },
            ]),
            miter_mm: Some(1.0),
            width_mm: Some(0.25),
            layer: None,
            net: None,
        };
        let u_tracks: Vec<Track> = expand_track_segments(&u_turn)
            .expect("mitered u-turn")
            .into_iter()
            .map(|(s, e)| Track {
                start: Some(s),
                end: Some(e),
                width: Some(geometry::distance_mm(0.25).expect("width")),
                layer: BoardLayer::BlFCu as i32,
                ..Default::default()
            })
            .collect();
        assert!(audit_track_angles(&u_tracks, &[], 130.0, &HashSet::new()).is_empty());
    }
}
