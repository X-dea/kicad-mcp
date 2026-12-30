//! Polyline offsetting, 45-degree corner chamfering, and segment intersection
//! helpers for PCB track and differential-pair routing.

use anyhow::{Context, Result, bail, ensure};
use kicad_ipc_client::geometry::{self, round_mm, vector2_mm};
use kicad_ipc_proto as proto;
use proto::kiapi::common::types::Vector2;

/// Offsets a 2D polyline laterally by `offset_mm`, mitering sharp bends by
/// intersecting adjacent offset lines.
///
/// Rejects fewer than 2 waypoints, non-finite coordinates, foldbacks, or
/// offsets that collapse/invert a segment.
pub(super) fn offset_polyline(points: &[(f64, f64)], offset_mm: f64) -> Result<Vec<(f64, f64)>> {
    ensure!(points.len() >= 2, "polyline requires at least 2 waypoints");
    for &(x, y) in points {
        let _ = vector2_mm(x, y)?;
    }
    let _ = geometry::mm_to_nm(offset_mm)?;

    #[derive(Clone, Copy)]
    struct ShiftedSeg {
        start: (f64, f64),
        delta: (f64, f64),
        unit: (f64, f64),
    }

    let mut shifted: Vec<ShiftedSeg> = Vec::with_capacity(points.len());
    for &[(x1, y1), (x2, y2)] in points.array_windows() {
        let dx = x2 - x1;
        let dy = y2 - y1;
        let length = dx.hypot(dy);
        ensure!(
            length.is_finite() && length >= 1e-9,
            "polyline waypoints must not contain duplicate consecutive points"
        );
        let ux = dx / length;
        let uy = dy / length;
        if let Some(prev) = shifted.last_mut() {
            let sin_theta = prev.unit.0 * uy - prev.unit.1 * ux;
            let cos_theta = prev.unit.0 * ux + prev.unit.1 * uy;
            if sin_theta.abs() < 1e-9 {
                ensure!(
                    cos_theta >= 0.0,
                    "polyline contains a 180-degree foldback reversal"
                );
                prev.delta.0 += dx;
                prev.delta.1 += dy;
                let merged_len = prev.delta.0.hypot(prev.delta.1);
                prev.unit = (prev.delta.0 / merged_len, prev.delta.1 / merged_len);
                continue;
            }
        }
        let nx = -uy;
        let ny = ux;
        shifted.push(ShiftedSeg {
            start: (x1 + nx * offset_mm, y1 + ny * offset_mm),
            delta: (dx, dy),
            unit: (ux, uy),
        });
    }

    let first = shifted
        .first()
        .context("polyline requires at least one segment")?;
    let mut out = Vec::with_capacity(points.len());
    let mut push_checked = |pt: (f64, f64)| -> Result<usize> {
        let rounded = (round_mm(pt.0), round_mm(pt.1));
        let _ = vector2_mm(rounded.0, rounded.1)?;
        let idx = out.len();
        out.push(rounded);
        Ok(idx)
    };
    let mut seg_spans = Vec::with_capacity(shifted.len());
    let mut seg_start_idx = push_checked(first.start)?;

    let miter_limit = offset_mm.abs() * 4.0;
    for &[s1, s2] in shifted.array_windows() {
        let (p1x, p1y) = s1.start;
        let (d1x, d1y) = s1.delta;
        let (u1x, u1y) = s1.unit;
        let (p2x, p2y) = s2.start;
        let (u2x, u2y) = s2.unit;
        let sin_theta = u1x * u2y - u1y * u2x;
        let cos_theta = u1x * u2x + u1y * u2y;
        if sin_theta.abs() < 1e-9 {
            ensure!(
                cos_theta >= 0.0,
                "polyline contains a 180-degree foldback reversal"
            );
            let corner_idx = push_checked((p2x, p2y))?;
            seg_spans.push((seg_start_idx, corner_idx));
            seg_start_idx = corner_idx;
        } else {
            let t = ((p2x - p1x) * u2y - (p2y - p1y) * u2x) / sin_theta;
            let ix = p1x + t * u1x;
            let iy = p1y + t * u1y;
            let seg1_end_x = p1x + d1x;
            let seg1_end_y = p1y + d1y;
            let miter_dist = (ix - seg1_end_x).hypot(iy - seg1_end_y);
            ensure!(
                miter_dist.is_finite(),
                "polyline offset produced a non-finite corner intersection"
            );
            let is_outer = sin_theta * offset_mm < 0.0;
            if is_outer && miter_dist > miter_limit {
                // Bevel extreme outer acute spikes instead of shooting far
                // off-board.
                let end1_idx = push_checked((seg1_end_x, seg1_end_y))?;
                seg_spans.push((seg_start_idx, end1_idx));
                seg_start_idx = push_checked((p2x, p2y))?;
            } else {
                let corner_idx = push_checked((ix, iy))?;
                seg_spans.push((seg_start_idx, corner_idx));
                seg_start_idx = corner_idx;
            }
        }
    }

    if let Some(last) = shifted.last() {
        let end_idx = push_checked((last.start.0 + last.delta.0, last.start.1 + last.delta.1))?;
        seg_spans.push((seg_start_idx, end_idx));
    }

    for (&(start_idx, end_idx), seg) in seg_spans.iter().zip(shifted.iter()) {
        if let (Some(&q1), Some(&q2)) = (out.get(start_idx), out.get(end_idx)) {
            let proj = (q2.0 - q1.0) * seg.unit.0 + (q2.1 - q1.1) * seg.unit.1;
            if proj <= 1e-6 {
                bail!("offset_mm ({offset_mm} mm) collapses or inverts a polyline segment");
            }
        }
    }
    Ok(out)
}

/// Inserts 45-degree-style bevel miters at polyline bends sharper than 135°.
///
/// Cuts each qualifying interior corner back along both adjacent segments by up
/// to `miter_mm`, clamping cutbacks so adjacent corners never invert short
/// segments. When `miter_mm == 0.0`, validates and returns rounded waypoints.
pub(super) fn miter_polyline(points: &[(f64, f64)], miter_mm: f64) -> Result<Vec<(f64, f64)>> {
    ensure!(points.len() >= 2, "polyline requires at least 2 waypoints");
    ensure!(
        miter_mm.is_finite() && miter_mm >= 0.0,
        "miter_mm must be finite and non-negative, got {miter_mm}"
    );

    let mut nm_points = Vec::with_capacity(points.len());
    for &(x, y) in points {
        nm_points.push(vector2_mm(x, y)?);
    }

    #[derive(Clone, Copy)]
    struct Seg {
        len: f64,
        ux: f64,
        uy: f64,
    }

    let mut segs = Vec::with_capacity(points.len().saturating_sub(1));
    for (&[(x1, y1), (x2, y2)], &[n1, n2]) in points.array_windows().zip(nm_points.array_windows())
    {
        let dx = x2 - x1;
        let dy = y2 - y1;
        let len = dx.hypot(dy);
        ensure!(
            n1 != n2 && len.is_finite() && len >= 1e-9,
            "polyline waypoints must not contain duplicate consecutive points"
        );
        segs.push(Seg {
            len,
            ux: dx / len,
            uy: dy / len,
        });
    }

    let mut wants_miter = vec![false; points.len()];
    let mut turn_sign = vec![0.0_f64; points.len()];
    for (idx, &[prev, next]) in segs.array_windows().enumerate() {
        let dot = (-prev.ux * next.ux + -prev.uy * next.uy).clamp(-1.0, 1.0);
        let angle_deg = dot.acos().to_degrees();
        ensure!(
            angle_deg >= 1e-4,
            "polyline contains a 180-degree foldback reversal"
        );
        let vertex_idx = idx.saturating_add(1);
        if miter_mm > 0.0
            && angle_deg < 134.5
            && let Some(slot) = wants_miter.get_mut(vertex_idx)
        {
            *slot = true;
            if let Some(sign_slot) = turn_sign.get_mut(vertex_idx) {
                *sign_slot = prev.ux * next.uy - prev.uy * next.ux;
            }
        }
    }

    let mut out: Vec<(f64, f64)> = Vec::with_capacity(points.len().saturating_mul(2));
    let mut last_nm: Option<Vector2> = None;
    let mut push_unique = |pt: (f64, f64)| -> Result<()> {
        let rounded = (round_mm(pt.0), round_mm(pt.1));
        let nm = vector2_mm(rounded.0, rounded.1)?;
        if last_nm != Some(nm) {
            last_nm = Some(nm);
            out.push(rounded);
        }
        Ok(())
    };

    for (idx, &(px, py)) in points.iter().enumerate() {
        let miter_here = wants_miter.get(idx).copied().unwrap_or(false);
        if !miter_here {
            push_unique((px, py))?;
            continue;
        }
        let Some(&prev) = idx.checked_sub(1).and_then(|k| segs.get(k)) else {
            push_unique((px, py))?;
            continue;
        };
        let Some(&next) = segs.get(idx) else {
            push_unique((px, py))?;
            continue;
        };
        let here_sign = turn_sign.get(idx).copied().unwrap_or(0.0);
        let prev_also = idx
            .checked_sub(1)
            .and_then(|k| wants_miter.get(k).copied())
            .unwrap_or(false);
        let next_also = wants_miter
            .get(idx.saturating_add(1))
            .copied()
            .unwrap_or(false);
        // Cap cutbacks on segments meeting another interior vertex so a miter
        // never lands on an adjacent unmitered bend (e.g. a 135-degree turn)
        // and collapses it into a 90-degree corner. Reserve a small straight
        // bridge on U-turns (same turn direction) so two 45-degree miters do
        // not collapse into a 90-degree corner.
        let prev_is_interior = idx > 1;
        let next_is_interior = idx.saturating_add(2) < points.len();
        let prev_same_side = prev_also
            && idx
                .checked_sub(1)
                .and_then(|k| turn_sign.get(k).copied())
                .is_some_and(|s| s * here_sign > 0.0);
        let next_same_side = next_also
            && turn_sign
                .get(idx.saturating_add(1))
                .copied()
                .is_some_and(|s| s * here_sign > 0.0);
        let prev_budget = if prev_same_side {
            prev.len * 0.45
        } else if prev_also || prev_is_interior {
            prev.len * 0.5
        } else {
            prev.len
        };
        let next_budget = if next_same_side {
            next.len * 0.45
        } else if next_also || next_is_interior {
            next.len * 0.5
        } else {
            next.len
        };
        let cut = miter_mm.min(prev_budget).min(next_budget);
        if cut <= 1e-6 {
            push_unique((px, py))?;
            continue;
        }
        push_unique((px - prev.ux * cut, py - prev.uy * cut))?;
        push_unique((px + next.ux * cut, py + next.uy * cut))?;
    }

    ensure!(
        out.len() >= 2,
        "mitered polyline collapsed to fewer than 2 distinct points"
    );
    Ok(out)
}

/// Returns whether two closed line segments in millimetres cross, overlap, or
/// touch.
pub(super) fn segments_intersect(
    a1: (f64, f64),
    a2: (f64, f64),
    b1: (f64, f64),
    b2: (f64, f64),
) -> bool {
    const EPS: f64 = 1e-9;
    let orient = |p: (f64, f64), q: (f64, f64), r: (f64, f64)| {
        (q.0 - p.0) * (r.1 - p.1) - (q.1 - p.1) * (r.0 - p.0)
    };
    let on_seg = |p: (f64, f64), q: (f64, f64), r: (f64, f64)| {
        r.0 >= p.0.min(q.0) - EPS
            && r.0 <= p.0.max(q.0) + EPS
            && r.1 >= p.1.min(q.1) - EPS
            && r.1 <= p.1.max(q.1) + EPS
    };
    let o1 = orient(a1, a2, b1);
    let o2 = orient(a1, a2, b2);
    let o3 = orient(b1, b2, a1);
    let o4 = orient(b1, b2, a2);
    if o1 * o2 < -EPS && o3 * o4 < -EPS {
        return true;
    }
    (o1.abs() <= EPS && on_seg(a1, a2, b1))
        || (o2.abs() <= EPS && on_seg(a1, a2, b2))
        || (o3.abs() <= EPS && on_seg(b1, b2, a1))
        || (o4.abs() <= EPS && on_seg(b1, b2, a2))
}

/// Returns the minimum Euclidean distance in millimetres between two closed
/// line segments `a1->a2` and `b1->b2`.
pub(super) fn segment_distance(
    a1: (f64, f64),
    a2: (f64, f64),
    b1: (f64, f64),
    b2: (f64, f64),
) -> f64 {
    if segments_intersect(a1, a2, b1, b2) {
        return 0.0;
    }
    point_to_segment_distance(a1, b1, b2)
        .min(point_to_segment_distance(a2, b1, b2))
        .min(point_to_segment_distance(b1, a1, a2))
        .min(point_to_segment_distance(b2, a1, a2))
}

fn point_to_segment_distance(p: (f64, f64), a: (f64, f64), b: (f64, f64)) -> f64 {
    let dx = b.0 - a.0;
    let dy = b.1 - a.1;
    let len_sq = dx * dx + dy * dy;
    if len_sq <= 1e-18 {
        return (p.0 - a.0).hypot(p.1 - a.1);
    }
    let t = (((p.0 - a.0) * dx + (p.1 - a.1) * dy) / len_sq).clamp(0.0, 1.0);
    let proj_x = a.0 + t * dx;
    let proj_y = a.1 + t * dy;
    (p.0 - proj_x).hypot(p.1 - proj_y)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn offset_polyline_miters_bends_and_rejects_duplicate_and_foldback_points() {
        let pts = [(0.0, 0.0), (10.0, 0.0), (10.0, 10.0)];
        let left = offset_polyline(&pts, 1.0).expect("offset polyline");
        assert_eq!(left, vec![(0.0, 1.0), (9.0, 1.0), (9.0, 10.0)]);

        assert!(offset_polyline(&[(1.0, 1.0), (1.0, 1.0)], 0.5).is_err());
        assert!(offset_polyline(&[(1.0, 1.0)], 0.5).is_err());
        assert!(offset_polyline(&[(0.0, 0.0), (10.0, 0.0), (0.0, 0.0)], 1.0).is_err());
        assert!(
            offset_polyline(&[(0.0, 0.0), (10.0, 0.0)], 1.0e20)
                .expect_err("oversized offset")
                .to_string()
                .contains("overflows")
        );
        assert!(
            offset_polyline(&[(0.0, 8.99e9), (10.0, 8.99e9)], 2.0e7)
                .expect_err("offset pushing valid coordinates past nanometre limit")
                .to_string()
                .contains("overflows")
        );

        let tiny_miter = miter_polyline(&[(0.0, 0.0), (10.0, 0.0), (10.0, 10.0)], 0.1)
            .expect("small miter polyline");
        assert!(
            offset_polyline(&tiny_miter, 0.225)
                .expect_err("inward offset inverting short miter must fail closed")
                .to_string()
                .contains("collapses or inverts")
        );

        let small_z = miter_polyline(&[(0.0, 0.0), (5.0, 0.0), (5.0, 0.12), (10.0, 0.12)], 1.0)
            .expect("small mitered z-jog");
        assert_eq!(
            offset_polyline(&small_z, -0.225)
                .expect("small z-jog left offset")
                .len(),
            4
        );
        assert_eq!(
            offset_polyline(&small_z, 0.225)
                .expect("small z-jog right offset")
                .len(),
            4
        );

        let short_hairpin = [(0.0, 0.0), (2.0, 0.0), (0.0, 0.2)];
        assert!(
            offset_polyline(&short_hairpin, 0.25)
                .expect_err("short inner acute hairpin must fail closed")
                .to_string()
                .contains("collapses or inverts")
        );
        let long_hairpin = [(0.0, 0.0), (10.0, 0.0), (0.0, 1.0)];
        let inner_long = offset_polyline(&long_hairpin, 0.25).expect("long inner acute hairpin");
        assert_eq!(inner_long.len(), 3);
        assert!(inner_long[1].0 > 0.0 && inner_long[1].0 < 10.0);
    }

    #[test]
    fn miter_polyline_chamfers_right_angles_clamps_short_segments_and_preserves_135_bends() {
        let bent = miter_polyline(&[(0.0, 0.0), (10.0, 0.0), (10.0, 10.0)], 1.5).expect("miter");
        assert_eq!(
            bent,
            vec![(0.0, 0.0), (8.5, 0.0), (10.0, 1.5), (10.0, 10.0)]
        );

        let z_jog = miter_polyline(&[(0.0, 0.0), (5.0, 0.0), (5.0, 1.0), (10.0, 1.0)], 2.0)
            .expect("clamped z-jog");
        assert_eq!(
            z_jog,
            vec![(0.0, 0.0), (4.5, 0.0), (5.0, 0.5), (5.5, 1.0), (10.0, 1.0)]
        );

        let u_turn = miter_polyline(&[(0.0, 0.0), (5.0, 0.0), (5.0, 1.0), (0.0, 1.0)], 2.0)
            .expect("clamped u-turn");
        assert_eq!(
            u_turn,
            vec![
                (0.0, 0.0),
                (4.55, 0.0),
                (5.0, 0.45),
                (5.0, 0.55),
                (4.55, 1.0),
                (0.0, 1.0),
            ]
        );

        let adjacent_135_prev =
            miter_polyline(&[(0.0, 0.0), (5.0, 0.0), (6.0, 1.0), (5.0, 2.0)], 2.0)
                .expect("miter adjacent to preceding 135-degree vertex");
        assert_eq!(
            adjacent_135_prev,
            vec![(0.0, 0.0), (5.0, 0.0), (5.5, 0.5), (5.5, 1.5), (5.0, 2.0)]
        );

        let adjacent_135_next =
            miter_polyline(&[(5.0, 2.0), (6.0, 1.0), (5.0, 0.0), (0.0, 0.0)], 2.0)
                .expect("miter adjacent to following 135-degree vertex");
        assert_eq!(
            adjacent_135_next,
            vec![(5.0, 2.0), (5.5, 1.5), (5.5, 0.5), (5.0, 0.0), (0.0, 0.0)]
        );

        let already_mitered = vec![(0.0, 0.0), (8.0, 0.0), (10.0, 2.0), (10.0, 10.0)];
        assert_eq!(
            miter_polyline(&already_mitered, 1.0).expect("preserve 135"),
            already_mitered
        );
        assert_eq!(
            miter_polyline(&[(0.0, 0.0), (5.0, 0.0), (5.0, 5.0)], 0.0).expect("zero miter"),
            vec![(0.0, 0.0), (5.0, 0.0), (5.0, 5.0)]
        );

        assert!(miter_polyline(&[(0.0, 0.0), (5.0, 0.0), (0.0, 0.0)], 1.0).is_err());
        assert!(miter_polyline(&[(0.0, 0.0), (0.0, 0.0)], 1.0).is_err());
        assert!(miter_polyline(&[(0.0, 0.0), (5.0, 0.0)], -0.5).is_err());
    }

    #[test]
    fn segments_intersect_detects_proper_cross_collinear_overlap_and_touching() {
        assert!(segments_intersect(
            (0.0, 0.0),
            (2.0, 2.0),
            (0.0, 2.0),
            (2.0, 0.0)
        ));
        assert!(segments_intersect(
            (0.0, 0.0),
            (0.0, 2.0),
            (0.0, 2.0),
            (0.0, 0.0)
        ));
        assert!(segments_intersect(
            (0.0, 0.0),
            (2.0, 0.0),
            (2.0, 0.0),
            (2.0, 2.0)
        ));
        assert!(!segments_intersect(
            (0.0, 0.0),
            (2.0, 0.0),
            (0.0, 1.0),
            (2.0, 1.0)
        ));
    }

    #[test]
    fn segment_distance_measures_zero_for_intersections_and_exact_perpendicular_gaps() {
        assert_eq!(
            segment_distance((0.0, 0.0), (2.0, 2.0), (0.0, 2.0), (2.0, 0.0)),
            0.0
        );
        // Parallel 45° segments shifted vertically by 0.4 mm are separated by
        // 0.4 / sqrt(2) mm perpendicularly.
        let diag_gap = segment_distance((20.0, 20.7), (20.5, 20.2), (20.0, 20.3), (20.5, 19.8));
        assert!((diag_gap - 0.4 / std::f64::consts::SQRT_2).abs() < 1e-9);
        // Endpoint projection onto interior of opposite segment.
        assert!(
            (segment_distance((1.0, 1.0), (1.0, 3.0), (0.0, 0.0), (2.0, 0.0)) - 1.0).abs() < 1e-9
        );
        // Degenerate zero-length segment falls back to point distance.
        assert!(
            (segment_distance((0.0, 0.0), (0.0, 0.0), (3.0, 4.0), (3.0, 4.0)) - 5.0).abs() < 1e-9
        );
    }
}
