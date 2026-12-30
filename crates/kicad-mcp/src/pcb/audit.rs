//! Native DFM, signal-integrity, and silkscreen geometry audits.

use std::collections::HashSet;

use anyhow::{Result, ensure};
use kicad_ipc_client::geometry;
use kicad_ipc_proto as proto;
use prost::Name;
use proto::kiapi::{
    board::types::{Arc as BoardArc, BoardText, FootprintInstance, Pad, Track, Via, Zone},
    common::types::{DocumentType, KiCadObjectType},
};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};

use self::{
    keepouts::audit_keepout_circles,
    pads::{PadTarget, load_terminal_shapes},
    routing::{
        audit_center_alignment, audit_octilinear_tracks, audit_redundant_tracks,
        audit_short_miters, audit_track_angles, record_via_covered_vertices,
    },
    silkscreen::audit_silkscreen,
    stackup::{audit_forbidden_layers, audit_reference_planes},
    topology::{Topology, VertexKey},
};
use super::{parse_copper_layer, pcb_field_text};
use crate::{PointMm, Session, default_true};

mod keepouts;
mod pads;
mod planar;
mod routing;
mod silkscreen;
mod stackup;
mod topology;

/// Circular clearance check for this audit.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct KeepoutCircleSpec {
    /// Label (e.g. `H1`, `M3_TL`).
    label: String,
    /// Center in mm.
    center_mm: PointMm,
    /// Minimum distance in mm from the center to the copper edge.
    radius_mm: f64,
}

/// Signal-over-reference-plane continuity check (e.g. `BL_B_Cu` over
/// `BL_In2_Cu`).
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct ReferencePlaneCheckSpec {
    /// Signal copper layer carrying traces (e.g. `"BL_B_Cu"`).
    signal_layer: String,
    /// Adjacent reference copper layer carrying filled copper zones (e.g.
    /// `"BL_In2_Cu"`).
    reference_layer: String,
}

/// Optional silkscreen coverage, orientation, and via/pad overlap checks.
#[derive(Debug, Clone, Deserialize, serde::Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct SilkscreenAuditSpec {
    /// Flag schematic/BOM footprints without a visible nonempty `Reference`
    /// on F.SilkS or B.SilkS (default `true`).
    #[serde(default = "default_true")]
    require_reference_visible: bool,
    /// Flag visible `F.SilkS`/`B.SilkS` references and board text rotated away
    /// from horizontal `0°`/`180°` (default `true`).
    #[serde(default = "default_true")]
    require_horizontal: bool,
    /// Flag visible silkscreen text overlapping same-side vias or pads
    /// (default `true`).
    #[serde(default = "default_true")]
    check_via_pad_overlap: bool,
}

/// Native DFM, stackup SI, and silkscreen geometry audit request.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct GeometryAuditRequest {
    /// Active PCB handle.
    handle: String,
    /// Fail when there are no tracks or arcs. Enable for routed board reviews.
    #[serde(default)]
    require_routing: bool,
    /// Min interior bend angle between same-layer tracks in degrees (default
    /// `130`).
    min_angle_deg: Option<f64>,
    /// Min diagonal chamfer length in mm for 45° corner miters (default `0.3`;
    /// pass `0` to disable).
    min_miter_length_mm: Option<f64>,
    /// Flag straight tracks deviating from `0°/45°/90°` octilinear directions
    /// (default `true`).
    #[serde(default = "default_true")]
    check_octilinear: bool,
    /// Flag free 90° T-junctions while permitting symmetric 45° Y-forks
    /// (default `false`).
    #[serde(default)]
    forbid_t_junctions: bool,
    /// Flag track endpoints inside same-net vias or pads that miss the center
    /// (default `true`).
    #[serde(default = "default_true")]
    check_center_alignment: bool,
    /// Flag same-layer same-net overlapping tracks and redundant track cycles
    /// (default `true`).
    #[serde(default = "default_true")]
    check_redundant_tracks: bool,
    /// Check tracks, arcs and vias on all layers against these circles.
    #[serde(default)]
    keepouts: Vec<KeepoutCircleSpec>,
    /// For footprints with `MountingHole` in the library ID (case-insensitive),
    /// check this radius in mm from the footprint origin. Omit to disable.
    auto_mounting_hole_radius_mm: Option<f64>,
    /// Copper layers where all traces/arcs are forbidden (e.g. `["BL_In1_Cu"]`
    /// for a dedicated GND plane).
    #[serde(default)]
    forbid_trace_layers: Vec<String>,
    /// Check filled reference zones along connected signal tracks and arcs
    /// between branches. Flag changes of plane net and gaps of at least 0.5 mm.
    #[serde(default)]
    reference_plane_checks: Vec<ReferencePlaneCheckSpec>,
    /// Optional silkscreen coverage, horizontal orientation and approximate
    /// via/pad overlap checks.
    silkscreen: Option<SilkscreenAuditSpec>,
}

impl Session {
    /// Checks caller-supplied geometry constraints without editing project
    /// rules. KiCad checks board and footprint rule areas in [`Self::pcb_drc`].
    pub(crate) fn pcb_audit_geometry(&mut self, req: GeometryAuditRequest) -> Result<Value> {
        let min_angle_deg = req.min_angle_deg.unwrap_or(130.0);
        ensure!(
            min_angle_deg.is_finite() && (0.0..=180.0).contains(&min_angle_deg),
            "min_angle_deg must be within [0, 180]"
        );
        let min_miter_length_mm = req.min_miter_length_mm.unwrap_or(0.3);
        ensure!(
            min_miter_length_mm.is_finite() && min_miter_length_mm >= 0.0,
            "min_miter_length_mm must be finite and non-negative"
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
        let mut forbidden_layers = HashSet::with_capacity(req.forbid_trace_layers.len());
        for name in &req.forbid_trace_layers {
            forbidden_layers.insert(parse_copper_layer(name)?);
        }
        let mut plane_checks = Vec::with_capacity(req.reference_plane_checks.len());
        for pair in &req.reference_plane_checks {
            let sig = parse_copper_layer(&pair.signal_layer)?;
            let ref_layer = parse_copper_layer(&pair.reference_layer)?;
            ensure!(
                sig != ref_layer,
                "reference_plane_checks signal_layer and reference_layer must be distinct (`{}`)",
                sig.as_str_name()
            );
            plane_checks.push((sig, ref_layer));
        }

        let board = self.require_document(&req.handle, DocumentType::DoctypePcb)?;
        let mut object_types = vec![
            KiCadObjectType::KotPcbTrace,
            KiCadObjectType::KotPcbArc,
            KiCadObjectType::KotPcbVia,
            KiCadObjectType::KotPcbFootprint,
        ];
        if !plane_checks.is_empty() {
            object_types.push(KiCadObjectType::KotPcbZone);
        }
        if req.silkscreen.is_some() {
            object_types.push(KiCadObjectType::KotPcbText);
        }
        let items = self.client()?.get_items(&board, &object_types)?;

        let mut tracks = Vec::new();
        let mut arcs = Vec::new();
        let mut vias = Vec::new();
        let mut footprints = Vec::new();
        let mut zones = Vec::new();
        let mut board_texts = Vec::new();
        let mut pad_targets: Vec<PadTarget> = Vec::new();
        let mut keepouts = req.keepouts;
        let mut covered_vertices: HashSet<VertexKey> = HashSet::new();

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
                let reference = pcb_field_text(fp.reference_field.as_ref());
                if let Some(def) = fp.definition.as_ref() {
                    for child in &def.items {
                        let child_type = proto::parse_any_type_name(&child.type_url)?;
                        if child_type == Pad::full_name() {
                            let pad: Pad = child.to_msg()?;
                            let Some(pos) = pad.position else {
                                continue;
                            };
                            if let Some(target) = PadTarget::from_pad(pad, &reference, fp_layer) {
                                for &layer in &target.layers {
                                    covered_vertices.insert((layer as i32, pos.x_nm, pos.y_nm));
                                }
                                pad_targets.push(target);
                            }
                        }
                    }
                }
                if let Some(radius_mm) = req.auto_mounting_hole_radius_mm {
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
                if req.silkscreen.is_some() {
                    footprints.push(fp);
                }
            } else if type_name == Zone::full_name() {
                zones.push(item.to_msg::<Zone>()?);
            } else if type_name == BoardText::full_name() {
                board_texts.push(item.to_msg::<BoardText>()?);
            }
        }

        let topology = Topology::new(&tracks, &arcs);
        let angle_violations = audit_track_angles(
            &topology,
            min_angle_deg,
            req.forbid_t_junctions,
            &covered_vertices,
        );
        let octilinear_violations = if req.check_octilinear {
            audit_octilinear_tracks(&tracks)
        } else {
            Vec::new()
        };
        let short_miter_violations =
            audit_short_miters(&tracks, &topology, min_miter_length_mm, &covered_vertices);
        let alignment_violations = if req.check_center_alignment {
            load_terminal_shapes(
                self.client()?,
                &board,
                &mut pad_targets,
                &topology,
                &covered_vertices,
            )?;
            audit_center_alignment(&tracks, &topology, &vias, &pad_targets, &covered_vertices)
        } else {
            Vec::new()
        };
        let redundant_track_violations = if req.check_redundant_tracks {
            audit_redundant_tracks(&tracks, &topology)
        } else {
            Vec::new()
        };

        let keepout_violations = audit_keepout_circles(&tracks, &arcs, &vias, &keepouts);

        let mut stackup_violations = audit_forbidden_layers(&tracks, &arcs, &forbidden_layers);
        stackup_violations.extend(audit_reference_planes(
            &topology,
            &vias,
            &pad_targets,
            &zones,
            &plane_checks,
        ));

        let silkscreen_report = if let Some(spec) = &req.silkscreen {
            let bounds = if spec.check_via_pad_overlap {
                silkscreen::load_bounds(
                    self.client()?,
                    &board,
                    &footprints,
                    &board_texts,
                    &pad_targets,
                )?
            } else {
                Default::default()
            };
            Some(audit_silkscreen(
                &footprints,
                &board_texts,
                &vias,
                &pad_targets,
                spec,
                &bounds,
            ))
        } else {
            None
        };

        let silkscreen_ok = silkscreen_report
            .as_ref()
            .is_none_or(|r| r.violations.is_empty());
        let has_routing = !tracks.is_empty() || !arcs.is_empty();
        let passed = (!req.require_routing || has_routing)
            && angle_violations.is_empty()
            && octilinear_violations.is_empty()
            && short_miter_violations.is_empty()
            && alignment_violations.is_empty()
            && redundant_track_violations.is_empty()
            && keepout_violations.is_empty()
            && stackup_violations.is_empty()
            && silkscreen_ok;

        let mut report = json!({
            "passed": passed,
            "has_routing": has_routing,
            "require_routing": req.require_routing,
            "silkscreen_checks": req.silkscreen,
            "min_angle_deg": min_angle_deg,
            "min_miter_length_mm": min_miter_length_mm,
            "checked_tracks": tracks.len(),
            "checked_arcs": arcs.len(),
            "checked_vias": vias.len(),
            "checked_keepouts": keepouts.len(),
            "angle_violation_count": angle_violations.len(),
            "angle_violations": angle_violations,
            "octilinear_violation_count": octilinear_violations.len(),
            "octilinear_violations": octilinear_violations,
            "short_miter_violation_count": short_miter_violations.len(),
            "short_miter_violations": short_miter_violations,
            "alignment_violation_count": alignment_violations.len(),
            "alignment_violations": alignment_violations,
            "redundant_track_violation_count": redundant_track_violations.len(),
            "redundant_track_violations": redundant_track_violations,
            "keepout_violation_count": keepout_violations.len(),
            "keepout_violations": keepout_violations,
        });

        if (!forbidden_layers.is_empty() || !plane_checks.is_empty())
            && let Some(obj) = report.as_object_mut()
        {
            obj.insert(
                "stackup_violation_count".into(),
                json!(stackup_violations.len()),
            );
            obj.insert(
                "stackup_violations".into(),
                Value::Array(stackup_violations),
            );
        }
        if let Some(silk) = silkscreen_report
            && let Some(obj) = report.as_object_mut()
        {
            obj.insert(
                "silkscreen_required_footprints".into(),
                json!(silk.required_footprints),
            );
            obj.insert(
                "silkscreen_visible_references".into(),
                json!(silk.visible_references),
            );
            obj.insert("silkscreen_coverage_pct".into(), json!(silk.coverage_pct));
            obj.insert(
                "silkscreen_violation_count".into(),
                json!(silk.violations.len()),
            );
            obj.insert(
                "silkscreen_violations".into(),
                Value::Array(silk.violations),
            );
        }
        Ok(report)
    }
}

#[cfg(test)]
mod tests {
    use proto::kiapi::{
        board::types::{
            BoardLayer, CopperZoneSettings, DrillProperties, Field, FootprintAttributes, Net,
            PadStack, PadStackLayer, PadType, ViaType, ZoneFilledPolygons, ZoneType,
            zone::Settings,
        },
        common::types::{
            Angle, Kiid, PolyLine, PolyLineNode, PolySet, PolygonWithHoles, Text, TextAttributes,
            Vector2, poly_line_node,
        },
    };

    use super::*;
    use crate::pcb::routing::{TrackSpec, expand_track_segments};

    fn mk_track(x1: f64, y1: f64, x2: f64, y2: f64, width_mm: f64, layer: BoardLayer) -> Track {
        mk_track_net(x1, y1, x2, y2, width_mm, layer, "/SIG")
    }

    fn mk_track_net(
        x1: f64,
        y1: f64,
        x2: f64,
        y2: f64,
        width_mm: f64,
        layer: BoardLayer,
        net: &str,
    ) -> Track {
        Track {
            start: Some(geometry::vector2_mm(x1, y1).expect("start")),
            end: Some(geometry::vector2_mm(x2, y2).expect("end")),
            width: Some(geometry::distance_mm(width_mm).expect("width")),
            layer: layer as i32,
            net: Some(Net {
                name: net.into(),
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

    fn mk_via(x: f64, y: f64, size_mm: f64, drill_mm: f64, net: &str) -> Via {
        let size_nm = geometry::mm_to_nm(size_mm).expect("size");
        let drill_nm = geometry::mm_to_nm(drill_mm).expect("drill");
        Via {
            id: Some(Kiid {
                value: format!("via-{x}-{y}"),
            }),
            position: Some(geometry::vector2_mm(x, y).expect("via pos")),
            r#type: ViaType::VtThrough as i32,
            net: Some(Net {
                name: net.into(),
                ..Default::default()
            }),
            pad_stack: Some(PadStack {
                drill: Some(DrillProperties {
                    start_layer: BoardLayer::BlFCu as i32,
                    end_layer: BoardLayer::BlBCu as i32,
                    diameter: Some(Vector2 {
                        x_nm: drill_nm,
                        y_nm: drill_nm,
                    }),
                    ..Default::default()
                }),
                copper_layers: vec![PadStackLayer {
                    layer: BoardLayer::BlFCu as i32,
                    size: Some(Vector2 {
                        x_nm: size_nm,
                        y_nm: size_nm,
                    }),
                    ..Default::default()
                }],
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    fn rect_poly(x1: f64, y1: f64, x2: f64, y2: f64) -> PolygonWithHoles {
        let pts = [(x1, y1), (x2, y1), (x2, y2), (x1, y2)];
        PolygonWithHoles {
            outline: Some(PolyLine {
                nodes: pts
                    .into_iter()
                    .map(|(x, y)| PolyLineNode {
                        geometry: Some(poly_line_node::Geometry::Point(
                            geometry::vector2_mm(x, y).expect("pt"),
                        )),
                    })
                    .collect(),
                closed: true,
            }),
            holes: Vec::new(),
        }
    }

    #[test]
    fn angle_audit_flags_right_angle_bends_and_accepts_135_degree_miters() {
        let none = HashSet::new();
        let right_angle = vec![
            mk_track(0.0, 0.0, 10.0, 0.0, 0.25, BoardLayer::BlFCu),
            mk_track(10.0, 0.0, 10.0, 10.0, 0.25, BoardLayer::BlFCu),
        ];
        let violations = audit_track_angles(&Topology::new(&right_angle, &[]), 130.0, false, &none);
        assert_eq!(violations.len(), 1);
        assert_eq!(violations[0]["angle_deg"], 90.0);

        let mut covered = HashSet::new();
        covered.insert((BoardLayer::BlFCu as i32, 10_000_000, 0));
        assert!(
            audit_track_angles(&Topology::new(&right_angle, &[]), 130.0, false, &covered)
                .is_empty()
        );

        let mitered = vec![
            mk_track(0.0, 0.0, 8.0, 0.0, 0.25, BoardLayer::BlFCu),
            mk_track(8.0, 0.0, 10.0, 2.0, 0.25, BoardLayer::BlFCu),
            mk_track(10.0, 2.0, 10.0, 10.0, 0.25, BoardLayer::BlFCu),
        ];
        assert!(audit_track_angles(&Topology::new(&mitered, &[]), 130.0, false, &none).is_empty());

        // Standard 90-degree T-junction passes by default, fails when
        // `forbid_t_junctions` is true.
        let tee = vec![
            mk_track(0.0, 0.0, 10.0, 0.0, 0.25, BoardLayer::BlFCu),
            mk_track(10.0, 0.0, 20.0, 0.0, 0.25, BoardLayer::BlFCu),
            mk_track(10.0, 0.0, 10.0, 10.0, 0.25, BoardLayer::BlFCu),
        ];
        assert!(audit_track_angles(&Topology::new(&tee, &[]), 130.0, false, &none).is_empty());
        let strict_tee = audit_track_angles(&Topology::new(&tee, &[]), 130.0, true, &none);
        assert_eq!(strict_tee.len(), 1);
        assert_eq!(strict_tee[0]["kind"], json!("t_junction"));

        // Symmetric 45-degree Y-fork passes even when `forbid_t_junctions` is
        // true.
        let y_fork = vec![
            mk_track(0.0, 10.0, 10.0, 10.0, 0.25, BoardLayer::BlFCu),
            mk_track(10.0, 10.0, 15.0, 15.0, 0.25, BoardLayer::BlFCu),
            mk_track(10.0, 10.0, 15.0, 5.0, 0.25, BoardLayer::BlFCu),
        ];
        assert!(audit_track_angles(&Topology::new(&y_fork, &[]), 130.0, true, &none).is_empty());

        let acute_tee = vec![
            mk_track(0.0, 0.0, 10.0, 0.0, 0.25, BoardLayer::BlFCu),
            mk_track(10.0, 0.0, 20.0, 0.0, 0.25, BoardLayer::BlFCu),
            mk_track(10.0, 0.0, 5.0, 5.0, 0.25, BoardLayer::BlFCu),
        ];
        assert_eq!(
            audit_track_angles(&Topology::new(&acute_tee, &[]), 130.0, false, &none).len(),
            1
        );
    }

    #[test]
    fn unsplit_trunks_detect_tees_and_loops_only_on_the_same_layer_and_net() {
        let top = BoardLayer::BlFCu;
        let tracks = [
            mk_track(10.0, 0.0, 0.0, 0.0, 0.2, top),
            mk_track(2.0, 0.0, 2.0, 3.0, 0.2, top),
            mk_track(2.0, 3.0, 8.0, 3.0, 0.2, top),
            mk_track(8.0, 3.0, 8.0, 0.0, 0.2, top),
            mk_track(5.0, 0.0, 5.0, 3.0, 0.2, BoardLayer::BlBCu),
            mk_track_net(6.0, 0.0, 6.0, 3.0, 0.2, top, "/OTHER"),
        ];
        let graph = Topology::new(&tracks, &[]);
        let tees = audit_track_angles(&graph, 0.0, true, &HashSet::new());
        assert_eq!(tees.len(), 2);
        assert_eq!(tees[0]["x_mm"], 2.0);
        assert_eq!(tees[1]["x_mm"], 8.0);
        let loops = audit_redundant_tracks(&tracks, &graph);
        assert_eq!(loops.len(), 1);
        assert_eq!(loops[0]["kind"], "redundant_same_net_loop");
    }

    #[test]
    fn octilinear_and_short_miter_audits_flag_off_grid_angles_and_micro_chamfers() {
        let none = HashSet::new();
        let off_angle = vec![
            mk_track(0.0, 0.0, 10.0, 0.0, 0.25, BoardLayer::BlFCu),
            mk_track(0.0, 0.0, 5.0, 5.0, 0.25, BoardLayer::BlFCu),
            mk_track(0.0, 0.0, 10.0, 3.0, 0.25, BoardLayer::BlFCu),
        ];
        let oct = audit_octilinear_tracks(&off_angle);
        assert_eq!(oct.len(), 1);
        assert_eq!(oct[0]["end_mm"]["y_mm"], json!(3.0));

        // 0.1 mm cutback produces a ~0.141 mm fake chamfer -> flagged.
        let micro_chamfer = vec![
            mk_track(0.0, 0.0, 9.9, 0.0, 0.25, BoardLayer::BlFCu),
            mk_track(9.9, 0.0, 10.0, 0.1, 0.25, BoardLayer::BlFCu),
            mk_track(10.0, 0.1, 10.0, 10.0, 0.25, BoardLayer::BlFCu),
        ];
        assert_eq!(
            audit_short_miters(
                &micro_chamfer,
                &Topology::new(&micro_chamfer, &[]),
                0.3,
                &none
            )
            .len(),
            1
        );

        // Short Z-jog (opposite turn signs) is NOT flagged as a fake corner
        // miter.
        let small_z_jog = vec![
            mk_track(0.0, 0.0, 5.0, 0.0, 0.25, BoardLayer::BlFCu),
            mk_track(5.0, 0.0, 5.1, 0.1, 0.25, BoardLayer::BlFCu),
            mk_track(5.1, 0.1, 10.0, 0.1, 0.25, BoardLayer::BlFCu),
        ];
        assert!(
            audit_short_miters(&small_z_jog, &Topology::new(&small_z_jog, &[]), 0.3, &none)
                .is_empty()
        );
    }

    #[test]
    fn alignment_audit_flags_off_center_via_and_pad_endpoints_only() {
        let via = mk_via(10.0, 10.0, 0.6, 0.3, "/SIG");
        let pad = PadTarget {
            id: Kiid::default(),
            reference: "R1".into(),
            number: "1".into(),
            net: "/SIG".into(),
            center_mm: (20.0, 10.0),
            pth_radius_mm: None,
            shapes: [(
                BoardLayer::BlFCu,
                planar::polygon_with_holes_to_planar(&rect_poly(19.6, 9.6, 20.4, 10.4))
                    .expect("pad outline"),
            )]
            .into(),
            layers: vec![BoardLayer::BlFCu],
        };

        let centered = vec![mk_track(10.0, 10.0, 20.0, 10.0, 0.25, BoardLayer::BlFCu)];
        assert!(
            audit_center_alignment(
                &centered,
                &Topology::new(&centered, &[]),
                std::slice::from_ref(&via),
                std::slice::from_ref(&pad),
                &HashSet::new(),
            )
            .is_empty()
        );

        let skewed = vec![mk_track(10.08, 10.0, 19.85, 10.0, 0.25, BoardLayer::BlFCu)];
        let topology = Topology::new(&skewed, &[]);
        let pads = [pad];
        let hits = audit_center_alignment(&skewed, &topology, &[via], &pads, &HashSet::new());
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0]["target_kind"], json!("via"));
        assert_eq!(hits[1]["target_kind"], json!("pad"));

        let via_in_pad = mk_via(19.85, 10.0, 0.6, 0.3, "/SIG");
        let mut covered = HashSet::new();
        record_via_covered_vertices(&via_in_pad, &mut covered);
        assert!(
            audit_center_alignment(&skewed, &topology, &[via_in_pad], &pads, &covered).is_empty()
        );
    }

    #[test]
    fn redundant_track_audit_flags_overlaps_and_same_layer_loops_without_flagging_trees() {
        // Clean T-tree passes.
        let tree = vec![
            mk_track(0.0, 0.0, 10.0, 0.0, 0.25, BoardLayer::BlFCu),
            mk_track(10.0, 0.0, 20.0, 0.0, 0.25, BoardLayer::BlFCu),
            mk_track(10.0, 0.0, 10.0, 10.0, 0.25, BoardLayer::BlFCu),
        ];
        assert!(audit_redundant_tracks(&tree, &Topology::new(&tree, &[])).is_empty());

        // Parallel loop splitting at (0,0) and rejoining at (10,0) fails.
        let loop_tracks = vec![
            mk_track(0.0, 0.0, 10.0, 0.0, 0.25, BoardLayer::BlFCu),
            mk_track(0.0, 0.0, 0.0, 2.0, 0.25, BoardLayer::BlFCu),
            mk_track(0.0, 2.0, 10.0, 2.0, 0.25, BoardLayer::BlFCu),
            mk_track(10.0, 2.0, 10.0, 0.0, 0.25, BoardLayer::BlFCu),
        ];
        let loop_hits = audit_redundant_tracks(&loop_tracks, &Topology::new(&loop_tracks, &[]));
        assert_eq!(loop_hits.len(), 1);
        assert_eq!(loop_hits[0]["kind"], json!("redundant_same_net_loop"));

        // Overlapping duplicate track on the same net/layer fails.
        let overlapping = vec![
            mk_track(0.0, 0.0, 10.0, 0.0, 0.25, BoardLayer::BlFCu),
            mk_track(2.0, 0.1, 8.0, 0.1, 0.25, BoardLayer::BlFCu),
        ];
        let ov_hits = audit_redundant_tracks(&overlapping, &Topology::new(&overlapping, &[]));
        assert_eq!(ov_hits.len(), 1);
        assert_eq!(ov_hits[0]["kind"], json!("overlapping_same_net_tracks"));
    }

    #[test]
    fn overlap_distance_uses_the_finite_tracks_in_either_order() {
        let layer = BoardLayer::BlFCu;
        let a = mk_track(10.0, 20.0, 20.0, 20.0, 0.15, layer);
        let b = mk_track(0.0, 20.0, 20.0, 20.6, 0.15, layer);
        for tracks in [[a.clone(), b.clone()], [b, a]] {
            assert!(audit_redundant_tracks(&tracks, &Topology::new(&tracks, &[])).is_empty());
        }
        let c = mk_track(10.0, 20.0, 30.0, 20.0, 0.15, layer);
        let d = mk_track(30.0, 20.3, 10.0, 19.7, 0.15, layer);
        for tracks in [[c.clone(), d.clone()], [d, c]] {
            let hits = audit_redundant_tracks(&tracks, &Topology::new(&tracks, &[]));
            assert_eq!(hits.len(), 1);
            assert_eq!(hits[0]["center_distance_mm"], 0.0);
        }
    }

    #[test]
    fn forbidden_layers_report_each_trace() {
        let l2_trace = mk_track(0.0, 0.0, 10.0, 0.0, 0.2, BoardLayer::BlIn1Cu);
        let forbidden: HashSet<BoardLayer> = [BoardLayer::BlIn1Cu].into();
        assert_eq!(
            audit_forbidden_layers(&[l2_trace], &[], &forbidden).len(),
            1
        );
    }

    fn plane_zone(net: &str, x1: f64, x2: f64) -> Zone {
        Zone {
            r#type: ZoneType::ZtCopper as i32,
            layers: vec![BoardLayer::BlIn2Cu as i32],
            settings: Some(Settings::CopperSettings(CopperZoneSettings {
                net: Some(Net {
                    name: net.into(),
                    ..Default::default()
                }),
                ..Default::default()
            })),
            filled_polygons: vec![ZoneFilledPolygons {
                layer: BoardLayer::BlIn2Cu as i32,
                shapes: Some(PolySet {
                    polygons: vec![rect_poly(x1, 0.0, x2, 20.0)],
                }),
            }],
            ..Default::default()
        }
    }

    fn plane_audit(
        tracks: &[Track],
        arcs: &[BoardArc],
        vias: &[Via],
        zones: &[Zone],
    ) -> Vec<Value> {
        audit_reference_planes(
            &Topology::new(tracks, arcs),
            vias,
            &[],
            zones,
            &[(BoardLayer::BlBCu, BoardLayer::BlIn2Cu)],
        )
    }

    #[test]
    fn plane_splits_are_independent_of_track_direction_and_segmentation() {
        let zones = [
            plane_zone("/+12V", 0.0, 10.0),
            plane_zone("/+3.3V", 10.35, 22.0),
        ];
        let segment = |a, b| mk_track(a, 10.0, b, 10.0, 0.25, BoardLayer::BlBCu);
        let continuous = plane_audit(&[segment(5.0, 18.0)], &[], &[], &zones);
        let split = plane_audit(
            &[segment(18.0, 10.175), segment(5.0, 10.175)],
            &[],
            &[],
            &zones,
        );
        for hits in [continuous, split] {
            assert_eq!(hits.len(), 1);
            assert_eq!(hits[0]["kind"], "reference_plane_split_crossing");
            assert_eq!(hits[0]["crossed_regions"], json!(["/+12V", "/+3.3V"]));
        }
        let tiny = segment(2.0, 2.04);
        let arc = mk_arc(
            (4.0, 10.0),
            (4.1, 10.1),
            (4.2, 10.0),
            0.2,
            BoardLayer::BlBCu,
        );
        assert!(plane_audit(&[tiny], &[arc], &[], &zones).is_empty());
        assert!(
            plane_audit(
                &[segment(5.0, 10.1), segment(10.25, 18.0)],
                &[],
                &[],
                &zones
            )
            .is_empty()
        );
    }

    #[test]
    fn reference_voids_accumulate_across_edges_and_exempt_only_local_antipads() {
        let segment = |a, b| mk_track(a, 10.0, b, 10.0, 0.25, BoardLayer::BlBCu);
        let zones = [plane_zone("GND", 0.0, 10.0), plane_zone("GND", 20.0, 30.0)];
        let hits = plane_audit(
            &[segment(5.0, 25.0)],
            &[],
            &[mk_via(15.0, 10.6, 0.6, 0.3, "/SIG")],
            &zones,
        );
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0]["crossed_regions"], json!(["GND", "<void>", "GND"]));

        let narrow = [plane_zone("GND", 0.0, 10.0), plane_zone("GND", 10.6, 30.0)];
        let tracks = [segment(5.0, 10.3), segment(25.0, 10.3)];
        assert_eq!(plane_audit(&tracks, &[], &[], &narrow).len(), 1);
        assert!(
            plane_audit(
                &tracks,
                &[],
                &[mk_via(10.3, 10.0, 0.6, 0.3, "/SIG")],
                &narrow
            )
            .is_empty()
        );

        let arc = mk_arc(
            (9.9, 10.0),
            (10.3, 10.4),
            (10.7, 10.0),
            0.2,
            BoardLayer::BlBCu,
        );
        assert_eq!(plane_audit(&[], &[arc], &[], &narrow).len(), 1);
    }

    #[test]
    fn a_large_radius_arc_crossing_a_narrow_plane_cutout_is_detected() {
        let mut copper = rect_poly(0.0, 0.0, 120.0, 120.0);
        copper.holes.push(
            rect_poly(109.65, 64.55, 109.95, 65.35)
                .outline
                .expect("rectangular cutout"),
        );
        let mut plane = plane_zone("GND", 0.0, 120.0);
        plane.filled_polygons[0]
            .shapes
            .as_mut()
            .expect("filled plane")
            .polygons[0] = copper;
        let arc = mk_arc(
            (110.0, 60.0),
            (60.0, 110.0),
            (10.0, 60.0),
            0.1,
            BoardLayer::BlBCu,
        );
        let hits = plane_audit(&[], &[arc], &[], &[plane]);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0]["crossed_regions"], json!(["GND", "<void>", "GND"]));
    }

    #[test]
    fn only_drilled_through_hole_pads_can_exempt_a_reference_plane_void() {
        let zones = [plane_zone("GND", 0.0, 9.2), plane_zone("GND", 10.8, 30.0)];
        let tracks = [mk_track(5.0, 10.0, 25.0, 10.0, 0.25, BoardLayer::BlBCu)];
        let topology = Topology::new(&tracks, &[]);
        for (kind, expected) in [(PadType::PtSmd, 1), (PadType::PtPth, 0)] {
            let pad = Pad {
                r#type: kind as i32,
                position: Some(geometry::vector2_mm(10.0, 10.0).expect("pad position")),
                pad_stack: Some(PadStack {
                    layers: vec![BoardLayer::BlIn2Cu as i32],
                    drill: (kind == PadType::PtPth).then_some(DrillProperties {
                        diameter: Some(geometry::vector2_mm(0.4, 0.4).expect("drill size")),
                        ..Default::default()
                    }),
                    copper_layers: vec![PadStackLayer {
                        size: Some(geometry::vector2_mm(1.0, 1.0).expect("pad size")),
                        ..Default::default()
                    }],
                    ..Default::default()
                }),
                ..Default::default()
            };
            let target = PadTarget::from_pad(pad, "R1", BoardLayer::BlFCu).expect("pad");
            let hits = audit_reference_planes(
                &topology,
                &[],
                &[target],
                &zones,
                &[(BoardLayer::BlBCu, BoardLayer::BlIn2Cu)],
            );
            assert_eq!(hits.len(), expected, "{kind:?}");
        }
    }

    #[test]
    fn silkscreen_audit_checks_coverage_orientation_and_via_overlap() {
        let mk_fp =
            |reference: &str, x: f64, y: f64, angle: f64, visible: bool, board_only: bool| {
                FootprintInstance {
                    id: Some(Kiid {
                        value: format!("fp-{reference}"),
                    }),
                    position: Some(geometry::vector2_mm(x, y).expect("pos")),
                    layer: BoardLayer::BlFCu as i32,
                    attributes: Some(FootprintAttributes {
                        not_in_schematic: board_only,
                        ..Default::default()
                    }),
                    reference_field: Some(Field {
                        visible,
                        text: Some(BoardText {
                            id: Some(Kiid {
                                value: reference.into(),
                            }),
                            layer: BoardLayer::BlFSilkS as i32,
                            text: Some(Text {
                                text: reference.into(),
                                position: Some(geometry::vector2_mm(x, y).expect("tpos")),
                                attributes: Some(TextAttributes {
                                    size: Some(geometry::vector2_mm(1.0, 1.0).expect("sz")),
                                    angle: Some(Angle {
                                        value_degrees: angle,
                                    }),
                                    ..Default::default()
                                }),
                                ..Default::default()
                            }),
                            ..Default::default()
                        }),
                        ..Default::default()
                    }),
                    ..Default::default()
                }
            };

        let mut fab_only = mk_fp("R4", 50.0, 10.0, 0.0, true, false);
        fab_only
            .reference_field
            .as_mut()
            .expect("reference")
            .text
            .as_mut()
            .expect("board text")
            .layer = BoardLayer::BlFFab as i32;
        let fps = vec![
            fab_only,
            mk_fp("R1", 10.0, 10.0, 0.0, true, false),
            mk_fp("R2", 20.0, 10.0, 90.0, true, false),
            mk_fp("R3", 30.0, 10.0, 0.0, false, false),
            mk_fp("H1", 40.0, 10.0, 0.0, false, true), // exempt board-only mounting hole
        ];
        let via_on_r1 = mk_via(10.0, 10.0, 0.6, 0.3, "/GND");
        let mut blind_under_r2 = mk_via(20.0, 10.0, 0.6, 0.3, "/GND");
        blind_under_r2.r#type = ViaType::VtBlindBuried as i32;
        blind_under_r2
            .pad_stack
            .as_mut()
            .expect("pad stack")
            .drill
            .as_mut()
            .expect("drill")
            .start_layer = BoardLayer::BlIn2Cu as i32;
        let report = audit_silkscreen(
            &fps,
            &[],
            &[via_on_r1, blind_under_r2],
            &[],
            &SilkscreenAuditSpec {
                require_reference_visible: true,
                require_horizontal: true,
                check_via_pad_overlap: true,
            },
            &[
                (
                    "R1".into(),
                    silkscreen::Bounds {
                        left: 9.0,
                        top: 9.0,
                        right: 11.0,
                        bottom: 11.0,
                    },
                ),
                (
                    "R2".into(),
                    silkscreen::Bounds {
                        left: 19.0,
                        top: 9.0,
                        right: 21.0,
                        bottom: 11.0,
                    },
                ),
            ]
            .into(),
        );
        assert_eq!(report.required_footprints, 4);
        assert_eq!(report.visible_references, 2);
        assert_eq!(report.coverage_pct, 50.0);
        assert!(
            report
                .violations
                .iter()
                .any(|v| v["kind"] == "missing_reference_silkscreen" && v["reference"] == "R4")
        );
        assert!(
            !report
                .violations
                .iter()
                .any(|v| v["kind"] == "silkscreen_over_via" && v["label"] == "R2")
        );
        assert!(
            report
                .violations
                .iter()
                .any(|v| v["kind"] == "silkscreen_over_via")
        );
        assert!(
            report
                .violations
                .iter()
                .any(|v| v["kind"] == "non_horizontal_silkscreen")
        );
        assert!(
            report
                .violations
                .iter()
                .any(|v| v["kind"] == "missing_reference_silkscreen")
        );
    }

    #[test]
    fn angle_audit_includes_arc_endpoint_tangents_and_junction_degrees() {
        let none = HashSet::new();
        let inv_sqrt2 = std::f64::consts::FRAC_1_SQRT_2;
        let smooth_arc = mk_arc(
            (10.0, 0.0),
            (10.0 + 5.0 * inv_sqrt2, 5.0 - 5.0 * inv_sqrt2),
            (15.0, 5.0),
            0.25,
            BoardLayer::BlFCu,
        );
        let smooth_tracks = vec![
            mk_track(0.0, 0.0, 10.0, 0.0, 0.25, BoardLayer::BlFCu),
            mk_track(15.0, 5.0, 15.0, 15.0, 0.25, BoardLayer::BlFCu),
        ];
        assert!(
            audit_track_angles(
                &Topology::new(&smooth_tracks, std::slice::from_ref(&smooth_arc)),
                130.0,
                false,
                &none
            )
            .is_empty()
        );

        let sharp_track = vec![mk_track(10.0, 10.0, 10.0, 0.0, 0.25, BoardLayer::BlFCu)];
        let sharp = audit_track_angles(
            &Topology::new(&sharp_track, std::slice::from_ref(&smooth_arc)),
            130.0,
            false,
            &none,
        );
        assert_eq!(sharp.len(), 1);
        assert_eq!(sharp[0]["angle_deg"], 90.0);

        let tee_tracks = vec![
            mk_track(0.0, 0.0, 10.0, 0.0, 0.25, BoardLayer::BlFCu),
            mk_track(10.0, 0.0, 10.0, 10.0, 0.25, BoardLayer::BlFCu),
        ];
        assert!(
            audit_track_angles(
                &Topology::new(&tee_tracks, &[smooth_arc]),
                130.0,
                false,
                &none
            )
            .is_empty()
        );
    }

    #[test]
    fn blind_via_only_covers_its_spanned_copper_layers_in_angle_audit() {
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
        assert!(
            audit_track_angles(&Topology::new(&top_bend, &[]), 130.0, false, &covered).is_empty()
        );

        let bottom_bend = vec![
            mk_track(0.0, 0.0, 10.0, 0.0, 0.25, BoardLayer::BlBCu),
            mk_track(10.0, 0.0, 10.0, 10.0, 0.25, BoardLayer::BlBCu),
        ];
        let violations =
            audit_track_angles(&Topology::new(&bottom_bend, &[]), 130.0, false, &covered);
        assert_eq!(violations.len(), 1);
        assert_eq!(violations[0]["layer"], "BL_B_Cu");
    }

    #[test]
    fn circular_keepouts_measure_clearance_to_track_arc_and_via_edges() {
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

        let inner_arc = mk_arc((7.0, 0.0), (5.0, 2.0), (3.0, 0.0), 0.4, BoardLayer::BlFCu);
        let outer_arc = mk_arc((10.0, 0.0), (5.0, -5.0), (0.0, 0.0), 0.4, BoardLayer::BlFCu);
        let arc_violations = audit_keepout_circles(&[], &[inner_arc, outer_arc], &[], &keepouts);
        assert_eq!(arc_violations.len(), 1);
        assert_eq!(arc_violations[0]["item_type"], "arc");
        assert_eq!(arc_violations[0]["keepout"], "H1");
        assert_eq!(arc_violations[0]["edge_distance_mm"], 1.8);

        let vias = [
            mk_via(5.0, 3.75, 1.0, 0.4, "/GND"),
            mk_via(5.0, 4.0, 1.0, 0.4, "/GND"),
        ];
        let via_violations = audit_keepout_circles(&[], &[], &vias, &keepouts);
        assert_eq!(via_violations.len(), 1);
        assert_eq!(via_violations[0]["item_type"], "via");
        assert_eq!(via_violations[0]["edge_distance_mm"], 3.25);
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
            layer: Some("BL_F_Cu".into()),
            net: Some("/SIG".into()),
        };
        let segs = expand_track_segments(&spec).expect("mitered segments");
        let tracks: Vec<Track> = segs
            .into_iter()
            .map(|(start, end)| Track {
                start: Some(start),
                end: Some(end),
                width: Some(geometry::distance_mm(0.25).expect("w")),
                layer: BoardLayer::BlFCu as i32,
                net: Some(Net {
                    name: "/SIG".into(),
                    ..Default::default()
                }),
                ..Default::default()
            })
            .collect();
        let none = HashSet::new();
        assert!(audit_track_angles(&Topology::new(&tracks, &[]), 130.0, false, &none).is_empty());
        assert!(audit_octilinear_tracks(&tracks).is_empty());
        assert!(audit_short_miters(&tracks, &Topology::new(&tracks, &[]), 0.3, &none).is_empty());
    }
}
