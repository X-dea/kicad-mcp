//! Copper pour zones, keepout rule areas, and board outlines on `BL_Edge_Cuts`.

use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use kicad_ipc_client::{DrcTaskOptions, geometry};
use kicad_ipc_proto as proto;
use prost_types::Any;
use proto::kiapi::{
    board::{
        commands::BoardBoundingBoxMode,
        types::{
            BoardGraphicShape, BoardLayer, CopperZoneSettings, IslandRemovalMode, RuleAreaSettings,
            ThermalSpokeSettings, Zone, ZoneBorderSettings, ZoneBorderStyle,
            ZoneConnectionSettings, ZoneConnectionStyle, ZoneFillMode, ZoneType, zone::Settings,
        },
    },
    common::types::{
        DocumentSpecifier, DocumentType, GraphicAttributes, GraphicRectangleAttributes,
        GraphicShape, PolyLine, PolyLineNode, PolySet, PolygonWithHoles, StrokeAttributes, Vector2,
        graphic_shape::Geometry, poly_line_node,
    },
};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};

use super::{parse_copper_layer, resolve_net, summarize_board_outline, summarize_zone};
use crate::{PointMm, Session, session::items_json};

/// Zone-to-pad connection style.
#[derive(Debug, Clone, Copy, Default, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum ZonePadConnection {
    /// Thermal relief spokes (`ZCS_THERMAL`, default).
    #[default]
    Thermal,
    /// Thermal relief for plated through-holes, solid for SMD pads
    /// (`ZCS_PTH_THERMAL`).
    PthThermal,
    /// Solid direct copper connection (`ZCS_FULL`).
    Full,
    /// Do not connect pads to this zone (`ZCS_NONE`).
    None,
}

impl ZonePadConnection {
    const fn to_proto(self) -> ZoneConnectionStyle {
        match self {
            Self::Thermal => ZoneConnectionStyle::ZcsThermal,
            Self::PthThermal => ZoneConnectionStyle::ZcsPthThermal,
            Self::Full => ZoneConnectionStyle::ZcsFull,
            Self::None => ZoneConnectionStyle::ZcsNone,
        }
    }
}

/// Copper pour zone request.
///
/// Geometry modes (omit all geometry fields to pour over the full board
/// bounding box; KiCad's zone filler automatically clips filled copper to
/// `BL_Edge_Cuts` and `copper_edge_clearance`):
/// - `top_left_mm` + `bottom_right_mm`
/// - `corners_mm` (`>= 3` vertices)
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct ZoneRequest {
    /// Active PCB handle.
    handle: String,
    /// Net name (e.g. `GND` or `/GND`).
    net: String,
    /// Rectangle top-left in mm (paired with `bottom_right_mm`).
    top_left_mm: Option<PointMm>,
    /// Rectangle bottom-right in mm (paired with `top_left_mm`).
    bottom_right_mm: Option<PointMm>,
    /// Polygon vertices (`>= 3` points).
    corners_mm: Option<Vec<PointMm>>,
    /// Copper layers to pour on (default `["BL_B_Cu"]`).
    layers: Option<Vec<String>>,
    /// Copper clearance in mm (default `0.25`).
    clearance_mm: Option<f64>,
    /// Minimum web thickness in mm (default `0.20`).
    min_thickness_mm: Option<f64>,
    /// Fill priority (default `0`).
    priority: Option<u32>,
    /// Pad connection style: `thermal`, `pth_thermal`, `full`, or `none`
    /// (default `thermal`).
    #[serde(default)]
    pad_connection: ZonePadConnection,
    /// Thermal spoke air gap in mm (default `0.30`).
    thermal_gap_mm: Option<f64>,
    /// Thermal spoke bridge width in mm (default `0.30`).
    thermal_bridge_width_mm: Option<f64>,
    /// Refill all zones immediately (default `true`).
    refill: Option<bool>,
    /// Return raw protobuf JSON (default `false`).
    #[serde(default)]
    verbose: bool,
}

/// Native KiCad keepout / rule-area zone request (`ZT_RULE_AREA`).
///
/// Provide either `top_left_mm` + `bottom_right_mm` or `corners_mm` (`>= 3`
/// vertices). Omit `layers` to apply across all enabled copper layers (useful
/// for RF antenna keepouts).
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct KeepoutZoneRequest {
    /// Active PCB handle.
    handle: String,
    /// Optional rule-area label (e.g. `"RF_ANTENNA"`).
    name: Option<String>,
    /// Rectangle top-left in mm (paired with `bottom_right_mm`).
    top_left_mm: Option<PointMm>,
    /// Rectangle bottom-right in mm (paired with `top_left_mm`).
    bottom_right_mm: Option<PointMm>,
    /// Simple polygon with at least three distinct vertices.
    corners_mm: Option<Vec<PointMm>>,
    /// Enabled copper layers to protect. Defaults to every enabled copper
    /// layer.
    layers: Option<Vec<String>>,
    /// Forbid copper zone fills inside the region (default `true`).
    keepout_copper: Option<bool>,
    /// Forbid vias inside the region (default `true`).
    keepout_vias: Option<bool>,
    /// Forbid tracks inside the region (default `true`).
    keepout_tracks: Option<bool>,
    /// Forbid pads inside the region (default `false`).
    keepout_pads: Option<bool>,
    /// Forbid footprints inside the region (default `false`).
    keepout_footprints: Option<bool>,
    /// Refill copper zones immediately so pours carve out around the keepout
    /// (default `true`).
    refill: Option<bool>,
    /// Return raw protobuf JSON (default `false`).
    #[serde(default)]
    verbose: bool,
}

/// Board outline request on `BL_Edge_Cuts`.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct BoardOutlineRequest {
    /// Active PCB handle.
    handle: String,
    /// Rectangle top-left in mm (paired with `bottom_right_mm`).
    top_left_mm: Option<PointMm>,
    /// Rectangle bottom-right in mm (paired with `top_left_mm`).
    bottom_right_mm: Option<PointMm>,
    /// Closed polygon vertices (`>= 3` points).
    corners_mm: Option<Vec<PointMm>>,
    /// Outline stroke width in mm (default `0.15`).
    width_mm: Option<f64>,
    /// Rectangle corner radius in mm (default `0`).
    corner_radius_mm: Option<f64>,
    /// Return raw protobuf JSON (default `false`).
    #[serde(default)]
    verbose: bool,
}

impl Session {
    /// Creates a whole-board, rectangular, or polygonal copper pour zone with
    /// thermal relief settings and optionally refills all board zones.
    ///
    /// If zone creation succeeds but the subsequent refill fails, returns an
    /// error naming the created zone ID(s) so callers can retry
    /// `pcb_refill_zones` instead of creating duplicate zones.
    pub(crate) fn pcb_add_zone(&mut self, req: ZoneRequest) -> Result<Value> {
        self.write_gate()?;
        let clearance_mm = req.clearance_mm.unwrap_or(0.25);
        let min_thickness_mm = req.min_thickness_mm.unwrap_or(0.20);
        let thermal_gap_mm = req.thermal_gap_mm.unwrap_or(0.30);
        let thermal_bridge_mm = req.thermal_bridge_width_mm.unwrap_or(0.30);
        ensure!(
            clearance_mm > 0.0
                && min_thickness_mm > 0.0
                && thermal_gap_mm > 0.0
                && thermal_bridge_mm > 0.0,
            "zone clearance_mm, min_thickness_mm, thermal_gap_mm, and thermal_bridge_width_mm must be positive"
        );
        let clearance = geometry::distance_mm(clearance_mm)?;
        let min_thickness = geometry::distance_mm(min_thickness_mm)?;
        let thermal_gap = geometry::distance_mm(thermal_gap_mm)?;
        let thermal_bridge = geometry::distance_mm(thermal_bridge_mm)?;

        let conn_style = req.pad_connection.to_proto();
        let layer_names = req.layers.unwrap_or_else(|| vec!["BL_B_Cu".to_owned()]);
        ensure!(!layer_names.is_empty(), "layers must be non-empty");
        let layer_vals = layer_names
            .iter()
            .map(|name| parse_copper_layer(name).map(|l| l as i32))
            .collect::<Result<Vec<_>>>()?;

        let board = self.require_document(&req.handle, DocumentType::DoctypePcb)?;

        let outline = match (req.top_left_mm, req.bottom_right_mm, req.corners_mm) {
            (Some(tl), Some(br), None) => rect_polyline(
                geometry::vector2_mm(tl.x_mm, tl.y_mm)?,
                geometry::vector2_mm(br.x_mm, br.y_mm)?,
            )?,
            (None, None, Some(corners)) => {
                ensure!(
                    corners.len() >= 3,
                    "polygonal zone requires at least 3 vertices in corners_mm"
                );
                let pts: Vec<_> = corners.into_iter().map(|pt| (pt.x_mm, pt.y_mm)).collect();
                points_to_closed_polyline(&pts)?
            }
            (None, None, None) => {
                let bounds = self
                    .client()?
                    .board_bounding_box(&board, BoardBoundingBoxMode::BbbmBoardEdgesOnly)?
                    .context(
                        "no board outline found on `BL_Edge_Cuts`; add a board outline or pass explicit zone coordinates",
                    )?;
                let pos = bounds.position.unwrap_or_default();
                let size = bounds.size.unwrap_or_default();
                rect_polyline(
                    pos,
                    Vector2 {
                        x_nm: pos.x_nm.saturating_add(size.x_nm),
                        y_nm: pos.y_nm.saturating_add(size.y_nm),
                    },
                )?
            }
            _ => {
                bail!(
                    "provide at most one zone geometry mode: (top_left_mm + bottom_right_mm) or \
                     corners_mm (>= 3 vertices), or omit both to pour over the full board"
                )
            }
        };

        let board_nets = self.client()?.board_nets(&board, &[])?;
        let net = resolve_net(&board_nets, &req.net)?;

        // 10 mm^2 default minimum island area in nm^2 (matches KiCad
        // ZONE_SETTINGS).
        const DEFAULT_MIN_ISLAND_AREA_NM2: u64 = 10_000_000_000_000;
        let zone = Zone {
            r#type: ZoneType::ZtCopper as i32,
            layers: layer_vals,
            outline: Some(PolySet {
                polygons: vec![PolygonWithHoles {
                    outline: Some(outline),
                    holes: Vec::new(),
                }],
            }),
            priority: req.priority.unwrap_or(0),
            border: Some(ZoneBorderSettings {
                style: ZoneBorderStyle::ZbsDiagonalEdge as i32,
                pitch: Some(geometry::distance_mm(0.5)?),
            }),
            settings: Some(Settings::CopperSettings(CopperZoneSettings {
                connection: Some(ZoneConnectionSettings {
                    zone_connection: conn_style as i32,
                    thermal_spokes: Some(ThermalSpokeSettings {
                        width: Some(thermal_bridge),
                        gap: Some(thermal_gap),
                        angle: None,
                    }),
                }),
                clearance: Some(clearance),
                min_thickness: Some(min_thickness),
                island_mode: IslandRemovalMode::IrmAlways as i32,
                min_island_area: DEFAULT_MIN_ISLAND_AREA_NM2,
                fill_mode: ZoneFillMode::ZfmSolid as i32,
                net: Some(net),
                ..Default::default()
            })),
            ..Default::default()
        };

        self.create_zone(&board, zone, req.refill.unwrap_or(true), req.verbose)
    }

    /// Creates a native KiCad rule area / keepout zone (`ZT_RULE_AREA`) on the
    /// specified copper layers (or all enabled copper layers when `layers` is
    /// omitted) and optionally refills copper pours so they carve out around
    /// the keepout.
    pub(crate) fn pcb_add_keepout(&mut self, req: KeepoutZoneRequest) -> Result<Value> {
        self.write_gate()?;
        let keepout_copper = req.keepout_copper.unwrap_or(true);
        let keepout_vias = req.keepout_vias.unwrap_or(true);
        let keepout_tracks = req.keepout_tracks.unwrap_or(true);
        let keepout_pads = req.keepout_pads.unwrap_or(false);
        let keepout_footprints = req.keepout_footprints.unwrap_or(false);
        ensure!(
            keepout_copper || keepout_vias || keepout_tracks || keepout_pads || keepout_footprints,
            "keepout must enable at least one restriction (keepout_copper, keepout_vias, keepout_tracks, keepout_pads, or keepout_footprints)"
        );

        let outline = keepout_outline(
            req.top_left_mm,
            req.bottom_right_mm,
            req.corners_mm.as_deref(),
        )?;

        let board = self.require_document(&req.handle, DocumentType::DoctypePcb)?;
        let enabled = self.enabled_copper_layers(&board)?;
        let mut layers = if let Some(names) = req.layers {
            ensure!(!names.is_empty(), "layers must be non-empty when provided");
            names
                .iter()
                .map(|name| {
                    let layer = parse_copper_layer(name)?;
                    ensure!(
                        enabled.contains(&layer),
                        "keepout layer `{name}` is disabled on this board"
                    );
                    Ok(layer as i32)
                })
                .collect::<Result<Vec<_>>>()?
        } else {
            ensure!(
                !enabled.is_empty(),
                "board has no enabled copper layers for keepout zone"
            );
            enabled.into_iter().map(|layer| layer as i32).collect()
        };
        layers.sort_unstable();
        layers.dedup();

        let zone = Zone {
            r#type: ZoneType::ZtRuleArea as i32,
            layers,
            name: req.name.unwrap_or_default().trim().to_owned(),
            outline: Some(PolySet {
                polygons: vec![PolygonWithHoles {
                    outline: Some(outline),
                    holes: Vec::new(),
                }],
            }),
            border: Some(ZoneBorderSettings {
                style: ZoneBorderStyle::ZbsDiagonalEdge as i32,
                pitch: Some(geometry::distance_mm(0.5)?),
            }),
            settings: Some(Settings::RuleAreaSettings(RuleAreaSettings {
                keepout_copper,
                keepout_vias,
                keepout_tracks,
                keepout_pads,
                keepout_footprints,
                ..Default::default()
            })),
            ..Default::default()
        };

        self.create_zone(&board, zone, req.refill.unwrap_or(true), req.verbose)
    }

    fn create_zone(
        &mut self,
        board: &DocumentSpecifier,
        zone: Zone,
        refill: bool,
        verbose: bool,
    ) -> Result<Value> {
        let keepout = zone.r#type() == ZoneType::ZtRuleArea;
        let created = self
            .client()?
            .create_items(board, vec![Any::from_msg(&zone)?], None)?;
        if refill && let Err(err) = self.refill_board_zones(board) {
            let ids: Vec<String> = created
                .iter()
                .filter_map(|item| proto::decode_any_uuid(item).ok().flatten())
                .collect();
            let tool = if keepout {
                "pcb_add_keepout"
            } else {
                "pcb_add_zone"
            };
            return Err(err).with_context(|| format!(
                "zone created (IDs: {}), but refilling failed. Call pcb_refill_zones instead of {tool} to avoid duplicates",
                ids.join(", ")
            ));
        }
        let zones_json = if verbose {
            items_json(&created)?
        } else {
            let mut rows = Vec::with_capacity(created.len());
            for item in &created {
                let z: Zone = item.to_msg()?;
                rows.push(summarize_zone(&z));
            }
            Value::Array(rows)
        };
        let key = if keepout { "keepouts" } else { "zones" };
        Ok(json!({ (key): zones_json, "refilled": refill }))
    }

    /// Refills all copper pour zones on the PCB and waits for completion.
    pub(crate) fn pcb_refill_zones(&mut self, handle: &str) -> Result<Value> {
        self.write_gate()?;
        let board = self.require_document(handle, DocumentType::DoctypePcb)?;
        self.refill_board_zones(&board)?;
        Ok(json!({ "refilled": true, "handle": handle }))
    }

    /// Compiles KiCad's live DRC rule engine and refills all zones on `board`.
    ///
    /// KiCad 11 headless `StartRefillZonesTask` reads `DRC_ENGINE` without
    /// recompiling it after board load or `SetBoardDesignRules`, which leaves
    /// `copper_edge_clearance` and `hole_clearance` at zero or stale values
    /// until `StartDrcTask` runs.
    fn refill_board_zones(&mut self, board: &DocumentSpecifier) -> Result<()> {
        let wait = self.long_op_timeout(Duration::from_secs(30));
        let deadline = Instant::now() + wait;
        let client = self.client()?;
        client
            .run_drc(
                board,
                DrcTaskOptions {
                    report_all_track_errors: false,
                    test_schematic_parity: false,
                    require_zones_filled: false,
                },
                wait,
            )
            .context("priming KiCad DRC rule engine before zone refill")?;
        let remaining = deadline.saturating_duration_since(Instant::now());
        ensure!(
            !remaining.is_zero(),
            "zone refill timed out after priming KiCad DRC rule engine"
        );
        client.refill_zones(board, Vec::new(), remaining)?;
        Ok(())
    }

    /// Adds a rectangular (optionally rounded-corner) or polygonal board
    /// outline on `BL_Edge_Cuts`.
    pub(crate) fn pcb_add_board_outline(&mut self, req: BoardOutlineRequest) -> Result<Value> {
        self.write_gate()?;
        let width_mm = req.width_mm.unwrap_or(0.15);
        let corner_radius_mm = req.corner_radius_mm.unwrap_or(0.0);
        ensure!(
            width_mm.is_finite() && width_mm > 0.0,
            "width_mm must be finite and positive"
        );
        let geometry = build_board_outline_geometry(
            req.top_left_mm,
            req.bottom_right_mm,
            req.corners_mm,
            corner_radius_mm,
        )?;

        let board = self.require_document(&req.handle, DocumentType::DoctypePcb)?;
        let shape = BoardGraphicShape {
            layer: BoardLayer::BlEdgeCuts as i32,
            shape: Some(GraphicShape {
                attributes: Some(GraphicAttributes {
                    stroke: Some(StrokeAttributes {
                        width: Some(geometry::distance_mm(width_mm)?),
                        ..Default::default()
                    }),
                    ..Default::default()
                }),
                geometry: Some(geometry),
                ..Default::default()
            }),
            ..Default::default()
        };

        let created = self
            .client()?
            .create_items(&board, vec![Any::from_msg(&shape)?], None)?;
        if req.verbose {
            return items_json(&created);
        }
        let mut summaries = Vec::with_capacity(created.len());
        for item in &created {
            let s: BoardGraphicShape = item.to_msg()?;
            summaries.push(summarize_board_outline(&s));
        }
        Ok(Value::Array(summaries))
    }
}

/// Validate the rule area after rounding coordinates to nanometres.
fn keepout_outline(
    top_left: Option<PointMm>,
    bottom_right: Option<PointMm>,
    corners: Option<&[PointMm]>,
) -> Result<PolyLine> {
    use super::segment::{intersects, on_segment};

    let points = match (top_left, bottom_right, corners) {
        (Some(a), Some(b), None) => {
            return rect_polyline(
                geometry::vector2_mm(a.x_mm, a.y_mm)?,
                geometry::vector2_mm(b.x_mm, b.y_mm)?,
            );
        }
        (None, None, Some(points)) => points,
        _ => bail!("provide either (top_left_mm + bottom_right_mm) or corners_mm (>= 3 vertices)"),
    };
    let mut vertices = points
        .iter()
        .map(|p| geometry::vector2_mm(p.x_mm, p.y_mm))
        .collect::<kicad_ipc_client::Result<Vec<_>>>()?;
    if !vertices.is_empty() && vertices.first() == vertices.last() {
        vertices.pop();
    }
    let n = vertices.len();
    ensure!(
        n >= 3,
        "polygonal keepout requires at least 3 distinct vertices in corners_mm"
    );

    let edges = vertices
        .iter()
        .copied()
        .zip(vertices.iter().copied().cycle().skip(1));
    for (i, (a, b)) in edges.clone().enumerate() {
        ensure!(
            a != b,
            "keepout edge {i} has zero length after rounding to nanometres"
        );
        for (j, (c, d)) in edges.clone().enumerate().skip(i + 1) {
            // Adjacent edges may share their common endpoint only. This also
            // rejects a closed, entirely collinear polygon.
            let invalid = if j == i + 1 {
                on_segment(a, b, d) || on_segment(c, d, a)
            } else if i == 0 && j == n - 1 {
                on_segment(a, b, c) || on_segment(c, d, b)
            } else {
                intersects(a, b, c, d)
            };
            ensure!(!invalid, "keepout edges {i} and {j} intersect or overlap");
        }
    }
    Ok(closed_polyline(vertices))
}

fn rect_polyline(a: Vector2, b: Vector2) -> Result<PolyLine> {
    let min_x = a.x_nm.min(b.x_nm);
    let max_x = a.x_nm.max(b.x_nm);
    let min_y = a.y_nm.min(b.y_nm);
    let max_y = a.y_nm.max(b.y_nm);
    ensure!(
        min_x != max_x && min_y != max_y,
        "rectangle requires non-zero width and height"
    );
    let corners = [
        Vector2 {
            x_nm: min_x,
            y_nm: min_y,
        },
        Vector2 {
            x_nm: max_x,
            y_nm: min_y,
        },
        Vector2 {
            x_nm: max_x,
            y_nm: max_y,
        },
        Vector2 {
            x_nm: min_x,
            y_nm: max_y,
        },
    ];
    Ok(closed_polyline(corners))
}

fn closed_polyline(corners: impl IntoIterator<Item = Vector2>) -> PolyLine {
    PolyLine {
        nodes: corners
            .into_iter()
            .map(|pt| PolyLineNode {
                geometry: Some(poly_line_node::Geometry::Point(pt)),
            })
            .collect(),
        closed: true,
    }
}

fn build_board_outline_geometry(
    top_left_mm: Option<PointMm>,
    bottom_right_mm: Option<PointMm>,
    corners_mm: Option<Vec<PointMm>>,
    corner_radius_mm: f64,
) -> Result<Geometry> {
    ensure!(
        corner_radius_mm.is_finite() && corner_radius_mm >= 0.0,
        "corner_radius_mm must be finite and non-negative, got {corner_radius_mm}"
    );
    match (top_left_mm, bottom_right_mm, corners_mm) {
        (Some(tl), Some(br), None) => {
            let a = geometry::vector2_mm(tl.x_mm, tl.y_mm)?;
            let b = geometry::vector2_mm(br.x_mm, br.y_mm)?;
            let tl_nm = Vector2 {
                x_nm: a.x_nm.min(b.x_nm),
                y_nm: a.y_nm.min(b.y_nm),
            };
            let br_nm = Vector2 {
                x_nm: a.x_nm.max(b.x_nm),
                y_nm: a.y_nm.max(b.y_nm),
            };
            ensure!(
                tl_nm.x_nm != br_nm.x_nm && tl_nm.y_nm != br_nm.y_nm,
                "board outline rectangle requires non-zero width and height"
            );
            let width = (br.x_mm - tl.x_mm).abs();
            let height = (br.y_mm - tl.y_mm).abs();
            let max_radius = width.min(height) * 0.5;
            ensure!(
                corner_radius_mm <= max_radius + 1e-6,
                "corner_radius_mm ({corner_radius_mm}) exceeds half of the shortest rectangle side ({max_radius:.4} mm)"
            );
            let clamped_r = corner_radius_mm.min(max_radius);
            Ok(Geometry::Rectangle(GraphicRectangleAttributes {
                top_left: Some(tl_nm),
                bottom_right: Some(br_nm),
                corner_radius: if clamped_r > 0.0 {
                    Some(geometry::distance_mm(clamped_r)?)
                } else {
                    None
                },
            }))
        }
        (None, None, Some(corners)) => {
            ensure!(
                corner_radius_mm == 0.0,
                "corner_radius_mm is only supported for rectangular outlines, not corners_mm polygons"
            );
            ensure!(
                corners.len() >= 3,
                "polygonal board outline requires at least 3 vertices in corners_mm"
            );
            let pts: Vec<_> = corners.into_iter().map(|pt| (pt.x_mm, pt.y_mm)).collect();
            Ok(Geometry::Polygon(PolySet {
                polygons: vec![PolygonWithHoles {
                    outline: Some(points_to_closed_polyline(&pts)?),
                    holes: Vec::new(),
                }],
            }))
        }
        _ => bail!("provide either top_left_mm + bottom_right_mm OR corners_mm (>= 3 vertices)"),
    }
}

fn points_to_closed_polyline(points: &[(f64, f64)]) -> Result<PolyLine> {
    let mut nodes = Vec::with_capacity(points.len());
    for &(x_mm, y_mm) in points {
        nodes.push(PolyLineNode {
            geometry: Some(poly_line_node::Geometry::Point(geometry::vector2_mm(
                x_mm, y_mm,
            )?)),
        });
    }
    Ok(PolyLine {
        nodes,
        closed: true,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn board_outline_rejects_corner_radius_exceeding_half_shortest_side() {
        let tl = Some(PointMm {
            x_mm: 0.0,
            y_mm: 0.0,
        });
        let br = Some(PointMm {
            x_mm: 10.0,
            y_mm: 4.0,
        });
        assert!(build_board_outline_geometry(tl, br, None, 2.0).is_ok());
        assert!(build_board_outline_geometry(tl, br, None, 2.5).is_err());
        assert!(build_board_outline_geometry(tl, br, None, f64::NAN).is_err());
        assert!(build_board_outline_geometry(tl, br, None, f64::INFINITY).is_err());

        // Swapped corners normalize to min top-left and max bottom-right.
        let swapped = build_board_outline_geometry(br, tl, None, 0.0).expect("swapped rectangle");
        match swapped {
            Geometry::Rectangle(rect) => {
                assert_eq!(rect.top_left, Some(Vector2 { x_nm: 0, y_nm: 0 }));
                assert_eq!(
                    rect.bottom_right,
                    Some(Vector2 {
                        x_nm: 10_000_000,
                        y_nm: 4_000_000,
                    })
                );
            }
            other => panic!("expected Rectangle geometry, got {other:?}"),
        }
    }

    #[test]
    fn pcb_add_zone_validates_zone_parameters_before_touching_kicad() {
        let mut session = Session::new(crate::Config {
            allow_writes: true,
            ..Default::default()
        })
        .expect("create writable session");
        let err = session
            .pcb_add_zone(ZoneRequest {
                handle: "1".into(),
                net: "GND".into(),
                top_left_mm: None,
                bottom_right_mm: None,
                corners_mm: None,
                layers: None,
                clearance_mm: Some(-0.1),
                min_thickness_mm: None,
                priority: None,
                pad_connection: ZonePadConnection::Thermal,
                thermal_gap_mm: None,
                thermal_bridge_width_mm: None,
                refill: None,
                verbose: false,
            })
            .expect_err("negative clearance must fail before document lookup or IPC");
        assert!(err.to_string().contains("must be positive"));
    }

    #[test]
    fn keepouts_require_a_simple_nonzero_polygon_after_rounding() {
        let pt = |x_mm, y_mm| PointMm { x_mm, y_mm };
        let a = pt(0.0, 0.0);
        let b = pt(2.0, 0.0);
        let c = pt(2.0, 2.0);
        let d = pt(0.0, 2.0);
        for points in [
            vec![a, b, pt(3.0, 0.0)],
            vec![a, b, pt(2.0, 0.0000004), c],
            vec![a, c, b, d],
            vec![a, b, pt(1.0, 0.0), c],
            vec![a, b, c, a, d],
        ] {
            assert!(
                keepout_outline(None, None, Some(&points)).is_err(),
                "{points:?}"
            );
        }
        let line = keepout_outline(None, None, Some(&[a, b, c, pt(1.0, 1.0), d, a]))
            .expect("concave polygon with a repeated closing vertex");
        assert_eq!(line.nodes.len(), 5);
    }

    #[test]
    fn pcb_add_keepout_rejects_empty_restrictions_and_missing_geometry_before_ipc() {
        let mut session = Session::new(crate::Config {
            allow_writes: true,
            ..Default::default()
        })
        .expect("create writable session");

        let no_rules = session
            .pcb_add_keepout(KeepoutZoneRequest {
                handle: "1".into(),
                name: Some("RF".into()),
                top_left_mm: Some(PointMm {
                    x_mm: 0.0,
                    y_mm: 0.0,
                }),
                bottom_right_mm: Some(PointMm {
                    x_mm: 10.0,
                    y_mm: 10.0,
                }),
                corners_mm: None,
                layers: None,
                keepout_copper: Some(false),
                keepout_vias: Some(false),
                keepout_tracks: Some(false),
                keepout_pads: Some(false),
                keepout_footprints: Some(false),
                refill: None,
                verbose: false,
            })
            .expect_err("all-false keepout must fail closed");
        assert!(no_rules.to_string().contains("at least one restriction"));

        let no_geom = session
            .pcb_add_keepout(KeepoutZoneRequest {
                handle: "1".into(),
                name: None,
                top_left_mm: None,
                bottom_right_mm: None,
                corners_mm: None,
                layers: None,
                keepout_copper: None,
                keepout_vias: None,
                keepout_tracks: None,
                keepout_pads: None,
                keepout_footprints: None,
                refill: None,
                verbose: false,
            })
            .expect_err("keepout without geometry must fail closed");
        assert!(no_geom.to_string().contains("top_left_mm"));
    }
}
