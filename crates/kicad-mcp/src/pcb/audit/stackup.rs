//! Multi-layer stackup signal-integrity audits (forbidden routing layers and
//! reference-plane split/void crossings).

use std::collections::HashSet;

use kicad_ipc_client::geometry;
use kicad_ipc_proto as proto;
use proto::kiapi::board::types::{
    Arc as BoardArc, BoardLayer, Track, Via, Zone, ZoneType, zone::Settings,
};
use serde_json::{Value, json};

use super::{
    pads::PadTarget,
    planar::{PlanarPolygon, Point, polygon_with_holes_to_planar, sample_arc_points},
    routing::via_outer_radius_mm,
    topology::{Edge, Topology},
};
use crate::{kiid_str, pcb::via_copper_layers, rounded_mm};

/// Flags every copper track and arc placed on any forbidden layer (e.g. a
/// dedicated inner GND plane like `BL_In1_Cu`).
pub(super) fn audit_forbidden_layers(
    tracks: &[Track],
    arcs: &[BoardArc],
    forbidden: &HashSet<BoardLayer>,
) -> Vec<Value> {
    if forbidden.is_empty() {
        return Vec::new();
    }
    let mut violations = Vec::new();
    for track in tracks {
        let layer = track.layer();
        if !forbidden.contains(&layer) {
            continue;
        }
        let start = track.start.unwrap_or_default();
        let end = track.end.unwrap_or_default();
        violations.push(json!({
            "kind": "forbidden_trace_layer",
            "item_type": "track",
            "item_id": kiid_str(track.id.as_ref()),
            "layer": layer.as_str_name(),
            "net": track.net.as_ref().map(|n| n.name.as_str()).unwrap_or(""),
            "start_mm": { "x_mm": rounded_mm(start.x_nm), "y_mm": rounded_mm(start.y_nm) },
            "end_mm": { "x_mm": rounded_mm(end.x_nm), "y_mm": rounded_mm(end.y_nm) },
        }));
    }
    for arc in arcs {
        let layer = arc.layer();
        if !forbidden.contains(&layer) {
            continue;
        }
        let start = arc.start.unwrap_or_default();
        let end = arc.end.unwrap_or_default();
        violations.push(json!({
            "kind": "forbidden_trace_layer",
            "item_type": "arc",
            "item_id": kiid_str(arc.id.as_ref()),
            "layer": layer.as_str_name(),
            "net": arc.net.as_ref().map(|n| n.name.as_str()).unwrap_or(""),
            "start_mm": { "x_mm": rounded_mm(start.x_nm), "y_mm": rounded_mm(start.y_nm) },
            "end_mm": { "x_mm": rounded_mm(end.x_nm), "y_mm": rounded_mm(end.y_nm) },
        }));
    }
    violations
}

/// Checks each `(signal_layer, reference_layer)` pair to verify traces on
/// `signal_layer` do not cross power-plane splits or large copper voids on
/// `reference_layer`.
pub(super) fn audit_reference_planes(
    topology: &Topology<'_>,
    vias: &[Via],
    pads: &[PadTarget],
    zones: &[Zone],
    checks: &[(BoardLayer, BoardLayer)],
) -> Vec<Value> {
    if checks.is_empty() {
        return Vec::new();
    }
    let mut violations = Vec::new();
    for &(signal_layer, reference_layer) in checks {
        let ref_polys = collect_reference_polygons(zones, reference_layer);
        if ref_polys.is_empty() {
            violations.push(json!({
                "kind": "unfilled_reference_plane",
                "signal_layer": signal_layer.as_str_name(),
                "reference_layer": reference_layer.as_str_name(),
                "message": "reference_layer has no filled copper zones; refill zones before running reference-plane audit",
            }));
            continue;
        }

        let antipads = collect_antipad_circles(vias, pads, reference_layer);

        topology.visit_chains(signal_layer as i32, |chain| {
            if let Some((edge, crossed)) = check_chain(chain, &ref_polys, &antipads) {
                violations.push(json!({
                    "kind": "reference_plane_split_crossing",
                    "signal_layer": signal_layer.as_str_name(),
                    "reference_layer": reference_layer.as_str_name(),
                    "item_type": edge.kind(),
                    "item_id": edge.id,
                    "net": edge.net,
                    "crossed_regions": crossed,
                    "start_mm": { "x_mm": rounded_mm(edge.start.x_nm), "y_mm": rounded_mm(edge.start.y_nm) },
                    "end_mm": { "x_mm": rounded_mm(edge.end.x_nm), "y_mm": rounded_mm(edge.end.y_nm) },
                }));
            }
        });
    }
    violations
}

struct RefPolygon {
    net: String,
    polygon: PlanarPolygon,
}

fn collect_reference_polygons(zones: &[Zone], layer: BoardLayer) -> Vec<RefPolygon> {
    let mut out = Vec::new();
    for zone in zones {
        if zone.r#type() != ZoneType::ZtCopper {
            continue;
        }
        let net = match zone.settings.as_ref() {
            Some(Settings::CopperSettings(cs)) => {
                cs.net.as_ref().map(|n| n.name.clone()).unwrap_or_default()
            }
            _ => continue,
        };
        for filled in &zone.filled_polygons {
            if filled.layer() != layer {
                continue;
            }
            if let Some(shapes) = filled.shapes.as_ref() {
                for poly in &shapes.polygons {
                    if let Some(planar) = polygon_with_holes_to_planar(poly) {
                        out.push(RefPolygon {
                            net: net.clone(),
                            polygon: planar,
                        });
                    }
                }
            }
        }
    }
    out
}

/// Collects circular antipad exclusion zones around through-vias and PTH pads
/// penetrating `reference_layer` so local via antipads do not trigger false
/// split-plane violations.
fn collect_antipad_circles(
    vias: &[Via],
    pads: &[PadTarget],
    reference_layer: BoardLayer,
) -> Vec<(f64, f64, f64)> {
    const ANTIPAD_MARGIN_MM: f64 = 0.55;
    let mut circles = Vec::new();
    for via in vias {
        if !via_copper_layers(via, None).contains(&reference_layer) {
            continue;
        }
        if let Some(pos) = via.position {
            let r = via_outer_radius_mm(via) + ANTIPAD_MARGIN_MM;
            circles.push((
                geometry::nm_to_mm(pos.x_nm),
                geometry::nm_to_mm(pos.y_nm),
                r,
            ));
        }
    }
    for pad in pads {
        if let Some(r) = pad.pth_radius_mm
            && pad.layers.contains(&reference_layer)
        {
            circles.push((pad.center_mm.0, pad.center_mm.1, r + ANTIPAD_MARGIN_MM));
        }
    }
    circles
}

type Circle = (f64, f64, f64);

/// Carries the reference net and continuous uncovered length across item
/// boundaries. Identify the edge that first crosses a split or the void limit.
fn check_chain<'a, 'g>(
    chain: &[(&'g Edge<'a>, bool)],
    polygons: &[RefPolygon],
    antipads: &[Circle],
) -> Option<(&'g Edge<'a>, Vec<String>)> {
    const MIN_VOID_MM: f64 = 0.50;
    let mut regions = Vec::<String>::new();
    let mut last_net = None;
    let mut gap = 0.0;
    let mut violation = None;
    let mut cuts = Vec::new();
    for &(edge, reverse) in chain {
        let mut curve;
        let mut straight;
        let points = if let Some(arc) = &edge.arc {
            curve = sample_arc_points(arc);
            curve.as_mut_slice()
        } else {
            straight = [edge.start, edge.end]
                .map(|p| (geometry::nm_to_mm(p.x_nm), geometry::nm_to_mm(p.y_nm)));
            straight.as_mut_slice()
        };
        if reverse {
            points.reverse();
        }
        for &[a, b] in points.array_windows() {
            let length = (b.0 - a.0).hypot(b.1 - a.1);
            if length == 0.0 {
                continue;
            }
            cuts.clear();
            cuts.extend([0.0, 1.0]);
            for polygon in polygons {
                polygon.polygon.collect_edge_crossings(a, b, &mut cuts);
            }
            cuts.sort_by(f64::total_cmp);
            for &[start, end] in cuts.array_windows() {
                if (end - start) * length < 1e-9 {
                    continue;
                }
                let mid = (start + end) * 0.5;
                let x = a.0 + mid * (b.0 - a.0);
                let y = a.1 + mid * (b.1 - a.1);
                if let Some(region) = polygons.iter().find(|rp| rp.polygon.contains_point(x, y)) {
                    let net = region.net.as_str();
                    if last_net.is_some_and(|n| n != net) {
                        violation.get_or_insert(edge);
                    }
                    if regions.last().map(String::as_str) != Some(net) {
                        regions.push(net.to_owned());
                    }
                    last_net = Some(net);
                    gap = 0.0;
                } else {
                    // Only exempt the actual intersections with local antipads.
                    let mut cursor = start;
                    for (lo, hi) in antipad_intervals(a, b, length, start, end, antipads)
                        .into_iter()
                        .chain([(end, end)])
                    {
                        if lo > cursor {
                            gap += (lo - cursor) * length;
                            if gap + 1e-9 >= MIN_VOID_MM {
                                violation.get_or_insert(edge);
                                if regions.last().map(String::as_str) != Some("<void>") {
                                    regions.push("<void>".into());
                                }
                            }
                        }
                        if hi > lo {
                            gap = 0.0;
                        }
                        cursor = cursor.max(hi);
                    }
                }
            }
        }
    }
    violation.map(|edge| (edge, regions))
}

/// Projects each circle onto the line, clipping the chord to the uncovered
/// interval. Sorted spans let the caller skip the union of overlapping holes.
fn antipad_intervals(
    a: Point,
    b: Point,
    length: f64,
    start: f64,
    end: f64,
    circles: &[Circle],
) -> Vec<(f64, f64)> {
    let ux = (b.0 - a.0) / length;
    let uy = (b.1 - a.1) / length;
    let mut spans = Vec::new();
    for &(cx, cy, r) in circles {
        let dx = cx - a.0;
        let dy = cy - a.1;
        let normal = dx * uy - dy * ux;
        if normal.abs() >= r {
            continue;
        }
        let along = dx * ux + dy * uy;
        let half = (r * r - normal * normal).sqrt();
        let lo = start.max((along - half) / length);
        let hi = end.min((along + half) / length);
        if hi > lo {
            spans.push((lo, hi));
        }
    }
    spans.sort_by(|a, b| a.0.total_cmp(&b.0));
    spans
}
