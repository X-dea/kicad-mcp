//! PCB track, differential-pair, and via routing.

use anyhow::{Result, bail, ensure};
use kicad_ipc_client::geometry;
use kicad_ipc_proto as proto;
use prost_types::Any;
use proto::kiapi::{
    board::types::{
        BoardLayer, DrillProperties, PadStack, PadStackLayer, PadStackType, Track, Via, ViaType,
    },
    common::types::{DocumentType, Vector2},
};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};

use super::{parse_copper_layer, resolve_net, summarize_track, summarize_via};
use crate::{PointMm, Session, session::items_json};

mod polyline;

/// Single copper track segment (`start_mm` + `end_mm`) or polyline
/// (`points_mm`).
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct TrackSpec {
    /// Segment start in mm (paired with `end_mm`).
    pub(super) start_mm: Option<PointMm>,
    /// Segment end in mm (paired with `start_mm`).
    pub(super) end_mm: Option<PointMm>,
    /// Ordered polyline waypoints in mm (`>= 2` points).
    pub(super) points_mm: Option<Vec<PointMm>>,
    /// 45° chamfer cutback in mm for polyline bends sharper than 135°.
    pub(super) miter_mm: Option<f64>,
    /// Trace width in mm (default `0.25`).
    pub(super) width_mm: Option<f64>,
    /// Copper layer (default `BL_F_Cu`).
    pub(super) layer: Option<String>,
    /// Net name (exact or `/<name>`).
    pub(super) net: Option<String>,
}

/// Edge-coupled differential pair routing request.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct DiffPairRequest {
    /// Active PCB handle.
    handle: String,
    /// Positive net name (e.g. `ETH_TX+`).
    net_p: String,
    /// Negative net name (e.g. `ETH_TX-`).
    net_n: String,
    /// Centerline waypoints in mm (`>= 2` points).
    points_mm: Vec<PointMm>,
    /// 45° chamfer cutback in mm for centerline bends sharper than 135°.
    miter_mm: Option<f64>,
    /// Trace width in mm (default `0.25`).
    width_mm: Option<f64>,
    /// Edge-to-edge intra-pair gap in mm (default `0.20`).
    gap_mm: Option<f64>,
    /// Copper layer (default `BL_F_Cu`).
    layer: Option<String>,
    /// Fan-in pad start for positive trace (routed via 45° octilinear dogleg).
    start_p_mm: Option<PointMm>,
    /// Fan-in pad start for negative trace (routed via 45° octilinear dogleg).
    start_n_mm: Option<PointMm>,
    /// Fan-out pad end for positive trace (routed via 45° octilinear dogleg).
    end_p_mm: Option<PointMm>,
    /// Fan-out pad end for negative trace (routed via 45° octilinear dogleg).
    end_n_mm: Option<PointMm>,
    /// Return raw protobuf JSON (default `false`).
    #[serde(default)]
    verbose: bool,
}

/// Through-hole copper via specification.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct ViaSpec {
    /// Center X in mm.
    x_mm: f64,
    /// Center Y in mm.
    y_mm: f64,
    /// Outer copper diameter in mm (default `0.6`).
    size_mm: Option<f64>,
    /// Finished drill diameter in mm (default `0.3`).
    drill_mm: Option<f64>,
    /// Net name (exact or `/<name>`).
    net: Option<String>,
}

impl Session {
    /// Creates one or more copper tracks (single segments or multi-point
    /// polylines with optional 45° corner mitering) in a single `CreateItems`
    /// IPC request.
    pub(crate) fn pcb_add_tracks(
        &mut self,
        handle: &str,
        tracks: &[TrackSpec],
        verbose: bool,
    ) -> Result<Value> {
        self.write_gate()?;
        ensure!(
            !tracks.is_empty(),
            "tracks must contain at least one segment"
        );
        let board = self.require_document(handle, DocumentType::DoctypePcb)?;
        let needs_nets = tracks.iter().any(|t| t.net.is_some());
        let board_nets = if needs_nets {
            self.client()?.board_nets(&board, &[])?
        } else {
            Vec::new()
        };

        let mut payloads = Vec::with_capacity(tracks.len());
        for spec in tracks {
            let width_mm = spec.width_mm.unwrap_or(0.25);
            ensure!(width_mm > 0.0, "track width_mm must be positive");
            let width_dist = geometry::distance_mm(width_mm)?;
            let layer = parse_copper_layer(spec.layer.as_deref().unwrap_or("BL_F_Cu"))?;
            let net = spec
                .net
                .as_deref()
                .map(|name| resolve_net(&board_nets, name))
                .transpose()?;
            let segments = expand_track_segments(spec)?;
            for (start, end) in segments {
                let track = Track {
                    start: Some(start),
                    end: Some(end),
                    width: Some(width_dist),
                    layer: layer as i32,
                    net: net.clone(),
                    ..Default::default()
                };
                payloads.push(Any::from_msg(&track)?);
            }
        }

        let created = self.client()?.create_items(&board, payloads, None)?;
        if verbose {
            return items_json(&created);
        }
        let mut summaries = Vec::with_capacity(created.len());
        for item in &created {
            let trk: Track = item.to_msg()?;
            summaries.push(summarize_track(&trk));
        }
        Ok(Value::Array(summaries))
    }

    /// Routes an edge-coupled differential pair along centerline waypoints
    /// (with optional 45° `miter_mm` chamfering) and optional pad
    /// fan-in/fan-out, reporting trace lengths and intra-pair skew.
    pub(crate) fn pcb_add_diff_pair(&mut self, req: DiffPairRequest) -> Result<Value> {
        self.write_gate()?;
        let width_mm = req.width_mm.unwrap_or(0.25);
        let gap_mm = req.gap_mm.unwrap_or(0.20);
        ensure!(
            width_mm.is_finite() && width_mm > 0.0 && gap_mm.is_finite() && gap_mm > 0.0,
            "width_mm and gap_mm must be finite and positive"
        );
        ensure!(
            req.points_mm.len() >= 2,
            "points_mm requires at least 2 centerline waypoints"
        );
        ensure!(
            req.start_p_mm.is_some() == req.start_n_mm.is_some(),
            "start_p_mm and start_n_mm must be provided together"
        );
        ensure!(
            req.end_p_mm.is_some() == req.end_n_mm.is_some(),
            "end_p_mm and end_n_mm must be provided together"
        );

        let board = self.require_document(&req.handle, DocumentType::DoctypePcb)?;
        let layer = parse_copper_layer(req.layer.as_deref().unwrap_or("BL_F_Cu"))?;
        let nets = self.client()?.board_nets(&board, &[])?;
        let net_p = resolve_net(&nets, &req.net_p)?;
        let net_n = resolve_net(&nets, &req.net_n)?;
        ensure!(
            net_p.name != net_n.name,
            "net_p and net_n must be distinct nets (both resolved to `{}`)",
            net_p.name
        );

        let center = req
            .points_mm
            .iter()
            .map(|p| (p.x_mm, p.y_mm))
            .collect::<Vec<_>>();
        let (p_pts, n_pts) = plan_diff_pair_polylines(
            &center,
            req.miter_mm,
            DiffPairGeometry { width_mm, gap_mm },
            req.start_p_mm.zip(req.start_n_mm),
            req.end_p_mm.zip(req.end_n_mm),
        )?;

        let width_dist = geometry::distance_mm(width_mm)?;
        let mut payloads = Vec::new();
        let mut len_p_mm = 0.0_f64;
        let mut len_n_mm = 0.0_f64;

        for (pts, net_obj, is_p) in [(&p_pts, &net_p, true), (&n_pts, &net_n, false)] {
            for &[p1, p2] in pts.array_windows() {
                let start_nm = geometry::vector2_mm(p1.0, p1.1)?;
                let end_nm = geometry::vector2_mm(p2.0, p2.1)?;
                if start_nm == end_nm {
                    continue;
                }
                let seg_len = (p2.0 - p1.0).hypot(p2.1 - p1.1);
                if is_p {
                    len_p_mm += seg_len;
                } else {
                    len_n_mm += seg_len;
                }
                let track = Track {
                    start: Some(start_nm),
                    end: Some(end_nm),
                    width: Some(width_dist),
                    layer: layer as i32,
                    net: Some(net_obj.clone()),
                    ..Default::default()
                };
                payloads.push(Any::from_msg(&track)?);
            }
        }
        ensure!(
            !payloads.is_empty(),
            "differential pair route produced zero non-degenerate segments"
        );

        let created = self.client()?.create_items(&board, payloads, None)?;
        let tracks_json = if req.verbose {
            items_json(&created)?
        } else {
            let mut rows = Vec::with_capacity(created.len());
            for item in &created {
                let trk: Track = item.to_msg()?;
                rows.push(summarize_track(&trk));
            }
            Value::Array(rows)
        };
        let round4 = |v: f64| (v * 10_000.0).round() / 10_000.0;
        Ok(json!({
            "track_count": created.len(),
            "tracks": tracks_json,
            "length_p_mm": round4(len_p_mm),
            "length_n_mm": round4(len_n_mm),
            "skew_mm": round4((len_p_mm - len_n_mm).abs()),
        }))
    }

    /// Places one or more through-hole copper vias in a single `CreateItems`
    /// IPC request.
    pub(crate) fn pcb_add_vias(
        &mut self,
        handle: &str,
        vias: &[ViaSpec],
        verbose: bool,
    ) -> Result<Value> {
        self.write_gate()?;
        ensure!(!vias.is_empty(), "vias must contain at least one via");
        let board = self.require_document(handle, DocumentType::DoctypePcb)?;
        let needs_nets = vias.iter().any(|v| v.net.is_some());
        let board_nets = if needs_nets {
            self.client()?.board_nets(&board, &[])?
        } else {
            Vec::new()
        };

        let mut payloads = Vec::with_capacity(vias.len());
        for spec in vias {
            let size_mm = spec.size_mm.unwrap_or(0.6);
            let drill_mm = spec.drill_mm.unwrap_or(0.3);
            ensure!(
                size_mm > 0.0 && drill_mm > 0.0 && drill_mm < size_mm,
                "via requires 0 < drill_mm < size_mm (got drill={drill_mm}, size={size_mm})"
            );
            let dia_nm = geometry::mm_to_nm(size_mm)?;
            let drill_nm = geometry::mm_to_nm(drill_mm)?;
            let net = spec
                .net
                .as_deref()
                .map(|name| resolve_net(&board_nets, name))
                .transpose()?;

            let via = Via {
                position: Some(geometry::vector2_mm(spec.x_mm, spec.y_mm)?),
                r#type: ViaType::VtThrough as i32,
                net,
                pad_stack: Some(PadStack {
                    r#type: PadStackType::PstNormal as i32,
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
                            x_nm: dia_nm,
                            y_nm: dia_nm,
                        }),
                        ..Default::default()
                    }],
                    ..Default::default()
                }),
                ..Default::default()
            };
            payloads.push(Any::from_msg(&via)?);
        }

        let created = self.client()?.create_items(&board, payloads, None)?;
        if verbose {
            return items_json(&created);
        }
        let mut summaries = Vec::with_capacity(created.len());
        for item in &created {
            let via: Via = item.to_msg()?;
            summaries.push(summarize_via(&via));
        }
        Ok(Value::Array(summaries))
    }
}

/// Expands a track request into the board segments submitted to KiCad.
pub(super) fn expand_track_segments(spec: &TrackSpec) -> Result<Vec<(Vector2, Vector2)>> {
    match (&spec.start_mm, &spec.end_mm, &spec.points_mm) {
        (Some(start_pt), Some(end_pt), None) => {
            ensure!(
                spec.miter_mm.is_none(),
                "miter_mm is only supported when using `points_mm`, not `start_mm`/`end_mm`"
            );
            let start = geometry::vector2_mm(start_pt.x_mm, start_pt.y_mm)?;
            let end = geometry::vector2_mm(end_pt.x_mm, end_pt.y_mm)?;
            ensure!(
                start != end,
                "track requires two distinct endpoints (got ({}, {}))",
                start_pt.x_mm,
                start_pt.y_mm
            );
            Ok(vec![(start, end)])
        }
        (None, None, Some(points)) => {
            ensure!(
                points.len() >= 2,
                "track `points_mm` requires at least 2 waypoints"
            );
            if let Some(miter) = spec.miter_mm {
                let raw_pts: Vec<(f64, f64)> = points.iter().map(|p| (p.x_mm, p.y_mm)).collect();
                let routed = polyline::miter_polyline(&raw_pts, miter)?;
                let mut segments = Vec::with_capacity(routed.len().saturating_sub(1));
                for &[a, b] in routed.array_windows() {
                    segments.push((
                        geometry::vector2_mm(a.0, a.1)?,
                        geometry::vector2_mm(b.0, b.1)?,
                    ));
                }
                return Ok(segments);
            }
            let mut segments = Vec::with_capacity(points.len().saturating_sub(1));
            for &[a, b] in points.array_windows() {
                let start = geometry::vector2_mm(a.x_mm, a.y_mm)?;
                let end = geometry::vector2_mm(b.x_mm, b.y_mm)?;
                ensure!(
                    start != end,
                    "track `points_mm` contains consecutive duplicate points at ({}, {})",
                    a.x_mm,
                    a.y_mm
                );
                segments.push((start, end));
            }
            Ok(segments)
        }
        _ => bail!(
            "provide either `start_mm` + `end_mm` OR `points_mm` (>= 2 waypoints) for each track"
        ),
    }
}

type Point2 = (f64, f64);
type DiffPairRoutes = (Vec<Point2>, Vec<Point2>);
type FanPair<'a> = (&'a [Point2], &'a [Point2]);

/// Copper width and requested edge-to-edge gap for a differential pair.
#[derive(Debug, Clone, Copy)]
struct DiffPairGeometry {
    width_mm: f64,
    gap_mm: f64,
}

impl DiffPairGeometry {
    fn pitch(self) -> f64 {
        self.width_mm + self.gap_mm
    }

    fn half_pitch(self) -> f64 {
        self.pitch() / 2.0
    }
}

#[derive(Debug, Clone, Copy)]
enum FanEnd {
    Start,
    End,
}

impl FanEnd {
    const fn cross_error(self) -> &'static str {
        match self {
            Self::Start => {
                "differential pair start fan-in traces would cross on the same layer; swap polarity via vias or reverse waypoints"
            }
            Self::End => {
                "differential pair end fan-out traces would cross on the same layer; swap polarity via vias"
            }
        }
    }

    const fn short_prefix(self) -> &'static str {
        match self {
            Self::Start => "differential pair start fan-in traces would short on the same layer",
            Self::End => "differential pair end fan-out traces would short on the same layer",
        }
    }
}

fn plan_diff_pair_polylines(
    center: &[(f64, f64)],
    miter_mm: Option<f64>,
    geom: DiffPairGeometry,
    start: Option<(PointMm, PointMm)>,
    end: Option<(PointMm, PointMm)>,
) -> Result<DiffPairRoutes> {
    ensure!(
        geom.width_mm.is_finite()
            && geom.width_mm > 0.0
            && geom.gap_mm.is_finite()
            && geom.gap_mm > 0.0,
        "width_mm and gap_mm must be finite and positive"
    );
    for (p, n) in [start, end].into_iter().flatten() {
        let _ = geometry::vector2_mm(p.x_mm, p.y_mm)?;
        let _ = geometry::vector2_mm(n.x_mm, n.y_mm)?;
    }

    let mitered;
    let route_center = if let Some(miter) = miter_mm {
        mitered = polyline::miter_polyline(center, miter)?;
        mitered.as_slice()
    } else {
        center
    };
    let half_pitch = geom.half_pitch();
    let left_pts = polyline::offset_polyline(route_center, -half_pitch)?;
    let right_pts = polyline::offset_polyline(route_center, half_pitch)?;

    // Pick the side assignment that minimizes total fan-in/fan-out distance
    // so P and N traces never cross each other on entry/exit.
    let dist = |a: (f64, f64), b: (f64, f64)| (a.0 - b.0).hypot(a.1 - b.1);
    let mut cost_normal = 0.0_f64;
    let mut cost_swapped = 0.0_f64;
    if let (Some((sp, sn)), Some(&l0), Some(&r0)) = (start, left_pts.first(), right_pts.first()) {
        cost_normal += dist((sp.x_mm, sp.y_mm), l0) + dist((sn.x_mm, sn.y_mm), r0);
        cost_swapped += dist((sp.x_mm, sp.y_mm), r0) + dist((sn.x_mm, sn.y_mm), l0);
    }
    if let (Some((ep, en)), Some(&ll), Some(&rl)) = (end, left_pts.last(), right_pts.last()) {
        cost_normal += dist((ep.x_mm, ep.y_mm), ll) + dist((en.x_mm, en.y_mm), rl);
        cost_swapped += dist((ep.x_mm, ep.y_mm), rl) + dist((en.x_mm, en.y_mm), ll);
    }
    let (mut p_pts, mut n_pts) = if cost_swapped < cost_normal {
        (right_pts, left_pts)
    } else {
        (left_pts, right_pts)
    };

    if let (Some((sp, sn)), [p0, p1, ..], [n0, n1, ..]) =
        (start, p_pts.as_slice(), n_pts.as_slice())
    {
        let p_cands = octilinear_fan_candidates((sp.x_mm, sp.y_mm), *p0, unit_vec(*p0, *p1));
        let n_cands = octilinear_fan_candidates((sn.x_mm, sn.y_mm), *n0, unit_vec(*n0, *n1));
        let (p_fan, n_fan) =
            select_fan_pair(&p_cands, &n_cands, &p_pts, &n_pts, geom, FanEnd::Start)?;
        prepend_fan(&mut p_pts, p_fan);
        prepend_fan(&mut n_pts, n_fan);
    }

    if let (Some((ep, en)), [.., p_prev, pl], [.., n_prev, nl]) =
        (end, p_pts.as_slice(), n_pts.as_slice())
    {
        let p_cands = octilinear_fan_candidates((ep.x_mm, ep.y_mm), *pl, unit_vec(*pl, *p_prev));
        let n_cands = octilinear_fan_candidates((en.x_mm, en.y_mm), *nl, unit_vec(*nl, *n_prev));
        let (p_fan, n_fan) =
            select_fan_pair(&p_cands, &n_cands, &p_pts, &n_pts, geom, FanEnd::End)?;
        append_fan(&mut p_pts, p_fan);
        append_fan(&mut n_pts, n_fan);
    }

    Ok((simplify_collinear(p_pts)?, simplify_collinear(n_pts)?))
}

struct FanCandidate {
    /// Points ordered from pad to coupled endpoint (`target`).
    points: Vec<(f64, f64)>,
    /// Cosine of interior bend angle at `target` (`-1.0` = 180° collinear,
    /// `-0.707` = 135°, `0.0` = 90°, `> 0.0` = acute). Lower is better.
    target_dot: f64,
}

fn octilinear_fan_candidates(
    pad: (f64, f64),
    target: (f64, f64),
    coupled_dir: (f64, f64),
) -> Vec<FanCandidate> {
    const EPS: f64 = 1e-6;
    let pad = (geometry::round_mm(pad.0), geometry::round_mm(pad.1));
    let dx = target.0 - pad.0;
    let dy = target.1 - pad.1;
    let adx = dx.abs();
    let ady = dy.abs();
    if adx <= EPS && ady <= EPS {
        return vec![FanCandidate {
            points: vec![target],
            target_dot: -1.0,
        }];
    }
    if adx <= EPS || ady <= EPS || (adx - ady).abs() <= EPS {
        let dir = unit_vec(target, pad);
        return vec![FanCandidate {
            points: vec![pad, target],
            target_dot: dot_product(dir, coupled_dir),
        }];
    }

    let diag_len = adx.min(ady);
    let diag = (dx.signum() * diag_len, dy.signum() * diag_len);
    let axis = (dx - diag.0, dy - diag.1);
    let elbow_diag_first = (
        geometry::round_mm(pad.0 + diag.0),
        geometry::round_mm(pad.1 + diag.1),
    );
    let elbow_axis_first = (
        geometry::round_mm(pad.0 + axis.0),
        geometry::round_mm(pad.1 + axis.1),
    );

    vec![
        FanCandidate {
            points: vec![pad, elbow_diag_first, target],
            target_dot: dot_product(unit_vec(target, elbow_diag_first), coupled_dir),
        },
        FanCandidate {
            points: vec![pad, elbow_axis_first, target],
            target_dot: dot_product(unit_vec(target, elbow_axis_first), coupled_dir),
        },
    ]
}

fn select_fan_pair<'a>(
    p_cands: &'a [FanCandidate],
    n_cands: &'a [FanCandidate],
    p_trace: &[Point2],
    n_trace: &[Point2],
    geom: DiffPairGeometry,
    end: FanEnd,
) -> Result<FanPair<'a>> {
    // 1 nm tolerance matching `geometry::round_mm` precision.
    const EPS: f64 = 1e-6;
    let target_pitch = geom.pitch();
    let mut best: Option<((f64, f64, f64), FanPair<'a>)> = None;
    let mut best_short_clearance: Option<f64> = None;

    for pc in p_cands {
        let d_p_n = polylines_min_distance(&pc.points, n_trace);
        if d_p_n == 0.0 {
            continue;
        }
        for nc in n_cands {
            let d_n_p = polylines_min_distance(&nc.points, p_trace);
            if d_n_p == 0.0 {
                continue;
            }
            let d_p_nc = polylines_min_distance(&pc.points, &nc.points);
            if d_p_nc == 0.0 {
                continue;
            }
            let min_dist = d_p_n.min(d_n_p).min(d_p_nc);
            let edge_clearance = min_dist - geom.width_mm;
            if edge_clearance <= EPS {
                best_short_clearance = Some(
                    best_short_clearance.map_or(edge_clearance, |prev| prev.max(edge_clearance)),
                );
                continue;
            }
            let raw_deficit = (target_pitch - min_dist).max(0.0);
            let clearance_deficit = if raw_deficit <= EPS { 0.0 } else { raw_deficit };
            let score = (
                clearance_deficit,
                pc.target_dot.max(nc.target_dot),
                pc.target_dot + nc.target_dot,
            );
            let is_better = match best {
                None => true,
                Some((best_score, _)) => {
                    score
                        .0
                        .total_cmp(&best_score.0)
                        .then_with(|| score.1.total_cmp(&best_score.1))
                        .then_with(|| score.2.total_cmp(&best_score.2))
                        == std::cmp::Ordering::Less
                }
            };
            if is_better {
                best = Some((score, (pc.points.as_slice(), nc.points.as_slice())));
            }
        }
    }

    if let Some((_, pair)) = best {
        return Ok(pair);
    }
    if let Some(clearance) = best_short_clearance {
        bail!(
            "{} (best edge clearance {:.4} mm <= 0 for width_mm={}); widen pad spacing, move waypoints, or reduce width_mm",
            end.short_prefix(),
            clearance,
            geom.width_mm,
        );
    }
    bail!("{}", end.cross_error())
}

fn prepend_fan(trace: &mut Vec<(f64, f64)>, fan: &[(f64, f64)]) {
    if let Some((_, prefix)) = fan.split_last()
        && !prefix.is_empty()
    {
        trace.splice(0..0, prefix.iter().copied());
    }
}

fn append_fan(trace: &mut Vec<(f64, f64)>, fan: &[(f64, f64)]) {
    if let Some((_, prefix)) = fan.split_last() {
        trace.extend(prefix.iter().rev().copied());
    }
}

fn polylines_min_distance(a: &[Point2], b: &[Point2]) -> f64 {
    let mut min_dist = f64::INFINITY;
    for &[a1, a2] in a.array_windows() {
        for &[b1, b2] in b.array_windows() {
            let d = polyline::segment_distance(a1, a2, b1, b2);
            if d < min_dist {
                min_dist = d;
                if min_dist == 0.0 {
                    return 0.0;
                }
            }
        }
    }
    min_dist
}

fn simplify_collinear(points: Vec<(f64, f64)>) -> Result<Vec<(f64, f64)>> {
    let mut out: Vec<(f64, f64)> = Vec::with_capacity(points.len());
    for pt in points {
        let rounded = (geometry::round_mm(pt.0), geometry::round_mm(pt.1));
        let nm = geometry::vector2_mm(rounded.0, rounded.1)?;
        if let Some(&last) = out.last()
            && geometry::vector2_mm(last.0, last.1)? == nm
        {
            continue;
        }
        if let [.., a, b] = out.as_slice() {
            let u1 = unit_vec(*a, *b);
            let u2 = unit_vec(*b, rounded);
            let cross = u1.0 * u2.1 - u1.1 * u2.0;
            let dot = dot_product(u1, u2);
            if cross.abs() < 1e-7 && dot > 0.0 {
                if let Some(last_slot) = out.last_mut() {
                    *last_slot = rounded;
                }
                continue;
            }
        }
        out.push(rounded);
    }
    Ok(out)
}

fn unit_vec(from: (f64, f64), to: (f64, f64)) -> (f64, f64) {
    let dx = to.0 - from.0;
    let dy = to.1 - from.1;
    let len = dx.hypot(dy);
    if len <= 1e-12 {
        (0.0, 0.0)
    } else {
        (dx / len, dy / len)
    }
}

fn dot_product(a: (f64, f64), b: (f64, f64)) -> f64 {
    (a.0 * b.0 + a.1 * b.1).clamp(-1.0, 1.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expand_track_segments_rejects_miter_on_single_segment_and_duplicate_waypoints() {
        let bad_miter = TrackSpec {
            start_mm: Some(PointMm {
                x_mm: 0.0,
                y_mm: 0.0,
            }),
            end_mm: Some(PointMm {
                x_mm: 5.0,
                y_mm: 0.0,
            }),
            points_mm: None,
            miter_mm: Some(0.5),
            width_mm: None,
            layer: None,
            net: None,
        };
        assert!(expand_track_segments(&bad_miter).is_err());

        let dup_poly = TrackSpec {
            start_mm: None,
            end_mm: None,
            points_mm: Some(vec![
                PointMm {
                    x_mm: 1.0,
                    y_mm: 2.0,
                },
                PointMm {
                    x_mm: 1.0,
                    y_mm: 2.0,
                },
            ]),
            miter_mm: None,
            width_mm: None,
            layer: None,
            net: None,
        };
        assert!(expand_track_segments(&dup_poly).is_err());
    }

    fn assert_octilinear_and_obtuse(trace: &[(f64, f64)]) {
        for &[a, b] in trace.array_windows() {
            let angle_deg = (b.1 - a.1).atan2(b.0 - a.0).to_degrees().rem_euclid(180.0);
            let rem45 = angle_deg.rem_euclid(45.0);
            let dev = rem45.min(45.0 - rem45);
            assert!(
                dev < 0.05,
                "expected octilinear segment between {a:?} and {b:?}, got {angle_deg}°"
            );
        }
        for &[a, b, c] in trace.array_windows() {
            let v1 = unit_vec(b, a);
            let v2 = unit_vec(b, c);
            let deg = dot_product(v1, v2).acos().to_degrees();
            assert!(
                deg >= 134.5,
                "expected >= 135-degree bend at {b:?}, got {deg}°"
            );
        }
    }

    #[test]
    fn plan_diff_pair_routes_octilinear_fan_in_out_and_rejects_opposite_end_swap() {
        let center = [(2.0, 0.0), (10.0, 0.0)];
        let geom_half_025 = DiffPairGeometry {
            width_mm: 0.25,
            gap_mm: 0.25,
        };
        // Start P is on the +Y side (+1), N on the -Y side (-1); planner
        // should assign P to +0.25 and N to -0.25 with collinear 45°
        // fan-in/out.
        let (p_pts, n_pts) = plan_diff_pair_polylines(
            &center,
            None,
            geom_half_025,
            Some((
                PointMm {
                    x_mm: 0.0,
                    y_mm: 1.0,
                },
                PointMm {
                    x_mm: 0.0,
                    y_mm: -1.0,
                },
            )),
            Some((
                PointMm {
                    x_mm: 12.0,
                    y_mm: 1.0,
                },
                PointMm {
                    x_mm: 12.0,
                    y_mm: -1.0,
                },
            )),
        )
        .expect("uncrossed diff pair");
        assert_eq!(
            p_pts,
            vec![(0.0, 1.0), (0.75, 0.25), (11.25, 0.25), (12.0, 1.0)]
        );
        assert_eq!(
            n_pts,
            vec![(0.0, -1.0), (0.75, -0.25), (11.25, -0.25), (12.0, -1.0)]
        );
        assert_octilinear_and_obtuse(&p_pts);
        assert_octilinear_and_obtuse(&n_pts);

        // Tighter X breakout than Y spread (ady > adx): axis-first dogleg
        // avoids a 90° corner at the coupled entry point.
        let (tight_p, tight_n) = plan_diff_pair_polylines(
            &[(2.0, 0.0), (10.0, 0.0)],
            None,
            geom_half_025,
            Some((
                PointMm {
                    x_mm: 1.0,
                    y_mm: 2.0,
                },
                PointMm {
                    x_mm: 1.0,
                    y_mm: -2.0,
                },
            )),
            None,
        )
        .expect("tight octilinear fan-in");
        assert_eq!(
            tight_p,
            vec![(1.0, 2.0), (1.0, 1.25), (2.0, 0.25), (10.0, 0.25)]
        );
        assert_eq!(
            tight_n,
            vec![(1.0, -2.0), (1.0, -1.25), (2.0, -0.25), (10.0, -0.25)]
        );
        assert_octilinear_and_obtuse(&tight_p);
        assert_octilinear_and_obtuse(&tight_n);

        // Laterally shifted pads where both axis-first segments would overlap
        // on x=0 must pick a non-shorting octilinear candidate pair.
        let (shift_p, shift_n) = plan_diff_pair_polylines(
            &[(1.0, 1.75), (10.0, 1.75)],
            None,
            geom_half_025,
            Some((
                PointMm {
                    x_mm: 0.0,
                    y_mm: 0.25,
                },
                PointMm {
                    x_mm: 0.0,
                    y_mm: -0.25,
                },
            )),
            None,
        )
        .expect("laterally shifted non-overlapping fan-in");
        assert!(polylines_min_distance(&shift_p, &shift_n) > geom_half_025.width_mm);

        // Swapped polarity at the far end must fail closed rather than shorting
        // P and N on the same copper layer.
        let err = plan_diff_pair_polylines(
            &center,
            None,
            geom_half_025,
            Some((
                PointMm {
                    x_mm: 0.0,
                    y_mm: 1.0,
                },
                PointMm {
                    x_mm: 0.0,
                    y_mm: -1.0,
                },
            )),
            Some((
                PointMm {
                    x_mm: 12.0,
                    y_mm: -1.0,
                },
                PointMm {
                    x_mm: 12.0,
                    y_mm: 1.0,
                },
            )),
        )
        .expect_err("crossing fan-out must be rejected");
        assert!(err.to_string().contains("cross"));
    }

    #[test]
    fn plan_diff_pair_avoids_copper_shorts_and_fails_closed_when_breakout_cannot_clear() {
        // Parallel 45° fan-in from same-side-offset pads (0.40 mm vertical
        // pitch) narrows perpendicularly to 0.40 / sqrt(2) = 0.2828 mm, which
        // shorts 0.30 mm wide traces (-0.0172 mm edge clearance). The planner
        // must stagger one dogleg to preserve the full 0.10 mm gap.
        let tight_geom = DiffPairGeometry {
            width_mm: 0.30,
            gap_mm: 0.10,
        };
        let (p_pts, n_pts) = plan_diff_pair_polylines(
            &[(22.0, 20.0), (30.0, 20.0)],
            None,
            tight_geom,
            Some((
                PointMm {
                    x_mm: 20.0,
                    y_mm: 20.7,
                },
                PointMm {
                    x_mm: 20.0,
                    y_mm: 20.3,
                },
            )),
            None,
        )
        .expect("staggered dogleg avoids copper short");
        assert_eq!(
            p_pts,
            vec![(20.0, 20.7), (21.5, 20.7), (22.0, 20.2), (30.0, 20.2)]
        );
        assert_eq!(n_pts, vec![(20.0, 20.3), (20.5, 19.8), (30.0, 19.8)]);
        assert_octilinear_and_obtuse(&p_pts);
        assert_octilinear_and_obtuse(&n_pts);
        assert!(
            polylines_min_distance(&p_pts, &n_pts) >= tight_geom.pitch() - 1e-6,
            "expected full coupled pitch clearance"
        );

        // Even when narrower traces (0.25 mm width, 0.15 mm gap) would not
        // strictly short along parallel 45° diagonals (0.0328 mm edge gap),
        // clearance-first scoring still chooses the staggered pair with full
        // 0.15 mm clearance.
        let gap_geom = DiffPairGeometry {
            width_mm: 0.25,
            gap_mm: 0.15,
        };
        let (gp_pts, gn_pts) = plan_diff_pair_polylines(
            &[(22.0, 20.0), (30.0, 20.0)],
            None,
            gap_geom,
            Some((
                PointMm {
                    x_mm: 20.0,
                    y_mm: 20.7,
                },
                PointMm {
                    x_mm: 20.0,
                    y_mm: 20.3,
                },
            )),
            None,
        )
        .expect("staggered dogleg preserves requested gap_mm");
        assert!(polylines_min_distance(&gp_pts, &gn_pts) >= gap_geom.pitch() - 1e-6);

        // When pads leave no room to stagger (exact 45° breakout, dx = 0.5,
        // dy = -0.5), the only candidate pair shorts 0.30 mm copper and must
        // fail closed instead of emitting shorted tracks.
        let short_err = plan_diff_pair_polylines(
            &[(22.0, 20.0), (30.0, 20.0)],
            None,
            tight_geom,
            Some((
                PointMm {
                    x_mm: 21.5,
                    y_mm: 20.7,
                },
                PointMm {
                    x_mm: 21.5,
                    y_mm: 20.3,
                },
            )),
            None,
        )
        .expect_err("unavoidable copper short must fail closed");
        assert!(
            short_err.to_string().contains("short"),
            "unexpected error: {short_err}"
        );
    }

    #[test]
    fn plan_diff_pair_miters_right_angle_centerline_into_parallel_135_degree_tracks() {
        let center = [(0.0, 0.0), (10.0, 0.0), (10.0, 10.0)];
        let geom_025 = DiffPairGeometry {
            width_mm: 0.25,
            gap_mm: 0.25,
        };
        let geom_0225 = DiffPairGeometry {
            width_mm: 0.25,
            gap_mm: 0.20,
        };
        let (p_pts, n_pts) = plan_diff_pair_polylines(&center, Some(2.0), geom_025, None, None)
            .expect("mitered diff pair");
        assert_eq!(p_pts.len(), 4);
        assert_eq!(n_pts.len(), 4);
        for trace in [&p_pts, &n_pts] {
            for &[a, b, c] in trace.array_windows() {
                let v1 = (a.0 - b.0, a.1 - b.1);
                let v2 = (c.0 - b.0, c.1 - b.1);
                let dot = (v1.0 * v2.0 + v1.1 * v2.1) / (v1.0.hypot(v1.1) * v2.0.hypot(v2.1));
                let deg = dot.clamp(-1.0, 1.0).acos().to_degrees();
                assert!(
                    (deg - 135.0).abs() < 0.1,
                    "expected 135-degree mitered bend, got {deg}°"
                );
            }
        }
        assert!(plan_diff_pair_polylines(&center, Some(-0.5), geom_025, None, None).is_err());
        // A miter too small for the pair's half-pitch would invert the inner
        // diagonal and must fail closed.
        assert!(plan_diff_pair_polylines(&center, Some(0.1), geom_0225, None, None).is_err());
        // A tight U-turn whose mitered bridge collapses under inward offset
        // must also fail closed.
        let tight_u = [(0.0, 0.0), (5.0, 0.0), (5.0, 0.6), (0.0, 0.6)];
        assert!(plan_diff_pair_polylines(&tight_u, Some(2.0), geom_0225, None, None).is_err());
        // A small mitered Z-jog merges its collinear 45-degree diagonal cleanly
        // into 3 segments per trace without false inversion failure.
        let small_z = [(0.0, 0.0), (5.0, 0.0), (5.0, 0.12), (10.0, 0.12)];
        let (z_p, z_n) = plan_diff_pair_polylines(&small_z, Some(1.0), geom_0225, None, None)
            .expect("small mitered z-jog diff pair");
        assert_eq!(z_p.len(), 4);
        assert_eq!(z_n.len(), 4);
    }
}
