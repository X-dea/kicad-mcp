//! Translation and rotation of footprints and their board-space children.

use kicad_ipc_proto as proto;
use prost::{Message, Name};
use prost_types::Any;
use proto::kiapi::{
    board::types::{
        Barcode, BoardGraphicShape, BoardText, BoardTextBox, Body3D, Dimension, DrillChart, Field,
        Footprint3DModel, FootprintInstance, Group, Pad, ReferenceImage, ReferencePoint, Table,
        Zone, dimension::DimensionStyle,
    },
    common::types::{
        Angle, PolyLine, PolyLineNode, PolySet, PolygonWithHoles, Text, Vector2,
        graphic_shape::Geometry, poly_line_node,
    },
};

use super::{normalize_angle_180, normalize_angle_360, rotate_point};
use crate::{Error, Result};

/// Translates a [`FootprintInstance`] to `target`, synchronously translating
/// all mandatory fields and child items stored in board coordinates (leaving
/// footprint-local `Zone.outline` and `Footprint3DModel` untouched).
///
/// Consumes `fp` so callers can never observe a partially transformed
/// footprint on error, and fails closed on unrecognized child types.
pub fn translate_footprint(
    mut fp: FootprintInstance,
    target: &Vector2,
) -> Result<FootprintInstance> {
    let origin = fp.position.unwrap_or_default();
    let delta = Vector2 {
        x_nm: target.x_nm.saturating_sub(origin.x_nm),
        y_nm: target.y_nm.saturating_sub(origin.y_nm),
    };
    if delta.x_nm == 0 && delta.y_nm == 0 {
        return Ok(fp);
    }
    fp.position = Some(*target);
    transform_footprint_contents(&mut fp, PointTransform::Translate(delta))?;
    Ok(fp)
}

/// Rotates a [`FootprintInstance`] to `target_degrees` (normalized to
/// `(-180, 180]`), synchronously rotating all mandatory fields and child items
/// around the footprint's current origin.
///
/// Consumes `fp` so callers can never observe a partially transformed
/// footprint on error, and fails closed on unrecognized child types.
pub fn rotate_footprint(
    mut fp: FootprintInstance,
    target_degrees: f64,
) -> Result<FootprintInstance> {
    let normalized = normalize_angle_180(target_degrees)?;
    let raw_current = fp.orientation.map_or(0.0, |a| a.value_degrees);
    let current = normalize_angle_180(raw_current)?;
    let delta_deg = normalize_angle_180(normalized - current)?;
    fp.orientation = Some(Angle {
        value_degrees: normalized,
    });
    if delta_deg.abs() < 1e-9 {
        return Ok(fp);
    }
    let center = fp.position.unwrap_or_default();
    let rem = normalize_angle_360(delta_deg)? % 90.0;
    let is_quarter_turn = rem < 1e-6 || (90.0 - rem) < 1e-6;
    transform_footprint_contents(
        &mut fp,
        PointTransform::Rotate {
            delta_deg,
            center,
            is_quarter_turn,
        },
    )?;
    Ok(fp)
}

#[derive(Clone, Copy)]
enum PointTransform {
    Translate(Vector2),
    Rotate {
        delta_deg: f64,
        center: Vector2,
        is_quarter_turn: bool,
    },
}

impl PointTransform {
    fn point(self, pt: &Vector2) -> Result<Vector2> {
        match self {
            Self::Translate(delta) => Ok(Vector2 {
                x_nm: pt.x_nm.saturating_add(delta.x_nm),
                y_nm: pt.y_nm.saturating_add(delta.y_nm),
            }),
            Self::Rotate {
                delta_deg, center, ..
            } => rotate_point(pt, delta_deg, &center),
        }
    }

    fn opt_point(self, slot: &mut Option<Vector2>) -> Result<()> {
        let v = slot.get_or_insert_with(Vector2::default);
        *v = self.point(v)?;
        Ok(())
    }

    fn opt_angle(self, slot: &mut Option<Angle>) -> Result<()> {
        if let Self::Rotate { delta_deg, .. } = self {
            let a = slot.get_or_insert_with(Angle::default);
            a.value_degrees = normalize_angle_180(a.value_degrees + delta_deg)?;
        }
        Ok(())
    }
}

fn transform_footprint_contents(fp: &mut FootprintInstance, xform: PointTransform) -> Result<()> {
    for field in [
        &mut fp.reference_field,
        &mut fp.value_field,
        &mut fp.datasheet_field,
        &mut fp.description_field,
    ]
    .into_iter()
    .flatten()
    {
        transform_field(field, xform)?;
    }

    if let Some(def) = fp.definition.as_mut() {
        for item in &mut def.items {
            transform_footprint_child(item, xform)?;
        }
    }
    Ok(())
}

fn transform_footprint_child(item: &mut Any, xform: PointTransform) -> Result<()> {
    let type_name = proto::parse_any_type_name(&item.type_url).unwrap_or("");
    if type_name == Field::full_name() {
        let mut msg: Field = unpack(item)?;
        transform_field(&mut msg, xform)?;
        repack(item, &msg)?;
    } else if type_name == Pad::full_name() {
        let mut msg: Pad = unpack(item)?;
        xform.opt_point(&mut msg.position)?;
        if matches!(xform, PointTransform::Rotate { .. })
            && let Some(padstack) = msg.pad_stack.as_mut()
        {
            xform.opt_angle(&mut padstack.angle)?;
        }
        repack(item, &msg)?;
    } else if type_name == BoardText::full_name() {
        let mut msg: BoardText = unpack(item)?;
        if let Some(text) = msg.text.as_mut() {
            transform_text(text, xform)?;
        }
        repack(item, &msg)?;
    } else if type_name == BoardTextBox::full_name() {
        let mut msg: BoardTextBox = unpack(item)?;
        transform_textbox(&mut msg, xform)?;
        repack(item, &msg)?;
    } else if type_name == Zone::full_name() {
        let mut msg: Zone = unpack(item)?;
        // KiCad stores footprint-embedded Zone.outline relative to the
        // footprint's local origin/orientation, whereas filled_polygons are in
        // board coordinates.
        for filled in &mut msg.filled_polygons {
            if let Some(shapes) = filled.shapes.as_mut() {
                transform_polyset(shapes, xform)?;
            }
        }
        repack(item, &msg)?;
    } else if type_name == Barcode::full_name() {
        let mut msg: Barcode = unpack(item)?;
        xform.opt_point(&mut msg.position)?;
        xform.opt_angle(&mut msg.orientation)?;
        repack(item, &msg)?;
    } else if type_name == ReferenceImage::full_name() {
        let mut msg: ReferenceImage = unpack(item)?;
        xform.opt_point(&mut msg.position)?;
        xform.opt_angle(&mut msg.orientation)?;
        repack(item, &msg)?;
    } else if type_name == ReferencePoint::full_name() {
        let mut msg: ReferencePoint = unpack(item)?;
        xform.opt_point(&mut msg.position)?;
        repack(item, &msg)?;
    } else if type_name == Dimension::full_name() {
        let mut msg: Dimension = unpack(item)?;
        transform_dimension(&mut msg, xform)?;
        repack(item, &msg)?;
    } else if type_name == Table::full_name() {
        let mut msg: Table = unpack(item)?;
        transform_table(&mut msg, xform)?;
        repack(item, &msg)?;
    } else if type_name == DrillChart::full_name() {
        let mut msg: DrillChart = unpack(item)?;
        if let Some(table) = msg.table.as_mut() {
            transform_table(table, xform)?;
        }
        repack(item, &msg)?;
    } else if type_name == BoardGraphicShape::full_name() {
        let mut msg: BoardGraphicShape = unpack(item)?;
        transform_graphic_shape(&mut msg, xform)?;
        repack(item, &msg)?;
    } else if type_name == Footprint3DModel::full_name()
        || type_name == Body3D::full_name()
        || type_name == Group::full_name()
    {
        // 3D models and extruded 3D bodies store offsets/rotations relative to
        // the footprint origin; groups only hold member UUIDs.
    } else {
        return Err(Error::InvalidArgument(format!(
            "unsupported footprint child type `{}`",
            item.type_url
        )));
    }
    Ok(())
}

fn transform_field(field: &mut Field, xform: PointTransform) -> Result<()> {
    if let Some(board_text) = field.text.as_mut()
        && let Some(text) = board_text.text.as_mut()
    {
        transform_text(text, xform)?;
    }
    Ok(())
}

fn transform_text(text: &mut Text, xform: PointTransform) -> Result<()> {
    xform.opt_point(&mut text.position)?;
    if matches!(xform, PointTransform::Rotate { .. })
        && let Some(attrs) = text.attributes.as_mut()
    {
        xform.opt_angle(&mut attrs.angle)?;
    }
    Ok(())
}

fn transform_textbox(box_item: &mut BoardTextBox, xform: PointTransform) -> Result<()> {
    let Some(tb) = box_item.textbox.as_mut() else {
        return Ok(());
    };
    match xform {
        PointTransform::Translate(_) => {
            xform.opt_point(&mut tb.top_left)?;
            xform.opt_point(&mut tb.bottom_right)?;
        }
        PointTransform::Rotate {
            delta_deg, center, ..
        } => {
            let tl = tb.top_left.unwrap_or_default();
            let br = tb.bottom_right.unwrap_or_default();
            // KiCad TextBox stores its unrotated bounds plus attributes.angle
            // around the box center: rotate the midpoint and translate bounds
            // without inverting.
            let mid = Vector2 {
                x_nm: (i128::from(tl.x_nm).saturating_add(i128::from(br.x_nm)) / 2) as i64,
                y_nm: (i128::from(tl.y_nm).saturating_add(i128::from(br.y_nm)) / 2) as i64,
            };
            let new_mid = rotate_point(&mid, delta_deg, &center)?;
            let shift = PointTransform::Translate(Vector2 {
                x_nm: new_mid.x_nm.saturating_sub(mid.x_nm),
                y_nm: new_mid.y_nm.saturating_sub(mid.y_nm),
            });
            shift.opt_point(&mut tb.top_left)?;
            shift.opt_point(&mut tb.bottom_right)?;
            if let Some(attrs) = tb.attributes.as_mut() {
                xform.opt_angle(&mut attrs.angle)?;
            }
        }
    }
    Ok(())
}

fn transform_table(table: &mut Table, xform: PointTransform) -> Result<()> {
    for cell in &mut table.cells {
        if let Some(tb) = cell.text_box.as_mut() {
            transform_textbox(tb, xform)?;
        }
    }
    Ok(())
}

fn transform_dimension(dim: &mut Dimension, xform: PointTransform) -> Result<()> {
    match dim.dimension_style.as_mut() {
        Some(DimensionStyle::Aligned(a)) => {
            xform.opt_point(&mut a.start)?;
            xform.opt_point(&mut a.end)?;
        }
        Some(DimensionStyle::Orthogonal(o)) => {
            xform.opt_point(&mut o.start)?;
            xform.opt_point(&mut o.end)?;
        }
        Some(DimensionStyle::Leader(l)) => {
            xform.opt_point(&mut l.start)?;
            xform.opt_point(&mut l.end)?;
        }
        Some(DimensionStyle::Radial(r)) => {
            xform.opt_point(&mut r.center)?;
            xform.opt_point(&mut r.radius_point)?;
        }
        Some(DimensionStyle::Center(c)) => {
            xform.opt_point(&mut c.center)?;
            xform.opt_point(&mut c.end)?;
        }
        None => {}
    }
    if let Some(text) = dim.text.as_mut() {
        transform_text(text, xform)?;
    }
    Ok(())
}

fn transform_graphic_shape(
    board_shape: &mut BoardGraphicShape,
    xform: PointTransform,
) -> Result<()> {
    let Some(shape) = board_shape.shape.as_mut() else {
        return Ok(());
    };
    if let PointTransform::Rotate {
        is_quarter_turn: false,
        ..
    } = xform
        && let Some(Geometry::Rectangle(rect)) = shape.geometry.as_ref()
    {
        let tl = rect.top_left.unwrap_or_default();
        let br = rect.bottom_right.unwrap_or_default();
        let corners = [
            tl,
            Vector2 {
                x_nm: tl.x_nm,
                y_nm: br.y_nm,
            },
            br,
            Vector2 {
                x_nm: br.x_nm,
                y_nm: tl.y_nm,
            },
        ];
        let nodes = corners
            .into_iter()
            .map(|pt| PolyLineNode {
                geometry: Some(poly_line_node::Geometry::Point(pt)),
            })
            .collect();
        shape.geometry = Some(Geometry::Polygon(PolySet {
            polygons: vec![PolygonWithHoles {
                outline: Some(PolyLine {
                    nodes,
                    closed: true,
                }),
                holes: Vec::new(),
            }],
        }));
    }

    match shape.geometry.as_mut() {
        Some(Geometry::Segment(s)) => {
            xform.opt_point(&mut s.start)?;
            xform.opt_point(&mut s.end)?;
        }
        Some(Geometry::Rectangle(r)) => {
            xform.opt_point(&mut r.top_left)?;
            xform.opt_point(&mut r.bottom_right)?;
            if matches!(xform, PointTransform::Rotate { .. })
                && let (Some(tl), Some(br)) = (r.top_left.as_mut(), r.bottom_right.as_mut())
            {
                let (min_x, max_x) = (tl.x_nm.min(br.x_nm), tl.x_nm.max(br.x_nm));
                let (min_y, max_y) = (tl.y_nm.min(br.y_nm), tl.y_nm.max(br.y_nm));
                tl.x_nm = min_x;
                tl.y_nm = min_y;
                br.x_nm = max_x;
                br.y_nm = max_y;
            }
        }
        Some(Geometry::Arc(a)) => {
            xform.opt_point(&mut a.start)?;
            xform.opt_point(&mut a.mid)?;
            xform.opt_point(&mut a.end)?;
        }
        Some(Geometry::Circle(c)) => {
            xform.opt_point(&mut c.center)?;
            xform.opt_point(&mut c.radius_point)?;
        }
        Some(Geometry::Polygon(p)) => transform_polyset(p, xform)?,
        Some(Geometry::Bezier(b)) => {
            xform.opt_point(&mut b.start)?;
            xform.opt_point(&mut b.control1)?;
            xform.opt_point(&mut b.control2)?;
            xform.opt_point(&mut b.end)?;
        }
        Some(Geometry::Ellipse(e)) => {
            xform.opt_point(&mut e.center)?;
            xform.opt_angle(&mut e.rotation)?;
        }
        Some(Geometry::EllipseArc(ea)) => {
            xform.opt_point(&mut ea.center)?;
            xform.opt_angle(&mut ea.rotation)?;
        }
        None => {}
    }
    Ok(())
}

fn transform_polyset(polyset: &mut PolySet, xform: PointTransform) -> Result<()> {
    for poly in &mut polyset.polygons {
        if let Some(outline) = poly.outline.as_mut() {
            transform_polyline(outline, xform)?;
        }
        for hole in &mut poly.holes {
            transform_polyline(hole, xform)?;
        }
    }
    Ok(())
}

fn transform_polyline(line: &mut PolyLine, xform: PointTransform) -> Result<()> {
    for node in &mut line.nodes {
        match node.geometry.as_mut() {
            Some(poly_line_node::Geometry::Point(pt)) => {
                *pt = xform.point(pt)?;
            }
            Some(poly_line_node::Geometry::Arc(arc)) => {
                xform.opt_point(&mut arc.start)?;
                xform.opt_point(&mut arc.mid)?;
                xform.opt_point(&mut arc.end)?;
            }
            None => {}
        }
    }
    Ok(())
}

fn unpack<T: Message + Name + Default>(slot: &Any) -> Result<T> {
    slot.to_msg::<T>()
        .map_err(|err| Error::InvalidArgument(format!("decoding {}: {err}", T::full_name())))
}

fn repack<T: Message + Name>(slot: &mut Any, msg: &T) -> Result<()> {
    *slot = Any::from_msg(msg).map_err(|err| Error::InvalidArgument(err.to_string()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use proto::kiapi::{
        board::types::{AlignedDimensionAttributes, Footprint, TableCell, ZoneFilledPolygons},
        common::types::{GraphicRectangleAttributes, GraphicShape, TextAttributes, TextBox},
    };

    use super::*;

    #[test]
    fn footprint_translate_and_rotate_update_pads_and_fields_in_lockstep() {
        let pad = Pad {
            number: "1".into(),
            position: Some(Vector2 {
                x_nm: 9_175_000,
                y_nm: 20_000_000,
            }),
            ..Default::default()
        };
        let fp = FootprintInstance {
            position: Some(Vector2 {
                x_nm: 10_000_000,
                y_nm: 20_000_000,
            }),
            reference_field: Some(Field {
                text: Some(BoardText {
                    text: Some(Text {
                        text: "R1".into(),
                        position: Some(Vector2 {
                            x_nm: 10_000_000,
                            y_nm: 19_000_000,
                        }),
                        ..Default::default()
                    }),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            definition: Some(Footprint {
                items: vec![Any::from_msg(&pad).expect("pack pad")],
                ..Default::default()
            }),
            ..Default::default()
        };

        let fp = translate_footprint(
            fp,
            &Vector2 {
                x_nm: 50_000_000,
                y_nm: 50_000_000,
            },
        )
        .expect("translate footprint");

        let moved_pad: Pad = fp
            .definition
            .as_ref()
            .expect("def")
            .items
            .first()
            .expect("pad item")
            .to_msg()
            .expect("unpack pad");
        assert_eq!(
            moved_pad.position,
            Some(Vector2 {
                x_nm: 49_175_000,
                y_nm: 50_000_000,
            })
        );

        let fp = rotate_footprint(fp, 90.0).expect("rotate footprint 90 deg");
        let rotated_pad: Pad = fp
            .definition
            .as_ref()
            .expect("def")
            .items
            .first()
            .expect("pad item")
            .to_msg()
            .expect("unpack pad");
        // Pad was (-0.825 mm, 0) from center; +90° in KiCad Y-down maps (dx,
        // dy) -> (dy, -dx) = (0, +0.825 mm).
        assert_eq!(
            rotated_pad.position,
            Some(Vector2 {
                x_nm: 50_000_000,
                y_nm: 50_825_000,
            })
        );
    }

    #[test]
    fn footprint_transforms_convert_non_orthogonal_rects_and_preserve_local_zone_outlines() {
        let rect = BoardGraphicShape {
            shape: Some(GraphicShape {
                geometry: Some(Geometry::Rectangle(GraphicRectangleAttributes {
                    top_left: Some(Vector2 {
                        x_nm: 1_000_000,
                        y_nm: -1_000_000,
                    }),
                    bottom_right: Some(Vector2 {
                        x_nm: 3_000_000,
                        y_nm: 1_000_000,
                    }),
                    ..Default::default()
                })),
                ..Default::default()
            }),
            ..Default::default()
        };
        let textbox = BoardTextBox {
            textbox: Some(TextBox {
                top_left: Some(Vector2 {
                    x_nm: 2_000_000,
                    y_nm: -1_000_000,
                }),
                bottom_right: Some(Vector2 {
                    x_nm: 6_000_000,
                    y_nm: 1_000_000,
                }),
                attributes: Some(TextAttributes {
                    angle: Some(Angle { value_degrees: 0.0 }),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        };
        let table = Table {
            cells: vec![TableCell {
                text_box: Some(textbox.clone()),
                ..Default::default()
            }],
            ..Default::default()
        };
        let dim = Dimension {
            dimension_style: Some(DimensionStyle::Aligned(AlignedDimensionAttributes {
                start: Some(Vector2 {
                    x_nm: 1_000_000,
                    y_nm: 0,
                }),
                end: Some(Vector2 {
                    x_nm: 3_000_000,
                    y_nm: 0,
                }),
                ..Default::default()
            })),
            ..Default::default()
        };
        let local_outline = PolySet {
            polygons: vec![PolygonWithHoles {
                outline: Some(PolyLine {
                    nodes: vec![PolyLineNode {
                        geometry: Some(poly_line_node::Geometry::Point(Vector2 {
                            x_nm: 100_000,
                            y_nm: 200_000,
                        })),
                    }],
                    closed: true,
                }),
                holes: Vec::new(),
            }],
        };
        let filled = PolySet {
            polygons: vec![PolygonWithHoles {
                outline: Some(PolyLine {
                    nodes: vec![PolyLineNode {
                        geometry: Some(poly_line_node::Geometry::Point(Vector2 {
                            x_nm: 1_000_000,
                            y_nm: 0,
                        })),
                    }],
                    closed: true,
                }),
                holes: Vec::new(),
            }],
        };
        let zone = Zone {
            outline: Some(local_outline.clone()),
            filled_polygons: vec![ZoneFilledPolygons {
                shapes: Some(filled),
                ..Default::default()
            }],
            ..Default::default()
        };

        let fp = FootprintInstance {
            position: Some(Vector2 { x_nm: 0, y_nm: 0 }),
            definition: Some(Footprint {
                items: vec![
                    Any::from_msg(&rect).expect("rect"),
                    Any::from_msg(&textbox).expect("textbox"),
                    Any::from_msg(&table).expect("table"),
                    Any::from_msg(&dim).expect("dim"),
                    Any::from_msg(&zone).expect("zone"),
                ],
                ..Default::default()
            }),
            ..Default::default()
        };

        let fp = translate_footprint(
            fp,
            &Vector2 {
                x_nm: 10_000_000,
                y_nm: 20_000_000,
            },
        )
        .expect("translate");
        let fp = rotate_footprint(fp, 45.0).expect("rotate 45");

        let items = &fp.definition.as_ref().expect("def").items;
        let rot_shape: BoardGraphicShape = items[0].to_msg().expect("shape");
        assert!(matches!(
            rot_shape.shape.and_then(|s| s.geometry),
            Some(Geometry::Polygon(_))
        ));

        let rot_tb: BoardTextBox = items[1].to_msg().expect("textbox");
        let tb = rot_tb.textbox.expect("inner textbox");
        let tl = tb.top_left.expect("tl");
        let br = tb.bottom_right.expect("br");
        assert!(tl.x_nm < br.x_nm && tl.y_nm < br.y_nm);
        assert_eq!(
            tb.attributes.and_then(|a| a.angle).map(|a| a.value_degrees),
            Some(45.0)
        );

        let rot_table: Table = items[2].to_msg().expect("table");
        assert_eq!(
            rot_table.cells[0]
                .text_box
                .as_ref()
                .and_then(|b| b.textbox.as_ref())
                .and_then(|t| t.attributes.as_ref())
                .and_then(|a| a.angle)
                .map(|a| a.value_degrees),
            Some(45.0)
        );

        let rot_dim: Dimension = items[3].to_msg().expect("dim");
        assert!(matches!(
            rot_dim.dimension_style,
            Some(DimensionStyle::Aligned(_))
        ));

        let rot_zone: Zone = items[4].to_msg().expect("zone");
        assert_eq!(rot_zone.outline, Some(local_outline));
        let moved_filled = rot_zone.filled_polygons[0]
            .shapes
            .as_ref()
            .expect("filled shapes");
        assert_ne!(
            moved_filled.polygons[0]
                .outline
                .as_ref()
                .expect("outline")
                .nodes[0]
                .geometry,
            Some(poly_line_node::Geometry::Point(Vector2 {
                x_nm: 1_000_000,
                y_nm: 0,
            }))
        );
    }

    #[test]
    fn footprint_transforms_reject_corrupt_child_items() {
        let corrupt_pad = Any {
            type_url: Pad::type_url(),
            value: vec![0xff, 0xff, 0xff],
        };
        let original = FootprintInstance {
            position: Some(Vector2 {
                x_nm: 10_000_000,
                y_nm: 20_000_000,
            }),
            orientation: Some(Angle { value_degrees: 0.0 }),
            definition: Some(Footprint {
                items: vec![corrupt_pad],
                ..Default::default()
            }),
            ..Default::default()
        };

        assert!(matches!(
            translate_footprint(
                original.clone(),
                &Vector2 {
                    x_nm: 50_000_000,
                    y_nm: 60_000_000,
                }
            ),
            Err(Error::InvalidArgument(_))
        ));
        assert!(matches!(
            rotate_footprint(original, 90.0),
            Err(Error::InvalidArgument(_))
        ));

        let unknown_child = FootprintInstance {
            position: Some(Vector2 { x_nm: 0, y_nm: 0 }),
            definition: Some(Footprint {
                items: vec![Any {
                    type_url: "type.googleapis.com/kiapi.board.types.FutureItem".into(),
                    value: Vec::new(),
                }],
                ..Default::default()
            }),
            ..Default::default()
        };
        assert!(matches!(
            translate_footprint(
                unknown_child.clone(),
                &Vector2 {
                    x_nm: 1_000_000,
                    y_nm: 0,
                }
            ),
            Err(Error::InvalidArgument(_))
        ));
        assert!(matches!(
            rotate_footprint(unknown_child, 90.0),
            Err(Error::InvalidArgument(_))
        ));

        let with_group_body_and_image = FootprintInstance {
            position: Some(Vector2 { x_nm: 0, y_nm: 0 }),
            definition: Some(Footprint {
                items: vec![
                    Any::from_msg(&Group {
                        name: "silk".into(),
                        ..Default::default()
                    })
                    .expect("group"),
                    Any::from_msg(&Body3D::default()).expect("body3d"),
                    Any::from_msg(&ReferenceImage {
                        position: Some(Vector2 {
                            x_nm: 1_000_000,
                            y_nm: 0,
                        }),
                        orientation: Some(Angle { value_degrees: 0.0 }),
                        ..Default::default()
                    })
                    .expect("reference image"),
                ],
                ..Default::default()
            }),
            ..Default::default()
        };
        let moved = translate_footprint(
            with_group_body_and_image,
            &Vector2 {
                x_nm: 5_000_000,
                y_nm: 2_000_000,
            },
        )
        .expect("translate footprint with Group, Body3D, and ReferenceImage");
        let rotated = rotate_footprint(moved, 90.0)
            .expect("rotate footprint with Group, Body3D, and ReferenceImage");
        let img: ReferenceImage = rotated.definition.as_ref().expect("def").items[2]
            .to_msg()
            .expect("unpack reference image");
        assert_eq!(
            img.position,
            Some(Vector2 {
                x_nm: 5_000_000,
                y_nm: 1_000_000,
            })
        );
        assert_eq!(img.orientation.map(|a| a.value_degrees), Some(90.0));
    }

    #[test]
    fn rotating_footprint_does_not_fabricate_missing_pad_stack_or_text_attributes() {
        let pad_without_stack = Pad {
            position: Some(Vector2 {
                x_nm: 1_000_000,
                y_nm: 0,
            }),
            pad_stack: None,
            ..Default::default()
        };
        let text_without_attrs = BoardText {
            text: Some(Text {
                position: Some(Vector2 {
                    x_nm: 2_000_000,
                    y_nm: 0,
                }),
                attributes: None,
                ..Default::default()
            }),
            ..Default::default()
        };
        let box_without_attrs = BoardTextBox {
            textbox: Some(TextBox {
                top_left: Some(Vector2 {
                    x_nm: 1_000_000,
                    y_nm: -500_000,
                }),
                bottom_right: Some(Vector2 {
                    x_nm: 3_000_000,
                    y_nm: 500_000,
                }),
                attributes: None,
                ..Default::default()
            }),
            ..Default::default()
        };
        let fp = FootprintInstance {
            position: Some(Vector2 { x_nm: 0, y_nm: 0 }),
            definition: Some(Footprint {
                items: vec![
                    Any::from_msg(&pad_without_stack).expect("pad"),
                    Any::from_msg(&text_without_attrs).expect("text"),
                    Any::from_msg(&box_without_attrs).expect("textbox"),
                ],
                ..Default::default()
            }),
            ..Default::default()
        };

        let rotated = rotate_footprint(fp, 90.0).expect("rotate footprint");
        let items = &rotated.definition.as_ref().expect("def").items;
        let rot_pad: Pad = items[0].to_msg().expect("pad");
        let rot_text: BoardText = items[1].to_msg().expect("text");
        let rot_box: BoardTextBox = items[2].to_msg().expect("textbox");
        assert!(rot_pad.pad_stack.is_none());
        assert!(rot_text.text.expect("text").attributes.is_none());
        assert!(rot_box.textbox.expect("textbox").attributes.is_none());
    }
}
