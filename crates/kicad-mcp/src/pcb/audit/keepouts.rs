//! Circular clearance checks for explicit centers and mounting holes.

use kicad_ipc_client::geometry;
use kicad_ipc_proto as proto;
use proto::kiapi::board::types::{Arc as BoardArc, Track, Via};
use serde_json::{Value, json};

use super::{
    KeepoutCircleSpec,
    planar::{arc_geometry, point_to_arc_distance, point_to_segment_distance},
    routing::via_outer_radius_mm,
};
use crate::kiid_str;

/// Audits tracks, arcs, and vias against circular keepout regions.
pub(super) fn audit_keepout_circles(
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
            let edge_dist = point_to_segment_distance((cx, cy), (x1, y1), (x2, y2)) - half_w;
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
            let via_radius = via_outer_radius_mm(via);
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
