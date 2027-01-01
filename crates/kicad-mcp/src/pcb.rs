//! High-level PCB layout, batched routing, coupled differential pairs, copper
//! zones, DRC, native DFM geometry auditing, and manufacturing export
//! operations on [`crate::Session`].

use std::{collections::HashSet, time::Duration};

use anyhow::{Context, Result, ensure};
use kicad_ipc_client::geometry;
use kicad_ipc_proto as proto;
use prost::Name;
use prost_types::Any;
use proto::kiapi::{
    board::{
        commands::BoardBoundingBoxMode,
        types::{
            BoardGraphicShape, BoardLayer, BoardText, FootprintInstance, Net, Pad, PadType, Track,
            Via, ViaType, Zone, zone::Settings,
        },
    },
    common::{
        commands::{AnnotationMatchMode, ForwardAnnotationSettings},
        types::{
            Angle, Box2, DocumentSpecifier, DocumentType, KiCadObjectType, Text, TextAttributes,
            graphic_shape::Geometry,
        },
    },
};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{Session, default_true, kiid_str, rounded_mm, session::items_json, text};

mod audit;
mod drc;
mod export;
mod footprints;
mod routing;
mod rules;
mod segment;
mod zones;

pub(crate) use audit::GeometryAuditRequest;
pub(crate) use drc::PcbDrcRequest;
pub(crate) use export::PcbExportRequest;
use footprints::summarize_footprint;
pub(crate) use footprints::{FlipDirection, FootprintMoveSpec, PlaceFootprintSpec};
pub(crate) use routing::{DiffPairRequest, TrackSpec, ViaSpec};
pub(crate) use rules::BoardDesignRulesUpdateRequest;
pub(crate) use zones::{BoardOutlineRequest, KeepoutZoneRequest, ZoneRequest};

#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(inline, extend("oneOf" = text::content_choices()))]
pub(crate) struct BoardTextSpec {
    #[schemars(description = text::TEXT_DESCRIPTION, regex(pattern = text::HAS_CONTENT))]
    text: Option<String>,
    #[schemars(description = text::LINES_DESCRIPTION, transform = text::lines_schema)]
    lines: Option<Vec<String>>,
    /// Anchor X in mm.
    x_mm: f64,
    /// Anchor Y in mm.
    y_mm: f64,
    /// Defaults to `BL_F_SilkS`.
    layer: Option<String>,
    /// Character size in mm (default `1.0`).
    size_mm: Option<f64>,
    /// Stroke thickness in mm (default `0.15`).
    thickness_mm: Option<f64>,
    /// Degrees (default 0). KiCad 11.0.0-rc1 IPC ignores rotation on save.
    angle_deg: Option<f64>,
    /// Mirror horizontally (default true on back layers only).
    mirrored: Option<bool>,
}

/// Forward-annotation component matching strategy.
#[derive(Debug, Clone, Copy, Default, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum SyncMatchMode {
    /// Match by KiCad UUID.
    #[default]
    Uuid,
    /// Match by reference designator (re-link footprints).
    Reference,
}

/// Request payload for forward-annotating a PCB from an open schematic.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct BoardSyncRequest {
    /// Active PCB handle.
    handle: String,
    /// Active schematic handle in the same project.
    schematic_handle: String,
    /// Component matching mode: `uuid` or `reference` (default `uuid`).
    #[serde(default)]
    match_mode: SyncMatchMode,
    /// Remove board footprints absent from the schematic (default `false`).
    #[serde(default)]
    delete_extra_footprints: bool,
    /// Update existing footprints from libraries (default `true`).
    #[serde(default = "default_true")]
    update_footprints: bool,
    /// Update footprint fields from the schematic (default `true`).
    #[serde(default = "default_true")]
    update_fields: bool,
    /// Remove board footprint fields absent from the schematic (default
    /// `false`).
    #[serde(default)]
    remove_extra_fields: bool,
    /// Transfer schematic groups onto the board (default `true`).
    #[serde(default = "default_true")]
    transfer_groups: bool,
    /// Allow updating locked footprints (default `false`).
    #[serde(default)]
    override_locks: bool,
    /// Preview changes without mutating the board (default `false`).
    #[serde(default)]
    dry_run: bool,
    /// Include full KiCad sync report text (default `false`; always included on
    /// dry-run/warnings/errors).
    #[serde(default)]
    verbose: bool,
}

impl Session {
    /// Returns a compact summary of the PCB: copper layer count, enabled
    /// layers, board outline bounds, footprints, net count, and track/via/zone
    /// counts.
    pub(crate) fn pcb_summary(&mut self, handle: &str) -> Result<Value> {
        let board = self.require_document(handle, DocumentType::DoctypePcb)?;
        let layers_info = self.client()?.board_enabled_layers(&board)?;
        let nets = self.client()?.board_nets(&board, &[])?;
        let board_bounds = self
            .client()?
            .board_bounding_box(&board, BoardBoundingBoxMode::BbbmBoardEdgesOnly)?;
        let items = self.client()?.get_items(
            &board,
            &[
                KiCadObjectType::KotPcbFootprint,
                KiCadObjectType::KotPcbTrace,
                KiCadObjectType::KotPcbVia,
                KiCadObjectType::KotPcbZone,
            ],
        )?;

        let mut footprints = Vec::new();
        let mut track_count: usize = 0;
        let mut via_count: usize = 0;
        let mut zone_count: usize = 0;

        for item in &items {
            let type_name = proto::parse_any_type_name(&item.type_url)?;
            if type_name == FootprintInstance::full_name() {
                let fp: FootprintInstance = item.to_msg()?;
                footprints.push(summarize_footprint(&fp, false, None)?);
            } else if type_name == Track::full_name() {
                track_count = track_count.saturating_add(1);
            } else if type_name == Via::full_name() {
                via_count = via_count.saturating_add(1);
            } else if type_name == Zone::full_name() {
                zone_count = zone_count.saturating_add(1);
            }
        }

        let enabled_layers = layers_info
            .layers
            .iter()
            .filter_map(|&raw| BoardLayer::try_from(raw).ok().map(|l| l.as_str_name()))
            .collect::<Vec<_>>();
        let mut net_names: Vec<String> = nets
            .into_iter()
            .map(|n| n.name)
            .filter(|name| !name.is_empty())
            .collect();
        net_names.sort();

        Ok(json!({
            "handle": handle,
            "copper_layer_count": layers_info.copper_layer_count,
            "enabled_layers": enabled_layers,
            "board_bounds_mm": board_bounds.as_ref().map(summarize_box2_mm).unwrap_or(Value::Null),
            "footprint_count": footprints.len(),
            "footprints": footprints,
            "net_count": net_names.len(),
            "nets": net_names,
            "track_count": track_count,
            "via_count": via_count,
            "zone_count": zone_count,
        }))
    }

    /// Updates the PCB directly from an open schematic in the same project via
    /// KiCad's native forward-annotation command (`UpdateBoardFromSchematic`).
    pub(crate) fn pcb_update_from_sch(&mut self, req: BoardSyncRequest) -> Result<Value> {
        self.write_gate()?;
        let board = self.require_document(&req.handle, DocumentType::DoctypePcb)?;
        let schematic =
            self.require_document(&req.schematic_handle, DocumentType::DoctypeSchematic)?;

        self.ensure_libraries()?;
        let match_mode = match req.match_mode {
            SyncMatchMode::Uuid => AnnotationMatchMode::AmmUuid,
            SyncMatchMode::Reference => AnnotationMatchMode::AmmReference,
        };
        let timeout = self.long_op_timeout(Duration::from_secs(60));
        let result = self.client()?.with_timeout(timeout, |client| {
            client.update_board_from_schematic(
                &board,
                &schematic,
                ForwardAnnotationSettings {
                    match_mode: match_mode as i32,
                    dry_run: req.dry_run,
                    delete_extra_footprints: req.delete_extra_footprints,
                    update_footprints: req.update_footprints,
                    transfer_groups: req.transfer_groups,
                    override_locks: req.override_locks,
                    update_fields: req.update_fields,
                    remove_extra_fields: req.remove_extra_fields,
                },
            )
        })?;
        ensure!(
            result.error_count == 0,
            "forward annotation reported {} error(s):\n{}",
            result.error_count,
            result.report
        );
        let mut out = json!({
            "error_count": result.error_count,
            "warning_count": result.warning_count,
            "new_footprint_count": result.new_footprint_count,
        });
        if (req.verbose || req.dry_run || result.warning_count > 0)
            && let Some(obj) = out.as_object_mut()
        {
            obj.insert("report".to_owned(), Value::String(result.report));
        }
        Ok(out)
    }

    /// Places one or more text items on PCB silkscreen, fabrication, or copper
    /// layers atomically in a single `CreateItems` IPC request.
    pub(crate) fn pcb_add_texts(
        &mut self,
        handle: &str,
        texts: &[BoardTextSpec],
        verbose: bool,
    ) -> Result<Value> {
        self.write_gate()?;
        ensure!(!texts.is_empty(), "texts must contain at least one entry");
        let board = self.require_document(handle, DocumentType::DoctypePcb)?;

        let mut payloads = Vec::with_capacity(texts.len());
        for spec in texts {
            let item = build_board_text(spec)?;
            payloads.push(Any::from_msg(&item)?);
        }

        let created = self.client()?.create_items(&board, payloads, None)?;
        if verbose {
            return items_json(&created);
        }
        let mut summaries = Vec::with_capacity(created.len());
        for raw in &created {
            let txt: BoardText = raw.to_msg()?;
            summaries.push(summarize_board_text(&txt));
        }
        Ok(Value::Array(summaries))
    }

    fn enabled_copper_layers(&mut self, board: &DocumentSpecifier) -> Result<HashSet<BoardLayer>> {
        let enabled = self.client()?.board_enabled_layers(board)?;
        Ok(enabled
            .layers
            .into_iter()
            .filter_map(|raw| BoardLayer::try_from(raw).ok())
            .filter(|&layer| is_copper_layer(layer))
            .collect())
    }
}

fn build_board_text(spec: &BoardTextSpec) -> Result<BoardText> {
    let text = text::resolve_content(spec.text.as_deref(), spec.lines.as_deref(), "board text")?;
    let size_mm = spec.size_mm.unwrap_or(1.0);
    let thickness_mm = spec.thickness_mm.unwrap_or(0.15);
    ensure!(
        size_mm.is_finite() && size_mm > 0.0 && thickness_mm.is_finite() && thickness_mm > 0.0,
        "size_mm and thickness_mm must be positive"
    );
    let layer = parse_board_layer(spec.layer.as_deref().unwrap_or("BL_F_SilkS"))?;
    if let Some(deg) = spec.angle_deg {
        ensure!(deg.is_finite(), "angle_deg must be finite, got {deg}");
    }
    let angle = spec
        .angle_deg
        .filter(|&a| a != 0.0)
        .map(|value_degrees| Angle { value_degrees });
    let mirrored = spec.mirrored.unwrap_or_else(|| is_back_layer(layer));

    Ok(BoardText {
        layer: layer as i32,
        text: Some(Text {
            text,
            position: Some(geometry::vector2_mm(spec.x_mm, spec.y_mm)?),
            attributes: Some(TextAttributes {
                size: Some(geometry::vector2_mm(size_mm, size_mm)?),
                stroke_width: Some(geometry::distance_mm(thickness_mm)?),
                angle,
                mirrored,
                multiline: true,
                ..Default::default()
            }),
            ..Default::default()
        }),
        ..Default::default()
    })
}

fn summarize_board_item(
    item: &Any,
    include_pads: bool,
    enabled_copper: Option<&HashSet<BoardLayer>>,
) -> Result<Value> {
    let type_name = proto::parse_any_type_name(&item.type_url)?;
    if type_name == FootprintInstance::full_name() {
        let fp: FootprintInstance = item.to_msg()?;
        return summarize_footprint(&fp, include_pads, enabled_copper);
    }
    if type_name == Track::full_name() {
        let trk: Track = item.to_msg()?;
        return Ok(summarize_track(&trk));
    }
    if type_name == Via::full_name() {
        let via: Via = item.to_msg()?;
        return Ok(summarize_via(&via));
    }
    if type_name == BoardText::full_name() {
        let txt: BoardText = item.to_msg()?;
        return Ok(summarize_board_text(&txt));
    }
    if type_name == BoardGraphicShape::full_name() {
        let shape: BoardGraphicShape = item.to_msg()?;
        return Ok(summarize_board_outline(&shape));
    }
    if type_name == Zone::full_name() {
        let z: Zone = item.to_msg()?;
        return Ok(summarize_zone(&z));
    }
    Ok(proto::decode_any_to_item_json(item)?)
}

fn summarize_track(trk: &Track) -> Value {
    let start = trk.start.unwrap_or_default();
    let end = trk.end.unwrap_or_default();
    json!({
        "id": kiid_str(trk.id.as_ref()),
        "layer": trk.layer().as_str_name(),
        "net": trk.net.as_ref().map(|n| n.name.as_str()).unwrap_or(""),
        "width_mm": rounded_mm(trk.width.map_or(0, |d| d.value_nm)),
        "start_mm": {
            "x_mm": rounded_mm(start.x_nm),
            "y_mm": rounded_mm(start.y_nm),
        },
        "end_mm": {
            "x_mm": rounded_mm(end.x_nm),
            "y_mm": rounded_mm(end.y_nm),
        },
    })
}

fn summarize_via(via: &Via) -> Value {
    let pos = via.position.unwrap_or_default();
    let size_nm = via
        .pad_stack
        .as_ref()
        .and_then(|ps| ps.copper_layers.first())
        .and_then(|l| l.size)
        .map_or(0, |sz| sz.x_nm.max(sz.y_nm));
    let drill_nm = via
        .pad_stack
        .as_ref()
        .and_then(|ps| ps.drill.as_ref())
        .and_then(|d| d.diameter)
        .map_or(0, |sz| sz.x_nm.max(sz.y_nm));
    json!({
        "id": kiid_str(via.id.as_ref()),
        "net": via.net.as_ref().map(|n| n.name.as_str()).unwrap_or(""),
        "x_mm": rounded_mm(pos.x_nm),
        "y_mm": rounded_mm(pos.y_nm),
        "size_mm": rounded_mm(size_nm),
        "drill_mm": rounded_mm(drill_nm),
    })
}

fn summarize_zone(zone: &Zone) -> Value {
    let layers = zone
        .layers
        .iter()
        .filter_map(|&raw| BoardLayer::try_from(raw).ok().map(|l| l.as_str_name()))
        .collect::<Vec<_>>();
    match zone.settings.as_ref() {
        Some(Settings::RuleAreaSettings(rs)) => json!({
            "id": kiid_str(zone.id.as_ref()),
            "kind": "rule_area",
            "name": zone.name,
            "layers": layers,
            "keepout_copper": rs.keepout_copper,
            "keepout_vias": rs.keepout_vias,
            "keepout_tracks": rs.keepout_tracks,
            "keepout_pads": rs.keepout_pads,
            "keepout_footprints": rs.keepout_footprints,
        }),
        Some(Settings::CopperSettings(cs)) => json!({
            "id": kiid_str(zone.id.as_ref()),
            "net": cs.net.as_ref().map(|n| n.name.as_str()).unwrap_or_default(),
            "layers": layers,
            "priority": zone.priority,
            "clearance_mm": rounded_mm(cs.clearance.map_or(0, |d| d.value_nm)),
            "connection": cs
                .connection
                .as_ref()
                .map(|c| c.zone_connection().as_str_name())
                .unwrap_or("ZCS_UNKNOWN"),
        }),
        None => json!({
            "id": kiid_str(zone.id.as_ref()),
            "net": "",
            "layers": layers,
            "priority": zone.priority,
            "clearance_mm": 0.0,
            "connection": "ZCS_UNKNOWN",
        }),
    }
}

fn summarize_board_outline(shape: &BoardGraphicShape) -> Value {
    let kind = match shape.shape.as_ref().and_then(|s| s.geometry.as_ref()) {
        Some(Geometry::Rectangle(_)) => "rectangle",
        Some(Geometry::Polygon(_)) => "polygon",
        Some(Geometry::Segment(_)) => "segment",
        Some(Geometry::Arc(_)) => "arc",
        Some(Geometry::Circle(_)) => "circle",
        Some(Geometry::Bezier(_)) => "bezier",
        Some(Geometry::Ellipse(_)) => "ellipse",
        Some(Geometry::EllipseArc(_)) => "ellipse_arc",
        None => "unknown",
    };
    json!({
        "id": kiid_str(shape.id.as_ref()),
        "layer": shape.layer().as_str_name(),
        "shape": kind,
    })
}

fn summarize_board_text(txt: &BoardText) -> Value {
    let inner = txt.text.as_ref();
    let pos = inner.and_then(|t| t.position).unwrap_or_default();
    let attrs = inner.and_then(|t| t.attributes.as_ref());
    let size_nm = attrs.and_then(|a| a.size).map_or(0, |s| s.x_nm);
    let angle_deg = attrs.and_then(|a| a.angle).map_or(0.0, |a| a.value_degrees);
    let mirrored = attrs.is_some_and(|a| a.mirrored);
    json!({
        "id": kiid_str(txt.id.as_ref()),
        "text": inner.map(|t| t.text.as_str()).unwrap_or(""),
        "layer": txt.layer().as_str_name(),
        "x_mm": rounded_mm(pos.x_nm),
        "y_mm": rounded_mm(pos.y_nm),
        "size_mm": rounded_mm(size_nm),
        "angle_deg": angle_deg,
        "mirrored": mirrored,
    })
}

fn is_copper_layer(layer: BoardLayer) -> bool {
    let raw = layer as i32;
    (BoardLayer::BlFCu as i32..=BoardLayer::BlBCu as i32).contains(&raw)
}

fn pcb_field_text(field: Option<&proto::kiapi::board::types::Field>) -> String {
    field
        .and_then(|f| f.text.as_ref())
        .and_then(|bt| bt.text.as_ref())
        .map(|t| t.text.clone())
        .unwrap_or_default()
}

fn pad_copper_layers(
    pad: &Pad,
    fallback: BoardLayer,
    enabled_copper: Option<&HashSet<BoardLayer>>,
) -> Vec<BoardLayer> {
    let mut layers = pad
        .pad_stack
        .as_ref()
        .map(|ps| {
            ps.layers
                .iter()
                .filter_map(|&raw| BoardLayer::try_from(raw).ok())
                .filter(|&l| is_copper_layer(l))
                .filter(|l| {
                    enabled_copper.is_none_or(|enabled| enabled.is_empty() || enabled.contains(l))
                })
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    if layers.is_empty()
        && pad.r#type() != PadType::PtNpth
        && matches!(fallback, BoardLayer::BlFCu | BoardLayer::BlBCu)
    {
        layers.push(fallback);
    }
    layers.sort_by_key(|&l| l as i32);
    layers.dedup();
    layers
}

fn via_copper_layers(via: &Via, enabled_copper: Option<&HashSet<BoardLayer>>) -> Vec<BoardLayer> {
    let allowed = |l: &BoardLayer| {
        enabled_copper.is_none_or(|enabled| enabled.is_empty() || enabled.contains(l))
    };
    let mut layers: Vec<BoardLayer> = via
        .pad_stack
        .as_ref()
        .map(|ps| {
            // Prefer explicit layer membership, then the drill's copper span
            // (PST_NORMAL / PST_FRONT_INNER_BACK store template shapes in
            // `copper_layers` rather than every spanned copper layer).
            let mut resolved: Vec<BoardLayer> = ps
                .layers
                .iter()
                .filter_map(|&raw| BoardLayer::try_from(raw).ok())
                .filter(|&l| is_copper_layer(l))
                .filter(allowed)
                .collect();
            if resolved.is_empty()
                && let Some(drill) = ps.drill.as_ref()
            {
                let start = drill.start_layer();
                let end = drill.end_layer();
                if is_copper_layer(start) && is_copper_layer(end) {
                    let lo = (start as i32).min(end as i32);
                    let hi = (start as i32).max(end as i32);
                    resolved = (lo..=hi)
                        .filter_map(|raw| BoardLayer::try_from(raw).ok())
                        .filter(|&l| is_copper_layer(l))
                        .filter(allowed)
                        .collect();
                }
            }
            resolved
        })
        .unwrap_or_default();
    if layers.is_empty() && via.r#type() == ViaType::VtThrough {
        match enabled_copper {
            Some(enabled) if !enabled.is_empty() => layers.extend(enabled.iter().copied()),
            Some(_) => layers.extend([BoardLayer::BlFCu, BoardLayer::BlBCu]),
            None => layers.extend(
                (BoardLayer::BlFCu as i32..=BoardLayer::BlBCu as i32)
                    .filter_map(|raw| BoardLayer::try_from(raw).ok()),
            ),
        }
    }
    if layers.is_empty()
        && let Some(ps) = via.pad_stack.as_ref()
    {
        layers = ps
            .copper_layers
            .iter()
            .map(|cl| cl.layer())
            .filter(|&l| is_copper_layer(l))
            .filter(allowed)
            .collect();
    }
    layers.sort_by_key(|&l| l as i32);
    layers.dedup();
    layers
}

fn is_back_layer(layer: BoardLayer) -> bool {
    matches!(
        layer,
        BoardLayer::BlBCu
            | BoardLayer::BlBSilkS
            | BoardLayer::BlBFab
            | BoardLayer::BlBMask
            | BoardLayer::BlBPaste
            | BoardLayer::BlBCrtYd
            | BoardLayer::BlBAdhes
    )
}

fn parse_board_layer(name: &str) -> Result<BoardLayer> {
    let layer =
        BoardLayer::from_str_name(name).with_context(|| format!("unknown board layer `{name}`"))?;
    ensure!(
        !matches!(
            layer,
            BoardLayer::BlUnknown | BoardLayer::BlUndefined | BoardLayer::BlUnselected
        ),
        "board layer cannot be `{name}`"
    );
    Ok(layer)
}

fn parse_copper_layer(name: &str) -> Result<BoardLayer> {
    let layer = parse_board_layer(name)?;
    ensure!(
        is_copper_layer(layer),
        "expected a copper layer (BL_F_Cu..=BL_B_Cu), got `{name}`"
    );
    Ok(layer)
}

fn resolve_net(nets: &[Net], wanted: &str) -> Result<Net> {
    ensure!(!wanted.trim().is_empty(), "net must be non-empty");
    let trimmed = wanted.trim_start_matches('/');
    ensure!(!trimmed.is_empty(), "net must not be empty or `/`");
    if let Some(exact) = nets.iter().find(|n| n.name == wanted) {
        return Ok(exact.clone());
    }
    let prefixed = format!("/{trimmed}");
    nets.iter()
        .find(|n| n.name == trimmed || n.name == prefixed)
        .cloned()
        .with_context(|| format!("net `{wanted}` not found on board"))
}

fn summarize_box2_mm(bounds: &Box2) -> Value {
    let pos = bounds.position.unwrap_or_default();
    let size = bounds.size.unwrap_or_default();
    let max_x = pos.x_nm.saturating_add(size.x_nm);
    let max_y = pos.y_nm.saturating_add(size.y_nm);
    json!({
        "min_x_mm": rounded_mm(pos.x_nm),
        "min_y_mm": rounded_mm(pos.y_nm),
        "max_x_mm": rounded_mm(max_x),
        "max_y_mm": rounded_mm(max_y),
        "width_mm": rounded_mm(size.x_nm),
        "height_mm": rounded_mm(size.y_nm),
    })
}

#[cfg(test)]
mod tests {
    use proto::kiapi::board::types::PadStack;

    use super::*;

    #[test]
    fn pad_copper_layers_trims_through_hole_pads_to_enabled_board_copper_layers() {
        let all_copper: Vec<i32> = (BoardLayer::BlFCu as i32..=BoardLayer::BlBCu as i32).collect();
        let pad = Pad {
            r#type: PadType::PtPth as i32,
            pad_stack: Some(PadStack {
                layers: all_copper,
                ..Default::default()
            }),
            ..Default::default()
        };
        let two_layer: HashSet<BoardLayer> = [BoardLayer::BlFCu, BoardLayer::BlBCu].into();
        assert_eq!(
            pad_copper_layers(&pad, BoardLayer::BlFCu, Some(&two_layer)),
            vec![BoardLayer::BlFCu, BoardLayer::BlBCu]
        );

        let four_layer: HashSet<BoardLayer> = [
            BoardLayer::BlFCu,
            BoardLayer::BlIn1Cu,
            BoardLayer::BlIn2Cu,
            BoardLayer::BlBCu,
        ]
        .into();
        assert_eq!(
            pad_copper_layers(&pad, BoardLayer::BlFCu, Some(&four_layer)),
            vec![
                BoardLayer::BlFCu,
                BoardLayer::BlIn1Cu,
                BoardLayer::BlIn2Cu,
                BoardLayer::BlBCu,
            ]
        );
    }

    #[test]
    fn via_copper_layers_prefers_drill_span_over_template_copper_layers_and_ignores_unset_drill() {
        use proto::kiapi::board::types::{DrillProperties, PadStackLayer, PadStackType};

        let four_layer: HashSet<BoardLayer> = [
            BoardLayer::BlFCu,
            BoardLayer::BlIn1Cu,
            BoardLayer::BlIn2Cu,
            BoardLayer::BlBCu,
        ]
        .into();

        // PST_NORMAL through-via stores a single BL_F_Cu shape template while
        // its actual span is drill.start_layer..=drill.end_layer.
        let pst_normal_through = Via {
            r#type: ViaType::VtThrough as i32,
            pad_stack: Some(PadStack {
                r#type: PadStackType::PstNormal as i32,
                drill: Some(DrillProperties {
                    start_layer: BoardLayer::BlFCu as i32,
                    end_layer: BoardLayer::BlBCu as i32,
                    ..Default::default()
                }),
                copper_layers: vec![PadStackLayer {
                    layer: BoardLayer::BlFCu as i32,
                    ..Default::default()
                }],
                ..Default::default()
            }),
            ..Default::default()
        };
        assert_eq!(
            via_copper_layers(&pst_normal_through, Some(&four_layer)),
            vec![
                BoardLayer::BlFCu,
                BoardLayer::BlIn1Cu,
                BoardLayer::BlIn2Cu,
                BoardLayer::BlBCu,
            ]
        );
        assert!(via_copper_layers(&pst_normal_through, None).contains(&BoardLayer::BlBCu));

        // PST_NORMAL blind via with F_Cu..In1_Cu drill span must not expand to
        // B_Cu.
        let pst_normal_blind = Via {
            r#type: ViaType::VtBlindBuried as i32,
            pad_stack: Some(PadStack {
                r#type: PadStackType::PstNormal as i32,
                drill: Some(DrillProperties {
                    start_layer: BoardLayer::BlFCu as i32,
                    end_layer: BoardLayer::BlIn1Cu as i32,
                    ..Default::default()
                }),
                copper_layers: vec![PadStackLayer {
                    layer: BoardLayer::BlFCu as i32,
                    ..Default::default()
                }],
                ..Default::default()
            }),
            ..Default::default()
        };
        assert_eq!(
            via_copper_layers(&pst_normal_blind, Some(&four_layer)),
            vec![BoardLayer::BlFCu, BoardLayer::BlIn1Cu]
        );

        // Partial/unset drill endpoints (BL_UNKNOWN paired with BL_In2_Cu) must
        // not fabricate BL_F_Cu..BL_In2_Cu.
        let partial_drill = Via {
            r#type: ViaType::VtBlindBuried as i32,
            pad_stack: Some(PadStack {
                drill: Some(DrillProperties {
                    start_layer: BoardLayer::BlUnknown as i32,
                    end_layer: BoardLayer::BlIn2Cu as i32,
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        };
        assert!(via_copper_layers(&partial_drill, Some(&four_layer)).is_empty());
    }

    #[test]
    fn via_copper_layers_trims_vias_to_enabled_board_copper_layers() {
        use proto::kiapi::board::types::PadStackLayer;

        let via_layer_names = |via: &Via, enabled: &HashSet<BoardLayer>| -> Vec<&'static str> {
            via_copper_layers(via, Some(enabled))
                .into_iter()
                .map(|l| l.as_str_name())
                .collect()
        };

        let all_copper: Vec<i32> = (BoardLayer::BlFCu as i32..=BoardLayer::BlBCu as i32).collect();
        let two_layer: HashSet<BoardLayer> = [BoardLayer::BlFCu, BoardLayer::BlBCu].into();
        let four_layer: HashSet<BoardLayer> = [
            BoardLayer::BlFCu,
            BoardLayer::BlIn1Cu,
            BoardLayer::BlIn2Cu,
            BoardLayer::BlBCu,
        ]
        .into();

        let from_layers = Via {
            r#type: ViaType::VtThrough as i32,
            pad_stack: Some(PadStack {
                layers: all_copper,
                ..Default::default()
            }),
            ..Default::default()
        };
        assert_eq!(
            via_layer_names(&from_layers, &two_layer),
            vec!["BL_F_Cu", "BL_B_Cu"]
        );
        assert_eq!(
            via_layer_names(&from_layers, &four_layer),
            vec!["BL_F_Cu", "BL_In1_Cu", "BL_In2_Cu", "BL_B_Cu"]
        );

        let from_copper_layers = Via {
            r#type: ViaType::VtBlindBuried as i32,
            pad_stack: Some(PadStack {
                copper_layers: vec![
                    PadStackLayer {
                        layer: BoardLayer::BlFCu as i32,
                        ..Default::default()
                    },
                    PadStackLayer {
                        layer: BoardLayer::BlIn1Cu as i32,
                        ..Default::default()
                    },
                    PadStackLayer {
                        layer: BoardLayer::BlBCu as i32,
                        ..Default::default()
                    },
                ],
                ..Default::default()
            }),
            ..Default::default()
        };
        assert_eq!(
            via_layer_names(&from_copper_layers, &two_layer),
            vec!["BL_F_Cu", "BL_B_Cu"]
        );

        let through_fallback = Via {
            r#type: ViaType::VtThrough as i32,
            ..Default::default()
        };
        assert_eq!(
            via_layer_names(&through_fallback, &four_layer),
            vec!["BL_F_Cu", "BL_In1_Cu", "BL_In2_Cu", "BL_B_Cu"]
        );
        assert_eq!(
            via_layer_names(&through_fallback, &HashSet::new()),
            vec!["BL_F_Cu", "BL_B_Cu"]
        );
    }

    #[test]
    fn resolve_net_prefers_exact_match_and_supports_slash_prefix() {
        let nets = vec![
            Net {
                name: String::new(),
                ..Default::default()
            },
            Net {
                name: "/GND".into(),
                ..Default::default()
            },
            Net {
                name: "GND".into(),
                ..Default::default()
            },
            Net {
                name: "/VOUT".into(),
                ..Default::default()
            },
        ];
        assert_eq!(resolve_net(&nets, "GND").expect("exact GND").name, "GND");
        assert_eq!(resolve_net(&nets, "/GND").expect("exact /GND").name, "/GND");
        assert_eq!(
            resolve_net(&nets, "VOUT").expect("prefixed VOUT").name,
            "/VOUT"
        );
        assert!(resolve_net(&nets, "").is_err());
        assert!(resolve_net(&nets, "/").is_err());
    }

    #[test]
    fn summarize_box2_mm_computes_bounds_and_dimensions() {
        let box2 = Box2 {
            position: Some(proto::kiapi::common::types::Vector2 {
                x_nm: 10_000_000,
                y_nm: 20_000_000,
            }),
            size: Some(proto::kiapi::common::types::Vector2 {
                x_nm: 50_000_000,
                y_nm: 30_000_000,
            }),
        };
        assert_eq!(
            summarize_box2_mm(&box2),
            json!({
                "min_x_mm": 10.0,
                "min_y_mm": 20.0,
                "max_x_mm": 60.0,
                "max_y_mm": 50.0,
                "width_mm": 50.0,
                "height_mm": 30.0,
            })
        );
    }

    #[test]
    fn board_sync_request_preserves_extra_footprints_by_default() {
        let req: BoardSyncRequest = serde_json::from_value(json!({
            "handle": "pcb1",
            "schematic_handle": "sch1",
        }))
        .expect("deserialize BoardSyncRequest");
        assert!(!req.delete_extra_footprints);
        assert!(req.update_footprints);
        assert!(req.update_fields);
        assert!(!req.dry_run);
    }

    #[test]
    fn build_board_text_enables_multiline_and_normalizes_line_endings() {
        let spec = serde_json::from_value(json!({
            "text": "REV A\r\n2026-01\rLAB", "lines": null,
            "x_mm": 12.0, "y_mm": 8.5, "layer": "BL_B_SilkS",
            "size_mm": 1.2, "thickness_mm": 0.18,
        }))
        .expect("board text permits a null alternative");
        let built = build_board_text(&spec).expect("valid multiline board text");
        assert_eq!(built.layer, BoardLayer::BlBSilkS as i32);
        let text = built.text.expect("inner text");
        assert_eq!(text.text, "REV A\n2026-01\nLAB");
        let attrs = text.attributes.expect("attributes");
        assert!(attrs.multiline);
        assert!(attrs.mirrored);

        let lines = serde_json::from_value(json!({
            "text": null, "lines": ["REV B", "2027-01"], "x_mm": 12.0, "y_mm": 8.5,
        }))
        .expect("board text also accepts lines alone");
        let from_lines = build_board_text(&lines).expect("valid lines board text");
        assert_eq!(from_lines.text.expect("inner text").text, "REV B\n2027-01");

        let empty = BoardTextSpec {
            text: Some(String::new()),
            ..spec
        };
        assert!(build_board_text(&empty).is_err());

        let both = BoardTextSpec {
            text: Some("A".into()),
            ..lines
        };
        assert!(build_board_text(&both).is_err());
    }
}
