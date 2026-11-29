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
    /// Fan-in pad start for positive trace.
    start_p_mm: Option<PointMm>,
    /// Fan-in pad start for negative trace.
    start_n_mm: Option<PointMm>,
    /// Fan-out pad end for positive trace.
    end_p_mm: Option<PointMm>,
    /// Fan-out pad end for negative trace.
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
        let half_pitch = (width_mm + gap_mm) / 2.0;
        let (p_pts, n_pts) = plan_diff_pair_polylines(
            &center,
            req.miter_mm,
            half_pitch,
            req.start_p_mm,
            req.start_n_mm,
            req.end_p_mm,
            req.end_n_mm,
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

type DiffPairRoutes = (Vec<(f64, f64)>, Vec<(f64, f64)>);

fn plan_diff_pair_polylines(
    center: &[(f64, f64)],
    miter_mm: Option<f64>,
    half_pitch: f64,
    start_p: Option<PointMm>,
    start_n: Option<PointMm>,
    end_p: Option<PointMm>,
    end_n: Option<PointMm>,
) -> Result<DiffPairRoutes> {
    let mitered;
    let route_center = if let Some(miter) = miter_mm {
        mitered = polyline::miter_polyline(center, miter)?;
        mitered.as_slice()
    } else {
        center
    };
    let left_pts = polyline::offset_polyline(route_center, -half_pitch)?;
    let right_pts = polyline::offset_polyline(route_center, half_pitch)?;

    // Pick the side assignment that minimizes total fan-in/fan-out distance
    // so P and N traces never cross each other on entry/exit.
    let dist = |a: (f64, f64), b: (f64, f64)| (a.0 - b.0).hypot(a.1 - b.1);
    let mut cost_normal = 0.0_f64;
    let mut cost_swapped = 0.0_f64;
    if let (Some(sp), Some(sn), Some(&l0), Some(&r0)) =
        (start_p, start_n, left_pts.first(), right_pts.first())
    {
        cost_normal += dist((sp.x_mm, sp.y_mm), l0) + dist((sn.x_mm, sn.y_mm), r0);
        cost_swapped += dist((sp.x_mm, sp.y_mm), r0) + dist((sn.x_mm, sn.y_mm), l0);
    }
    if let (Some(ep), Some(en), Some(&ll), Some(&rl)) =
        (end_p, end_n, left_pts.last(), right_pts.last())
    {
        cost_normal += dist((ep.x_mm, ep.y_mm), ll) + dist((en.x_mm, en.y_mm), rl);
        cost_swapped += dist((ep.x_mm, ep.y_mm), rl) + dist((en.x_mm, en.y_mm), ll);
    }
    let (mut p_pts, mut n_pts) = if cost_swapped < cost_normal {
        (right_pts, left_pts)
    } else {
        (left_pts, right_pts)
    };

    if let (Some(sp), Some(sn), Some(&p0), Some(&n0)) =
        (start_p, start_n, p_pts.first(), n_pts.first())
    {
        ensure!(
            !polyline::segments_intersect((sp.x_mm, sp.y_mm), p0, (sn.x_mm, sn.y_mm), n0),
            "differential pair start fan-in traces would cross on the same layer; swap polarity via vias or reverse waypoints"
        );
    }
    if let (Some(ep), Some(en), Some(&pl), Some(&nl)) = (end_p, end_n, p_pts.last(), n_pts.last()) {
        ensure!(
            !polyline::segments_intersect(pl, (ep.x_mm, ep.y_mm), nl, (en.x_mm, en.y_mm)),
            "differential pair end fan-out traces would cross on the same layer; swap polarity via vias"
        );
    }

    if let Some(sp) = start_p
        && p_pts.first().copied() != Some((sp.x_mm, sp.y_mm))
    {
        p_pts.insert(0, (sp.x_mm, sp.y_mm));
    }
    if let Some(sn) = start_n
        && n_pts.first().copied() != Some((sn.x_mm, sn.y_mm))
    {
        n_pts.insert(0, (sn.x_mm, sn.y_mm));
    }
    if let Some(ep) = end_p
        && p_pts.last().copied() != Some((ep.x_mm, ep.y_mm))
    {
        p_pts.push((ep.x_mm, ep.y_mm));
    }
    if let Some(en) = end_n
        && n_pts.last().copied() != Some((en.x_mm, en.y_mm))
    {
        n_pts.push((en.x_mm, en.y_mm));
    }
    Ok((p_pts, n_pts))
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

    #[test]
    fn plan_diff_pair_chooses_uncrossed_polarity_and_rejects_opposite_end_swap() {
        let center = [(2.0, 0.0), (10.0, 0.0)];
        // Start P is on the +Y side (+1), N on the -Y side (-1); planner
        // should assign P to +0.25 and N to -0.25 without crossing.
        let (p_pts, n_pts) = plan_diff_pair_polylines(
            &center,
            None,
            0.25,
            Some(PointMm {
                x_mm: 0.0,
                y_mm: 1.0,
            }),
            Some(PointMm {
                x_mm: 0.0,
                y_mm: -1.0,
            }),
            Some(PointMm {
                x_mm: 12.0,
                y_mm: 1.0,
            }),
            Some(PointMm {
                x_mm: 12.0,
                y_mm: -1.0,
            }),
        )
        .expect("uncrossed diff pair");
        assert_eq!(p_pts[1], (2.0, 0.25));
        assert_eq!(n_pts[1], (2.0, -0.25));

        // Swapped polarity at the far end must fail closed rather than shorting
        // P and N on the same copper layer.
        let err = plan_diff_pair_polylines(
            &center,
            None,
            0.25,
            Some(PointMm {
                x_mm: 0.0,
                y_mm: 1.0,
            }),
            Some(PointMm {
                x_mm: 0.0,
                y_mm: -1.0,
            }),
            Some(PointMm {
                x_mm: 12.0,
                y_mm: -1.0,
            }),
            Some(PointMm {
                x_mm: 12.0,
                y_mm: 1.0,
            }),
        )
        .expect_err("crossing fan-out must be rejected");
        assert!(err.to_string().contains("cross"));
    }

    #[test]
    fn plan_diff_pair_miters_right_angle_centerline_into_parallel_135_degree_tracks() {
        let center = [(0.0, 0.0), (10.0, 0.0), (10.0, 10.0)];
        let (p_pts, n_pts) =
            plan_diff_pair_polylines(&center, Some(2.0), 0.25, None, None, None, None)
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
        assert!(
            plan_diff_pair_polylines(&center, Some(-0.5), 0.25, None, None, None, None).is_err()
        );
        // A miter too small for the pair's half-pitch would invert the inner
        // diagonal and must fail closed.
        assert!(
            plan_diff_pair_polylines(&center, Some(0.1), 0.225, None, None, None, None).is_err()
        );
        // A tight U-turn whose mitered bridge collapses under inward offset
        // must also fail closed.
        let tight_u = [(0.0, 0.0), (5.0, 0.0), (5.0, 0.6), (0.0, 0.6)];
        assert!(
            plan_diff_pair_polylines(&tight_u, Some(2.0), 0.225, None, None, None, None).is_err()
        );
        // A small mitered Z-jog merges its collinear 45-degree diagonal cleanly
        // into 3 segments per trace without false inversion failure.
        let small_z = [(0.0, 0.0), (5.0, 0.0), (5.0, 0.12), (10.0, 0.12)];
        let (z_p, z_n) =
            plan_diff_pair_polylines(&small_z, Some(1.0), 0.225, None, None, None, None)
                .expect("small mitered z-jog diff pair");
        assert_eq!(z_p.len(), 4);
        assert_eq!(z_n.len(), 4);
    }
}
