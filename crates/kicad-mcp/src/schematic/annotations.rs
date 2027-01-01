//! Schematic wire segments, net labels, markers, and free text annotations.

use anyhow::{Result, bail, ensure};
use kicad_ipc_client::geometry;
use kicad_ipc_proto as proto;
use prost::Name;
use prost_types::Any;
use proto::kiapi::{
    common::types::{Angle, DocumentType, HorizontalAlignment, Text, TextAttributes, Vector2},
    schematic::types::{
        GlobalLabel, HierarchicalLabel, Junction, LocalLabel, NoConnectMarker, SchematicLabelShape,
        SchematicLabelSpinStyle, SchematicLine, SchematicLineType, SchematicText,
    },
};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{PointMm, Session, kiid_str, rounded_mm, session::items_json, text};

/// Schematic wire segment (`start_mm` + `end_mm`) or polyline (`points_mm`).
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct WireSegmentSpec {
    /// Segment start in mm (paired with `end_mm`).
    start_mm: Option<PointMm>,
    /// Segment end in mm (paired with `start_mm`).
    end_mm: Option<PointMm>,
    /// Ordered polyline waypoints in mm (`>= 2` points).
    points_mm: Option<Vec<PointMm>>,
}

#[derive(Debug, Clone, Copy, Default, Deserialize, serde::Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
#[schemars(inline)]
enum TextAlign {
    #[default]
    Left,
    Center,
    Right,
}

impl TextAlign {
    const fn to_proto(self) -> HorizontalAlignment {
        match self {
            Self::Left => HorizontalAlignment::HaLeft,
            Self::Center => HorizontalAlignment::HaCenter,
            Self::Right => HorizontalAlignment::HaRight,
        }
    }
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(inline, extend("oneOf" = text::content_choices()))]
pub(crate) struct SchematicTextSpec {
    #[schemars(description = text::TEXT_DESCRIPTION, regex(pattern = text::HAS_CONTENT))]
    text: Option<String>,
    #[schemars(description = text::LINES_DESCRIPTION, transform = text::lines_schema)]
    lines: Option<Vec<String>>,
    /// Anchor X in mm.
    x_mm: f64,
    /// Anchor Y in mm.
    y_mm: f64,
    /// Character size in mm (default `1.27`).
    size_mm: Option<f64>,
    /// Rotation angle in degrees (default `0`).
    angle_deg: Option<f64>,
    /// Horizontal alignment at the anchor.
    #[serde(default)]
    align: TextAlign,
    /// Bold style (default `false`).
    bold: Option<bool>,
    /// Italic style (default `false`).
    italic: Option<bool>,
}

/// Schematic net label scope.
#[derive(Debug, Clone, Copy, Default, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum LabelKind {
    /// Sheet-local net label.
    #[default]
    Local,
    /// Design-wide global net label.
    Global,
    /// Hierarchical sheet port label.
    Hierarchical,
}

/// Schematic net label orientation relative to its anchor point.
#[derive(Debug, Clone, Copy, Default, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum LabelDirection {
    /// Text extends right from anchor (`SLSS_RIGHT`, default).
    #[default]
    Right,
    /// Text extends up from anchor (`SLSS_UP`).
    Up,
    /// Text extends left from anchor (`SLSS_LEFT`).
    Left,
    /// Text extends down from anchor (`SLSS_BOTTOM`).
    Down,
}

impl LabelDirection {
    const fn to_proto(self) -> SchematicLabelSpinStyle {
        match self {
            Self::Right => SchematicLabelSpinStyle::SlssRight,
            Self::Up => SchematicLabelSpinStyle::SlssUp,
            Self::Left => SchematicLabelSpinStyle::SlssLeft,
            Self::Down => SchematicLabelSpinStyle::SlssBottom,
        }
    }
}

/// Border shape for global and hierarchical schematic labels.
#[derive(Debug, Clone, Copy, Default, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum LabelShape {
    /// Input arrow (`SLSH_INPUT`, default).
    #[default]
    Input,
    /// Output arrow (`SLSH_OUTPUT`).
    Output,
    /// Bidirectional diamond (`SLSH_BIDI`).
    Bidirectional,
    /// Tri-state diamond (`SLSH_TRISTATE`).
    TriState,
    /// Passive rectangle (`SLSH_PASSIVE`).
    Passive,
}

impl LabelShape {
    const fn to_proto(self) -> SchematicLabelShape {
        match self {
            Self::Input => SchematicLabelShape::SlshInput,
            Self::Output => SchematicLabelShape::SlshOutput,
            Self::Bidirectional => SchematicLabelShape::SlshBidi,
            Self::TriState => SchematicLabelShape::SlshTristate,
            Self::Passive => SchematicLabelShape::SlshPassive,
        }
    }
}

/// Schematic net label specification.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct LabelSpec {
    /// Net label text (e.g. `VDD_3V3`).
    text: String,
    /// Anchor X in mm.
    x_mm: f64,
    /// Anchor Y in mm.
    y_mm: f64,
    /// Label scope: `local`, `global`, or `hierarchical` (default `local`).
    #[serde(default)]
    kind: LabelKind,
    /// Label orientation: `right`, `up`, `left`, or `down` (default `right`).
    #[serde(default)]
    direction: LabelDirection,
    /// Border shape for `global`/`hierarchical` labels (default `input`).
    #[serde(default)]
    shape: LabelShape,
    /// Text size in mm (default `1.27`).
    size_mm: Option<f64>,
}

impl Session {
    /// Creates one or more schematic electrical wire segments (including
    /// multi-point polylines) in a single `CreateItems` IPC request.
    pub(crate) fn sch_add_wires(
        &mut self,
        handle: &str,
        wires: &[WireSegmentSpec],
        verbose: bool,
    ) -> Result<Value> {
        self.write_gate()?;
        ensure!(!wires.is_empty(), "wires must contain at least one segment");
        let doc = self.require_document(handle, DocumentType::DoctypeSchematic)?;

        let mut payloads = Vec::with_capacity(wires.len());
        for wire in wires {
            let pairs = expand_wire_segments(wire)?;
            for (start, end) in pairs {
                let line = SchematicLine {
                    start: Some(start),
                    end: Some(end),
                    r#type: SchematicLineType::SltWire as i32,
                    ..Default::default()
                };
                payloads.push(Any::from_msg(&line)?);
            }
        }

        let created = self.client()?.create_items(&doc, payloads, None)?;
        if verbose {
            return items_json(&created);
        }
        let mut summaries = Vec::with_capacity(created.len());
        for item in &created {
            let line: SchematicLine = item.to_msg()?;
            let s = line.start.unwrap_or_default();
            let e = line.end.unwrap_or_default();
            summaries.push(json!({
                "id": kiid_str(line.id.as_ref()),
                "start_mm": {
                    "x_mm": rounded_mm(s.x_nm),
                    "y_mm": rounded_mm(s.y_nm),
                },
                "end_mm": {
                    "x_mm": rounded_mm(e.x_nm),
                    "y_mm": rounded_mm(e.y_nm),
                },
            }));
        }
        Ok(Value::Array(summaries))
    }

    /// Creates one or more schematic net labels (`local`, `global`, or
    /// `hierarchical`) in a single `CreateItems` IPC request.
    pub(crate) fn sch_add_labels(
        &mut self,
        handle: &str,
        labels: &[LabelSpec],
        verbose: bool,
    ) -> Result<Value> {
        self.write_gate()?;
        ensure!(!labels.is_empty(), "labels must contain at least one label");
        let doc = self.require_document(handle, DocumentType::DoctypeSchematic)?;

        let mut payloads = Vec::with_capacity(labels.len());
        for spec in labels {
            ensure!(!spec.text.trim().is_empty(), "label text must be non-empty");
            let position = geometry::vector2_mm(spec.x_mm, spec.y_mm)?;
            let size_mm = spec.size_mm.unwrap_or(1.27);
            ensure!(size_mm > 0.0, "label size_mm must be positive");
            let spin = spec.direction.to_proto();
            let shape = spec.shape.to_proto();
            let text = Text {
                text: spec.text.clone(),
                attributes: Some(TextAttributes {
                    size: Some(geometry::vector2_mm(size_mm, size_mm)?),
                    ..Default::default()
                }),
                ..Default::default()
            };

            let any = match spec.kind {
                LabelKind::Local => Any::from_msg(&LocalLabel {
                    position: Some(position),
                    text: Some(text),
                    spin_style: spin as i32,
                    ..Default::default()
                })?,
                LabelKind::Global => Any::from_msg(&GlobalLabel {
                    position: Some(position),
                    text: Some(text),
                    spin_style: spin as i32,
                    shape: shape as i32,
                    ..Default::default()
                })?,
                LabelKind::Hierarchical => Any::from_msg(&HierarchicalLabel {
                    position: Some(position),
                    text: Some(text),
                    spin_style: spin as i32,
                    shape: shape as i32,
                    ..Default::default()
                })?,
            };
            payloads.push(any);
        }

        let created = self.client()?.create_items(&doc, payloads, None)?;
        if verbose {
            return items_json(&created);
        }
        let mut summaries = Vec::with_capacity(created.len());
        for item in &created {
            summaries.push(summarize_label(item)?);
        }
        Ok(Value::Array(summaries))
    }

    /// Creates wire junction dots and/or no-connect (`X`) markers in a single
    /// `CreateItems` IPC request.
    pub(crate) fn sch_add_markers(
        &mut self,
        handle: &str,
        junctions: &[PointMm],
        no_connects: &[PointMm],
        verbose: bool,
    ) -> Result<Value> {
        self.write_gate()?;
        ensure!(
            !junctions.is_empty() || !no_connects.is_empty(),
            "provide at least one junction or no_connect coordinate"
        );
        let doc = self.require_document(handle, DocumentType::DoctypeSchematic)?;

        let mut payloads = Vec::with_capacity(junctions.len().saturating_add(no_connects.len()));
        for pt in junctions {
            payloads.push(Any::from_msg(&Junction {
                position: Some(geometry::vector2_mm(pt.x_mm, pt.y_mm)?),
                ..Default::default()
            })?);
        }
        for pt in no_connects {
            payloads.push(Any::from_msg(&NoConnectMarker {
                position: Some(geometry::vector2_mm(pt.x_mm, pt.y_mm)?),
                ..Default::default()
            })?);
        }

        let created = self.client()?.create_items(&doc, payloads, None)?;
        if verbose {
            return items_json(&created);
        }
        let mut summaries = Vec::with_capacity(created.len());
        for item in &created {
            summaries.push(summarize_marker(item)?);
        }
        Ok(Value::Array(summaries))
    }

    /// Creates one or more schematic text annotations in a single `CreateItems`
    /// IPC request.
    pub(crate) fn sch_add_texts(
        &mut self,
        handle: &str,
        texts: &[SchematicTextSpec],
        verbose: bool,
    ) -> Result<Value> {
        self.write_gate()?;
        ensure!(
            !texts.is_empty(),
            "texts must contain at least one text item"
        );
        let doc = self.require_document(handle, DocumentType::DoctypeSchematic)?;

        let mut payloads = Vec::with_capacity(texts.len());
        for spec in texts {
            let item = build_schematic_text(spec)?;
            payloads.push(Any::from_msg(&item)?);
        }

        let created = self.client()?.create_items(&doc, payloads, None)?;
        if verbose {
            return items_json(&created);
        }
        let mut summaries = Vec::with_capacity(created.len());
        for item in &created {
            let st: SchematicText = item.to_msg()?;
            let text_obj = st.text.as_ref();
            let pos = text_obj.and_then(|t| t.position).unwrap_or_default();
            let attrs = text_obj.and_then(|t| t.attributes.as_ref());
            let size_mm = attrs
                .and_then(|a| a.size)
                .map(|sz| rounded_mm(sz.y_nm))
                .unwrap_or(1.27);
            let angle_deg = attrs.and_then(|a| a.angle).map_or(0.0, |a| a.value_degrees);
            summaries.push(json!({
                "id": kiid_str(st.id.as_ref()),
                "text": text_obj.map(|t| t.text.as_str()).unwrap_or(""),
                "x_mm": rounded_mm(pos.x_nm),
                "y_mm": rounded_mm(pos.y_nm),
                "size_mm": size_mm,
                "angle_deg": angle_deg,
            }));
        }
        Ok(Value::Array(summaries))
    }
}

fn build_schematic_text(spec: &SchematicTextSpec) -> Result<SchematicText> {
    let text = text::resolve_content(
        spec.text.as_deref(),
        spec.lines.as_deref(),
        "schematic text",
    )?;
    let size_mm = spec.size_mm.unwrap_or(1.27);
    ensure!(
        size_mm.is_finite() && size_mm > 0.0,
        "size_mm must be positive"
    );
    if let Some(deg) = spec.angle_deg {
        ensure!(deg.is_finite(), "angle_deg must be finite, got {deg}");
    }
    let angle = spec
        .angle_deg
        .filter(|&a| a != 0.0)
        .map(|value_degrees| Angle { value_degrees });
    Ok(SchematicText {
        text: Some(Text {
            text,
            position: Some(geometry::vector2_mm(spec.x_mm, spec.y_mm)?),
            attributes: Some(TextAttributes {
                size: Some(geometry::vector2_mm(size_mm, size_mm)?),
                angle,
                horizontal_alignment: spec.align.to_proto() as i32,
                bold: spec.bold.unwrap_or(false),
                italic: spec.italic.unwrap_or(false),
                multiline: true,
                ..Default::default()
            }),
            ..Default::default()
        }),
        ..Default::default()
    })
}

fn expand_wire_segments(wire: &WireSegmentSpec) -> Result<Vec<(Vector2, Vector2)>> {
    match (wire.start_mm, wire.end_mm, wire.points_mm.as_deref()) {
        (Some(start_pt), Some(end_pt), None) => {
            let start = geometry::vector2_mm(start_pt.x_mm, start_pt.y_mm)?;
            let end = geometry::vector2_mm(end_pt.x_mm, end_pt.y_mm)?;
            ensure!(
                start != end,
                "wire requires two distinct endpoints (got ({}, {}))",
                start_pt.x_mm,
                start_pt.y_mm
            );
            Ok(vec![(start, end)])
        }
        (None, None, Some(points)) => {
            ensure!(
                points.len() >= 2,
                "wire points_mm requires at least 2 waypoints"
            );
            let mut segments = Vec::with_capacity(points.len().saturating_sub(1));
            for &[p1, p2] in points.array_windows() {
                let start = geometry::vector2_mm(p1.x_mm, p1.y_mm)?;
                let end = geometry::vector2_mm(p2.x_mm, p2.y_mm)?;
                ensure!(
                    start != end,
                    "wire points_mm contains duplicate consecutive waypoint ({}, {})",
                    p1.x_mm,
                    p1.y_mm
                );
                segments.push((start, end));
            }
            Ok(segments)
        }
        _ => bail!("each wire must provide either start_mm + end_mm OR points_mm (>= 2 points)"),
    }
}

fn summarize_label(item: &Any) -> Result<Value> {
    let type_name = proto::parse_any_type_name(&item.type_url)?;
    if type_name == LocalLabel::full_name() {
        let lbl: LocalLabel = item.to_msg()?;
        let pos = lbl.position.unwrap_or_default();
        return Ok(json!({
            "id": kiid_str(lbl.id.as_ref()),
            "kind": "local",
            "text": lbl.text.as_ref().map(|t| t.text.as_str()).unwrap_or(""),
            "x_mm": rounded_mm(pos.x_nm),
            "y_mm": rounded_mm(pos.y_nm),
            "spin_style": lbl.spin_style().as_str_name(),
        }));
    }
    if type_name == GlobalLabel::full_name() {
        let lbl: GlobalLabel = item.to_msg()?;
        let pos = lbl.position.unwrap_or_default();
        return Ok(json!({
            "id": kiid_str(lbl.id.as_ref()),
            "kind": "global",
            "text": lbl.text.as_ref().map(|t| t.text.as_str()).unwrap_or(""),
            "x_mm": rounded_mm(pos.x_nm),
            "y_mm": rounded_mm(pos.y_nm),
            "spin_style": lbl.spin_style().as_str_name(),
            "shape": lbl.shape().as_str_name(),
        }));
    }
    if type_name == HierarchicalLabel::full_name() {
        let lbl: HierarchicalLabel = item.to_msg()?;
        let pos = lbl.position.unwrap_or_default();
        return Ok(json!({
            "id": kiid_str(lbl.id.as_ref()),
            "kind": "hierarchical",
            "text": lbl.text.as_ref().map(|t| t.text.as_str()).unwrap_or(""),
            "x_mm": rounded_mm(pos.x_nm),
            "y_mm": rounded_mm(pos.y_nm),
            "spin_style": lbl.spin_style().as_str_name(),
            "shape": lbl.shape().as_str_name(),
        }));
    }
    Ok(proto::decode_any_to_item_json(item)?)
}

fn summarize_marker(item: &Any) -> Result<Value> {
    let type_name = proto::parse_any_type_name(&item.type_url)?;
    if type_name == Junction::full_name() {
        let j: Junction = item.to_msg()?;
        let pos = j.position.unwrap_or_default();
        return Ok(json!({
            "id": kiid_str(j.id.as_ref()),
            "kind": "junction",
            "x_mm": rounded_mm(pos.x_nm),
            "y_mm": rounded_mm(pos.y_nm),
        }));
    }
    if type_name == NoConnectMarker::full_name() {
        let nc: NoConnectMarker = item.to_msg()?;
        let pos = nc.position.unwrap_or_default();
        return Ok(json!({
            "id": kiid_str(nc.id.as_ref()),
            "kind": "no_connect",
            "x_mm": rounded_mm(pos.x_nm),
            "y_mm": rounded_mm(pos.y_nm),
        }));
    }
    Ok(proto::decode_any_to_item_json(item)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expand_wire_segments_supports_single_and_polyline_and_rejects_ambiguous() {
        let single = WireSegmentSpec {
            start_mm: Some(PointMm {
                x_mm: 0.0,
                y_mm: 0.0,
            }),
            end_mm: Some(PointMm {
                x_mm: 5.08,
                y_mm: 0.0,
            }),
            points_mm: None,
        };
        assert_eq!(expand_wire_segments(&single).expect("single").len(), 1);

        let poly = WireSegmentSpec {
            start_mm: None,
            end_mm: None,
            points_mm: Some(vec![
                PointMm {
                    x_mm: 0.0,
                    y_mm: 0.0,
                },
                PointMm {
                    x_mm: 5.08,
                    y_mm: 0.0,
                },
                PointMm {
                    x_mm: 5.08,
                    y_mm: 2.54,
                },
            ]),
        };
        assert_eq!(expand_wire_segments(&poly).expect("poly").len(), 2);

        let ambiguous = WireSegmentSpec {
            start_mm: Some(PointMm {
                x_mm: 0.0,
                y_mm: 0.0,
            }),
            end_mm: Some(PointMm {
                x_mm: 2.54,
                y_mm: 0.0,
            }),
            points_mm: Some(vec![
                PointMm {
                    x_mm: 0.0,
                    y_mm: 0.0,
                },
                PointMm {
                    x_mm: 2.54,
                    y_mm: 0.0,
                },
            ]),
        };
        assert!(expand_wire_segments(&ambiguous).is_err());
    }

    #[test]
    fn build_schematic_text_enables_multiline_and_normalizes_line_endings() {
        let spec = serde_json::from_value(json!({
            "text": "Line 1\r\nLine 2\rLine 3", "lines": null,
            "x_mm": 10.16, "y_mm": 20.32, "size_mm": 1.5,
            "angle_deg": 90.0, "align": "center", "bold": true, "italic": false,
        }))
        .expect("schematic text permits a null alternative");
        let built = build_schematic_text(&spec).expect("valid multiline schematic text");
        let text = built.text.expect("inner text");
        assert_eq!(text.text, "Line 1\nLine 2\nLine 3");
        let attrs = text.attributes.expect("attributes");
        assert!(attrs.multiline);
        assert!(attrs.bold);
        assert!(!attrs.italic);
        assert_eq!(
            attrs.horizontal_alignment,
            HorizontalAlignment::HaCenter as i32
        );
        assert_eq!(attrs.angle.expect("angle").value_degrees, 90.0);

        let lines = serde_json::from_value(json!({
            "text": null, "lines": ["Row 1", "Row 2"], "x_mm": 10.16, "y_mm": 20.32,
        }))
        .expect("schematic text also accepts lines alone");
        let from_lines = build_schematic_text(&lines).expect("valid lines schematic text");
        assert_eq!(from_lines.text.expect("inner text").text, "Row 1\nRow 2");

        let empty = SchematicTextSpec {
            text: Some(String::new()),
            ..spec
        };
        assert!(build_schematic_text(&empty).is_err());

        let both = SchematicTextSpec {
            text: Some("A".into()),
            ..lines
        };
        assert!(build_schematic_text(&both).is_err());
    }
}
