//! 2D planar geometry helpers for PCB routing, keepout, and stackup audits.

use std::f64::consts::TAU;

use kicad_ipc_client::geometry;
use kicad_ipc_proto as proto;
use proto::kiapi::{
    board::types::Arc as BoardArc,
    common::types::{ArcStartMidEnd, PolyLine, PolygonWithHoles, poly_line_node},
};

pub(super) type Point = (f64, f64);

/// Decoded geometry of a PCB copper arc track.
pub(super) enum ArcGeometry {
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

/// A closed 2D polygon in millimetres, with optional interior cutout holes.
pub(super) struct PlanarPolygon {
    outline: Vec<Point>,
    holes: Vec<Vec<Point>>,
    min: Point,
    max: Point,
}

impl PlanarPolygon {
    fn new(outline: Vec<Point>, holes: Vec<Vec<Point>>) -> Self {
        let mut min = (f64::INFINITY, f64::INFINITY);
        let mut max = (f64::NEG_INFINITY, f64::NEG_INFINITY);
        for &(x, y) in &outline {
            min = (min.0.min(x), min.1.min(y));
            max = (max.0.max(x), max.1.max(y));
        }
        Self {
            outline,
            holes,
            min,
            max,
        }
    }

    fn outside(&self, a: Point, b: Point, margin: f64) -> bool {
        a.0.max(b.0) + margin < self.min.0
            || a.0.min(b.0) - margin > self.max.0
            || a.1.max(b.1) + margin < self.min.1
            || a.1.min(b.1) - margin > self.max.1
    }

    /// Returns whether `(px, py)` lies inside `outline` and outside every hole.
    pub(super) fn contains_point(&self, px: f64, py: f64) -> bool {
        !self.outside((px, py), (px, py), 1e-7)
            && point_in_ring(px, py, &self.outline)
            && !self.holes.iter().any(|hole| point_in_ring(px, py, hole))
    }

    fn edges(&self) -> impl Iterator<Item = (Point, Point)> + '_ {
        std::iter::once(&self.outline)
            .chain(&self.holes)
            .flat_map(|ring| ring_edges(ring))
    }

    pub(super) fn collect_edge_crossings(&self, a: Point, b: Point, out: &mut Vec<f64>) {
        if self.outside(a, b, 0.0) {
            return;
        }
        out.extend(
            self.edges()
                .filter_map(|(c, d)| segment_crossing_t(a, b, c, d)),
        );
    }
}

fn ring_edges(ring: &[Point]) -> impl Iterator<Item = (Point, Point)> + '_ {
    ring.iter()
        .copied()
        .zip(ring.iter().copied().cycle().skip(1))
}

/// Decodes a KiCad `PolygonWithHoles` into a [`PlanarPolygon`] in millimetres.
pub(super) fn polygon_with_holes_to_planar(poly: &PolygonWithHoles) -> Option<PlanarPolygon> {
    let outline = poly.outline.as_ref().map(polyline_to_ring)?;
    if outline.len() < 3 {
        return None;
    }
    let holes = poly
        .holes
        .iter()
        .map(polyline_to_ring)
        .filter(|ring| ring.len() >= 3)
        .collect();
    Some(PlanarPolygon::new(outline, holes))
}

/// Converts a KiCad [`PolyLine`] (including arc nodes) into a ring of 2D points
/// in millimetres.
fn polyline_to_ring(poly: &PolyLine) -> Vec<Point> {
    let mut pts = Vec::with_capacity(poly.nodes.len());
    for node in &poly.nodes {
        match node.geometry {
            Some(poly_line_node::Geometry::Point(pt)) => {
                push_distinct(
                    &mut pts,
                    (geometry::nm_to_mm(pt.x_nm), geometry::nm_to_mm(pt.y_nm)),
                );
            }
            Some(poly_line_node::Geometry::Arc(arc)) => {
                sample_arc_node(&arc, &mut pts);
            }
            None => {}
        }
    }
    if pts.len() >= 2
        && let (Some(&first), Some(&last)) = (pts.first(), pts.last())
        && (first.0 - last.0).hypot(first.1 - last.1) < 0.5e-6
    {
        pts.pop();
    }
    pts
}

fn push_distinct(pts: &mut Vec<(f64, f64)>, pt: (f64, f64)) {
    if pts
        .last()
        .is_none_or(|&prev| (prev.0 - pt.0).hypot(prev.1 - pt.1) >= 0.5e-6)
    {
        pts.push(pt);
    }
}

fn sample_arc_node(arc: &ArcStartMidEnd, out: &mut Vec<(f64, f64)>) {
    let (Some(start), Some(mid), Some(end)) = (arc.start, arc.mid, arc.end) else {
        return;
    };
    let board_arc = BoardArc {
        start: Some(start),
        mid: Some(mid),
        end: Some(end),
        ..Default::default()
    };
    if let Some(geom) = arc_geometry(&board_arc) {
        for pt in sample_arc_points(&geom) {
            push_distinct(out, pt);
        }
    }
}

/// Samples an [`ArcGeometry`] into an ordered polyline of `(x_mm, y_mm)`
/// points.
pub(super) fn sample_arc_points(geom: &ArcGeometry) -> Vec<Point> {
    match *geom {
        ArcGeometry::Segment { start, end } => vec![start, end],
        ArcGeometry::Circular {
            cx,
            cy,
            radius,
            start,
            end,
            winding,
            full_circle,
        } => {
            let theta_a = (start.1 - cy).atan2(start.0 - cx);
            let sweep = if full_circle {
                TAU
            } else {
                let theta_c = (end.1 - cy).atan2(end.0 - cx);
                if winding > 0.0 {
                    (theta_c - theta_a).rem_euclid(TAU)
                } else {
                    (theta_a - theta_c).rem_euclid(TAU)
                }
            };
            // Sagitta <= radius * (sweep / n)^2 / 8. Bound the chord error
            // to 0.1 µm on board-scale curves and cap pathological IPC inputs.
            const MAX_ERROR_MM: f64 = 0.0001;
            let n = (sweep * (radius / (8.0 * MAX_ERROR_MM)).sqrt())
                .ceil()
                .clamp(4.0, 16384.0) as usize;
            let mut pts = Vec::with_capacity(n + 1);
            for i in 0..=n {
                let frac = i as f64 / n as f64;
                let theta = theta_a + winding * sweep * frac;
                pts.push((cx + radius * theta.cos(), cy + radius * theta.sin()));
            }
            if !full_circle {
                if let Some(first) = pts.first_mut() {
                    *first = start;
                }
                if let Some(last) = pts.last_mut() {
                    *last = end;
                }
            }
            pts
        }
    }
}

/// Decodes a KiCad [`BoardArc`] into circular or degenerate-segment geometry.
pub(super) fn arc_geometry(arc: &BoardArc) -> Option<ArcGeometry> {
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

/// Outward unit tangent vectors at the start and end of an [`ArcGeometry`].
pub(super) fn arc_endpoint_tangents(geom: &ArcGeometry) -> Option<((f64, f64), (f64, f64))> {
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

/// Minimum Euclidean distance from `(px, py)` to an [`ArcGeometry`].
pub(super) fn point_to_arc_distance(px: f64, py: f64, geom: &ArcGeometry) -> f64 {
    match *geom {
        ArcGeometry::Segment { start, end } => point_to_segment_distance((px, py), start, end),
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

/// Minimum Euclidean distance from `(px, py)` to the closed line segment
/// `(x1, y1) -> (x2, y2)`.
pub(super) fn point_to_segment_distance((px, py): Point, (x1, y1): Point, (x2, y2): Point) -> f64 {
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

/// Minimum Euclidean distance between two closed line segments `a1->a2` and
/// `b1->b2`.
pub(super) fn segment_to_segment_distance(a: Point, b: Point, c: Point, d: Point) -> f64 {
    if segment_crossing_t(a, b, c, d).is_some() {
        return 0.0;
    }
    point_to_segment_distance(a, c, d)
        .min(point_to_segment_distance(b, c, d))
        .min(point_to_segment_distance(c, a, b))
        .min(point_to_segment_distance(d, a, b))
}

/// Ray-casting point-in-polygon test (inclusive of boundary edges).
fn point_in_ring(px: f64, py: f64, ring: &[(f64, f64)]) -> bool {
    if ring.len() < 3 {
        return false;
    }
    let mut inside = false;
    for (p1, p2) in ring_edges(ring) {
        if py < p1.1.min(p2.1) - 1e-7 || py > p1.1.max(p2.1) + 1e-7 {
            continue;
        }
        if point_to_segment_distance((px, py), p1, p2) <= 1e-7 {
            return true;
        }
        let crosses_y = (p1.1 > py) != (p2.1 > py);
        if crosses_y {
            let x_int = p1.0 + (py - p1.1) * (p2.0 - p1.0) / (p2.1 - p1.1);
            if px < x_int {
                inside = !inside;
            }
        }
    }
    inside
}

fn segment_crossing_t(a1: Point, a2: Point, b1: Point, b2: Point) -> Option<f64> {
    let rx = a2.0 - a1.0;
    let ry = a2.1 - a1.1;
    let sx = b2.0 - b1.0;
    let sy = b2.1 - b1.1;
    let denom = rx * sy - ry * sx;
    if denom == 0.0 {
        return None;
    }
    let qpx = b1.0 - a1.0;
    let qpy = b1.1 - a1.1;
    let t = (qpx * sy - qpy * sx) / denom;
    let u = (qpx * ry - qpy * rx) / denom;
    if (-1e-9..=1.0 + 1e-9).contains(&t) && (-1e-9..=1.0 + 1e-9).contains(&u) {
        Some(t.clamp(0.0, 1.0))
    } else {
        None
    }
}
