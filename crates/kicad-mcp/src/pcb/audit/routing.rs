//! Track/arc angle, octilinearity, micro-miter, center-alignment, and
//! same-net redundant-track/cycle audits.

use std::collections::{BTreeMap, HashMap, HashSet};

use kicad_ipc_client::geometry;
use kicad_ipc_proto as proto;
use proto::kiapi::board::types::{BoardLayer, Track, Via};
use serde_json::{Value, json};

use super::{
    pads::PadTarget,
    planar::{Point, segment_to_segment_distance},
    topology::{Direction, Node, Topology, VertexKey},
};
use crate::{kiid_str, pcb::via_copper_layers, rounded_mm};

pub(super) fn record_via_covered_vertices(via: &Via, covered_vertices: &mut HashSet<VertexKey>) {
    if let Some(pos) = via.position {
        for layer in via_copper_layers(via, None) {
            covered_vertices.insert((layer as i32, pos.x_nm, pos.y_nm));
        }
    }
}

/// Flags degree-2 free track/arc bends sharper than `min_angle_deg`, acute
/// degree-3+ junctions (`< 89.5°`), and (when `forbid_t_junctions` is `true`)
/// free 90° T-junctions while permitting symmetric 45° Y-forks.
pub(super) fn audit_track_angles(
    topology: &Topology<'_>,
    min_angle_deg: f64,
    forbid_t_junctions: bool,
    covered_vertices: &HashSet<VertexKey>,
) -> Vec<Value> {
    let mut violations = Vec::new();
    for (&((layer_raw, x_nm, y_nm), net), dirs) in &topology.vertices {
        let key = (layer_raw, x_nm, y_nm);
        let layer_name = BoardLayer::try_from(layer_raw)
            .map(|l| l.as_str_name())
            .unwrap_or("BL_UNKNOWN");
        let is_covered = covered_vertices.contains(&key);
        let threshold = if dirs.len() == 2 && !is_covered {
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
                        "net": net,
                        "x_mm": rounded_mm(x_nm),
                        "y_mm": rounded_mm(y_nm),
                        "angle_deg": (angle_deg * 100.0).round() / 100.0,
                        "min_angle_deg": threshold,
                    }));
                }
            }
        }
        if forbid_t_junctions && !is_covered && dirs.len() >= 3 && has_right_angle_tee(dirs) {
            violations.push(json!({
                "kind": "t_junction",
                "layer": layer_name,
                "net": net,
                "x_mm": rounded_mm(x_nm),
                "y_mm": rounded_mm(y_nm),
                "angle_deg": 90.0,
                "min_angle_deg": min_angle_deg,
            }));
        }
    }
    violations
}

/// Detects a 90° T-junction: two nearly collinear segments (`>= 175°`) plus a
/// third segment meeting them at `~90°` (`85°..=95°`). Symmetric 45° Y-forks
/// (`135° / 135° / 90°`) have no collinear trunk pair and pass.
fn has_right_angle_tee(dirs: &[Direction]) -> bool {
    for (i, a) in dirs.iter().enumerate() {
        for (j, b) in dirs.iter().enumerate().skip(i.saturating_add(1)) {
            let ab_deg = (a.ux * b.ux + a.uy * b.uy)
                .clamp(-1.0, 1.0)
                .acos()
                .to_degrees();
            if ab_deg < 175.0 {
                continue;
            }
            for (k, c) in dirs.iter().enumerate() {
                if k == i || k == j {
                    continue;
                }
                let ac_deg = (a.ux * c.ux + a.uy * c.uy)
                    .clamp(-1.0, 1.0)
                    .acos()
                    .to_degrees();
                if (85.0..=95.0).contains(&ac_deg) {
                    return true;
                }
            }
        }
    }
    false
}

/// Flags straight copper tracks whose orientation deviates by more than `0.5°`
/// from `0° / 45° / 90°` octilinear directions.
pub(super) fn audit_octilinear_tracks(tracks: &[Track]) -> Vec<Value> {
    const TOLERANCE_DEG: f64 = 0.5;
    let mut violations = Vec::new();
    for track in tracks {
        let (Some(start), Some(end)) = (track.start, track.end) else {
            continue;
        };
        let dx = geometry::nm_to_mm(end.x_nm.saturating_sub(start.x_nm));
        let dy = geometry::nm_to_mm(end.y_nm.saturating_sub(start.y_nm));
        let len = dx.hypot(dy);
        if len < 1e-6 {
            continue;
        }
        let angle_deg = dy.atan2(dx).to_degrees().rem_euclid(180.0);
        let rem45 = angle_deg.rem_euclid(45.0);
        let deviation_deg = rem45.min(45.0 - rem45);
        if deviation_deg > TOLERANCE_DEG {
            violations.push(json!({
                "item_id": kiid_str(track.id.as_ref()),
                "layer": track.layer().as_str_name(),
                "net": track.net.as_ref().map(|n| n.name.as_str()).unwrap_or(""),
                "start_mm": { "x_mm": rounded_mm(start.x_nm), "y_mm": rounded_mm(start.y_nm) },
                "end_mm": { "x_mm": rounded_mm(end.x_nm), "y_mm": rounded_mm(end.y_nm) },
                "angle_deg": (angle_deg * 100.0).round() / 100.0,
                "deviation_deg": (deviation_deg * 100.0).round() / 100.0,
            }));
        }
    }
    violations
}

/// Flags short diagonal chamfer segments (`< min_miter_length_mm`) between two
/// uncovered degree-2 bends turning in the same direction (catching visually
/// invisible "micro fake miters" like `0.1 mm` corner cuts while allowing short
/// S/Z-jogs).
pub(super) fn audit_short_miters(
    tracks: &[Track],
    topology: &Topology<'_>,
    min_miter_length_mm: f64,
    covered_vertices: &HashSet<VertexKey>,
) -> Vec<Value> {
    if min_miter_length_mm <= 0.0 {
        return Vec::new();
    }
    let vertices = &topology.vertices;
    let mut violations = Vec::new();
    for track in tracks {
        let (Some(start), Some(end)) = (track.start, track.end) else {
            continue;
        };
        let dx = geometry::nm_to_mm(end.x_nm.saturating_sub(start.x_nm));
        let dy = geometry::nm_to_mm(end.y_nm.saturating_sub(start.y_nm));
        let len = dx.hypot(dy);
        if len < 1e-6 || len >= min_miter_length_mm {
            continue;
        }
        // Only diagonal chamfer segments (~45° off axes).
        let angle_mod_90 = dy.atan2(dx).to_degrees().rem_euclid(90.0);
        if (angle_mod_90 - 45.0).abs() > 10.0 {
            continue;
        }
        let start_key = (track.layer, start.x_nm, start.y_nm);
        let end_key = (track.layer, end.x_nm, end.y_nm);
        if covered_vertices.contains(&start_key) || covered_vertices.contains(&end_key) {
            continue;
        }
        let net = track.net.as_ref().map_or("", |n| n.name.as_str());
        let (Some(start_dirs), Some(end_dirs)) = (
            vertices.get(&(start_key, net)),
            vertices.get(&(end_key, net)),
        ) else {
            continue;
        };
        if start_dirs.len() != 2 || end_dirs.len() != 2 {
            continue;
        }
        let ux = dx / len;
        let uy = dy / len;
        let Some(prev_out) = other_direction(start_dirs, ux, uy) else {
            continue;
        };
        let Some(next_out) = other_direction(end_dirs, -ux, -uy) else {
            continue;
        };
        // Incoming vector into `start` is `-prev_out`.
        let in_x = -prev_out.0;
        let in_y = -prev_out.1;
        let angle_start = (prev_out.0 * ux + prev_out.1 * uy)
            .clamp(-1.0, 1.0)
            .acos()
            .to_degrees();
        let angle_end = (-ux * next_out.0 + -uy * next_out.1)
            .clamp(-1.0, 1.0)
            .acos()
            .to_degrees();
        if !(120.0..=150.0).contains(&angle_start) || !(120.0..=150.0).contains(&angle_end) {
            continue;
        }
        let turn_start = in_x * uy - in_y * ux;
        let turn_end = ux * next_out.1 - uy * next_out.0;
        if turn_start * turn_end > 0.0 {
            violations.push(json!({
                "item_id": kiid_str(track.id.as_ref()),
                "layer": track.layer().as_str_name(),
                "net": track.net.as_ref().map(|n| n.name.as_str()).unwrap_or(""),
                "start_mm": { "x_mm": rounded_mm(start.x_nm), "y_mm": rounded_mm(start.y_nm) },
                "end_mm": { "x_mm": rounded_mm(end.x_nm), "y_mm": rounded_mm(end.y_nm) },
                "length_mm": (len * 1000.0).round() / 1000.0,
                "min_miter_length_mm": min_miter_length_mm,
            }));
        }
    }
    violations
}

fn other_direction(dirs: &[Direction], self_ux: f64, self_uy: f64) -> Option<(f64, f64)> {
    let [a, b] = dirs else {
        return None;
    };
    let dot_a = a.ux * self_ux + a.uy * self_uy;
    let dot_b = b.ux * self_ux + b.uy * self_uy;
    if dot_a >= dot_b {
        Some((b.ux, b.uy))
    } else {
        Some((a.ux, a.uy))
    }
}

/// Flags track endpoints that land inside a same-net via pad or terminal
/// degree-1 endpoints inside a same-net footprint pad while missing the
/// via/pad center by more than `0.005 mm`.
pub(super) fn audit_center_alignment(
    tracks: &[Track],
    topology: &Topology<'_>,
    vias: &[Via],
    pads: &[PadTarget],
    covered: &HashSet<VertexKey>,
) -> Vec<Value> {
    const CENTER_TOL_MM: f64 = 0.005;
    let vertices = &topology.vertices;

    let mut vias_by_net = HashMap::<_, Vec<_>>::new();
    for via in vias {
        let Some(pos) = via.position else { continue };
        let radius = via_outer_radius_mm(via);
        if radius > CENTER_TOL_MM {
            let net = via.net.as_ref().map_or("", |n| n.name.as_str());
            let center = (geometry::nm_to_mm(pos.x_nm), geometry::nm_to_mm(pos.y_nm));
            vias_by_net.entry(net).or_default().push((
                kiid_str(via.id.as_ref()),
                center,
                radius,
                via_copper_layers(via, None),
            ));
        }
    }
    let mut pads_by_net = HashMap::<_, Vec<_>>::new();
    for pad in pads {
        for (&layer, shape) in &pad.shapes {
            pads_by_net
                .entry((pad.net.as_str(), layer))
                .or_default()
                .push((pad, shape));
        }
    }
    if vias_by_net.is_empty() && pads_by_net.is_empty() {
        return Vec::new();
    }
    let mut violations = Vec::new();
    let mut visited = HashSet::new();

    for track in tracks {
        let (Some(start), Some(end)) = (track.start, track.end) else {
            continue;
        };
        let layer = track.layer();
        let net = track.net.as_ref().map(|n| n.name.as_str()).unwrap_or("");
        let net_vias = vias_by_net.get(net);
        let net_pads = pads_by_net.get(&(net, layer));
        if net_vias.is_none() && net_pads.is_none() {
            continue;
        }
        for pt in [start, end] {
            let key = (track.layer, pt.x_nm, pt.y_nm);
            // A centered landing stays valid even if another terminal caused
            // overlapping pads on this net to be loaded.
            if covered.contains(&key) || !visited.insert((key, net)) {
                continue;
            }
            let px = geometry::nm_to_mm(pt.x_nm);
            let py = geometry::nm_to_mm(pt.y_nm);

            let mut matched_via = false;
            for &(id, center, radius, ref layers) in net_vias.into_iter().flatten() {
                let dx = px - center.0;
                let dy = py - center.1;
                if dx.abs() >= radius || dy.abs() >= radius || !layers.contains(&layer) {
                    continue;
                }
                let dist = dx.hypot(dy);
                if dist > CENTER_TOL_MM && dist < radius {
                    matched_via = true;
                    violations.push(json!({
                        "target_kind": "via",
                        "target_id": id,
                        "track_id": kiid_str(track.id.as_ref()),
                        "layer": layer.as_str_name(),
                        "net": net,
                        "endpoint_mm": { "x_mm": rounded_mm(pt.x_nm), "y_mm": rounded_mm(pt.y_nm) },
                        "target_center_mm": {
                            "x_mm": geometry::round_mm(center.0),
                            "y_mm": geometry::round_mm(center.1),
                        },
                        "offset_mm": (dist * 1000.0).round() / 1000.0,
                    }));
                    break;
                }
            }
            if matched_via {
                continue;
            }

            // For footprint pads, only flag terminal (degree-1) track endpoints
            // inside the pad copper to avoid flagging intentional multi-branch
            // buses passing along large pads.
            let is_terminal = vertices
                .get(&(key, net))
                .is_some_and(|dirs| dirs.len() == 1);
            if !is_terminal {
                continue;
            }
            for &(pad, shape) in net_pads.into_iter().flatten() {
                if !shape.contains_point(px, py) {
                    continue;
                }
                let dist = (px - pad.center_mm.0).hypot(py - pad.center_mm.1);
                if dist > CENTER_TOL_MM {
                    violations.push(json!({
                        "target_kind": "pad",
                        "reference": pad.reference,
                        "pad": pad.number,
                        "track_id": kiid_str(track.id.as_ref()),
                        "layer": layer.as_str_name(),
                        "net": net,
                        "endpoint_mm": { "x_mm": rounded_mm(pt.x_nm), "y_mm": rounded_mm(pt.y_nm) },
                        "target_center_mm": {
                            "x_mm": geometry::round_mm(pad.center_mm.0),
                            "y_mm": geometry::round_mm(pad.center_mm.1),
                        },
                        "offset_mm": (dist * 1000.0).round() / 1000.0,
                    }));
                    break;
                }
            }
        }
    }
    violations
}

pub(super) fn via_outer_radius_mm(via: &Via) -> f64 {
    let copper_r = via
        .pad_stack
        .as_ref()
        .map(|ps| {
            ps.copper_layers
                .iter()
                .filter_map(|l| l.size)
                .map(|sz| geometry::nm_to_mm(sz.x_nm.max(sz.y_nm)) * 0.5)
                .fold(0.0_f64, f64::max)
        })
        .unwrap_or(0.0);
    if copper_r > 0.0 {
        return copper_r;
    }
    via.pad_stack
        .as_ref()
        .and_then(|ps| ps.drill.as_ref())
        .and_then(|d| d.diameter)
        .map_or(0.0, |sz| geometry::nm_to_mm(sz.x_nm.max(sz.y_nm)) * 0.5)
}

/// Flags same-layer, same-net overlapping/coincident parallel tracks and
/// redundant track-graph cycles (double-routed traces that split and rejoin on
/// the same copper layer).
pub(super) fn audit_redundant_tracks(tracks: &[Track], topology: &Topology<'_>) -> Vec<Value> {
    let mut violations = Vec::new();
    let mut by_layer_net: BTreeMap<(i32, &str), Vec<TraceSpan<'_>>> = BTreeMap::new();
    for track in tracks {
        let net = track.net.as_ref().map_or("", |n| n.name.as_str());
        if !net.is_empty()
            && let Some(span) = TraceSpan::from_track(track)
        {
            by_layer_net
                .entry((track.layer, net))
                .or_default()
                .push(span);
        }
    }
    for ((layer_raw, net), mut group) in by_layer_net {
        let layer_name = BoardLayer::try_from(layer_raw)
            .map(|l| l.as_str_name())
            .unwrap_or("BL_UNKNOWN");
        // Sweep in X so disjoint copper never reaches the distance calculation.
        group.sort_by(|a, b| a.left.total_cmp(&b.left).then(a.id.cmp(b.id)));
        for (i, a) in group.iter().enumerate() {
            for b in group.iter().skip(i + 1).take_while(|b| b.left < a.right) {
                if let Some((overlap, distance)) = a.overlap(b) {
                    violations.push(json!({
                        "kind": "overlapping_same_net_tracks",
                        "layer": layer_name,
                        "net": net,
                        "item_ids": [a.id, b.id],
                        "overlap_mm": (overlap * 1000.0).round() / 1000.0,
                        "center_distance_mm": (distance * 1000.0).round() / 1000.0,
                    }));
                }
            }
        }
    }

    // Same-layer same-net track/arc cycles via disjoint-set union.
    let mut node_ids = HashMap::new();
    let mut dsu = DisjointSet::default();
    for edge in &topology.edges {
        let (start, end) = (edge.start, edge.end);
        if edge.net.is_empty() || start == end {
            continue;
        }
        let u = dsu.intern(&mut node_ids, edge.node(start));
        let v = dsu.intern(&mut node_ids, edge.node(end));
        if !dsu.union(u, v) {
            let layer = BoardLayer::try_from(edge.layer)
                .map(|l| l.as_str_name())
                .unwrap_or("BL_UNKNOWN");
            violations.push(json!({
                "kind": "redundant_same_net_loop",
                "layer": layer,
                "net": edge.net,
                "item_type": edge.kind(),
                "item_id": edge.id,
                "start_mm": { "x_mm": rounded_mm(start.x_nm), "y_mm": rounded_mm(start.y_nm) },
                "end_mm": { "x_mm": rounded_mm(end.x_nm), "y_mm": rounded_mm(end.y_nm) },
            }));
        }
    }
    violations
}

const MIN_OVERLAP_MM: f64 = 0.05;

struct TraceSpan<'a> {
    id: &'a str,
    start: Point,
    end: Point,
    unit: Point,
    length: f64,
    radius: f64,
    left: f64,
    right: f64,
}

impl<'a> TraceSpan<'a> {
    fn from_track(track: &'a Track) -> Option<Self> {
        let [start, end] = [track.start?, track.end?]
            .map(|p| (geometry::nm_to_mm(p.x_nm), geometry::nm_to_mm(p.y_nm)));
        let (dx, dy) = (end.0 - start.0, end.1 - start.1);
        let length = dx.hypot(dy);
        if length <= MIN_OVERLAP_MM {
            return None;
        }
        let radius = geometry::nm_to_mm(track.width?.value_nm) * 0.5;
        Some(Self {
            id: kiid_str(track.id.as_ref()),
            start,
            end,
            unit: (dx / length, dy / length),
            length,
            radius,
            left: start.0.min(end.0) - radius,
            right: start.0.max(end.0) + radius,
        })
    }

    fn overlap(&self, other: &Self) -> Option<(f64, f64)> {
        const PARALLEL_SIN_TOL: f64 = 0.035; // ~2 degrees
        if (self.unit.0 * other.unit.1 - self.unit.1 * other.unit.0).abs() > PARALLEL_SIN_TOL {
            return None;
        }
        // Require shared length on both axes. Only finite centerlines count,
        // including when the nearest point is inside both segments.
        let project = |a: &Self, b: &Self| {
            let [p, q] = [b.start, b.end]
                .map(|(x, y)| (x - a.start.0) * a.unit.0 + (y - a.start.1) * a.unit.1);
            p.max(q).min(a.length) - p.min(q).max(0.0)
        };
        let overlap = project(self, other).min(project(other, self));
        if overlap <= MIN_OVERLAP_MM {
            return None;
        }
        let distance = segment_to_segment_distance(self.start, self.end, other.start, other.end);
        (distance < self.radius + other.radius - 1e-9).then_some((overlap, distance))
    }
}

#[derive(Default)]
struct DisjointSet {
    parent: Vec<usize>,
}

impl DisjointSet {
    fn intern<'a>(&mut self, node_ids: &mut HashMap<Node<'a>, usize>, pt: Node<'a>) -> usize {
        if let Some(&id) = node_ids.get(&pt) {
            id
        } else {
            let id = self.parent.len();
            self.parent.push(id);
            node_ids.insert(pt, id);
            id
        }
    }

    fn find(&mut self, mut x: usize) -> usize {
        while let Some(&p) = self.parent.get(x) {
            if p == x {
                break;
            }
            if let Some(&gp) = self.parent.get(p)
                && let Some(slot) = self.parent.get_mut(x)
            {
                *slot = gp;
            }
            x = p;
        }
        x
    }

    fn union(&mut self, a: usize, b: usize) -> bool {
        let ra = self.find(a);
        let rb = self.find(b);
        if ra == rb {
            return false;
        }
        if let Some(slot) = self.parent.get_mut(ra) {
            *slot = rb;
        }
        true
    }
}
