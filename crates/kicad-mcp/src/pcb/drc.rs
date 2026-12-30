//! Live PCB DRC execution and unconnected-item endpoint resolution.

use std::{
    collections::{HashMap, HashSet},
    time::Duration,
};

use anyhow::{Result, ensure};
use kicad_ipc_client::DrcTaskOptions;
use kicad_ipc_proto as proto;
use prost::Name;
use prost_types::Any;
use proto::kiapi::{
    board::{
        DrcErrorType, DrcMarker,
        tasks::DrcTaskResult,
        types::{
            Arc as ArcTrack, BoardLayer, FootprintInstance, Pad, Track, Via, Zone, zone::Settings,
        },
    },
    common::types::{
        DocumentSpecifier, DocumentType, KiCadObjectType, Kiid, MarkerType, RuleSeverity,
    },
};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};

use super::{is_copper_layer, pad_copper_layers, pcb_field_text, resolve_net, via_copper_layers};
use crate::{Session, default_true, kiid_str, rounded_mm, session::rule_severity_str};

/// PCB DRC request.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct PcbDrcRequest {
    /// Active PCB handle.
    handle: String,
    /// Check schematic netlist parity (default `true`; skipped when
    /// `unconnected_only` is `true`).
    #[serde(default = "default_true")]
    schematic_parity: bool,
    /// Report every track/via clearance violation instead of one per net
    /// (default `false`).
    #[serde(default)]
    report_all_track_errors: bool,
    /// Fail if any copper zone needs refilling (default `false`).
    #[serde(default)]
    require_zones_filled: bool,
    /// Return only unconnected-item (ratsnest) markers with resolved endpoint
    /// coordinates, skipping schematic parity (default `false`).
    #[serde(default)]
    unconnected_only: bool,
    /// Optional single net filter (exact or `/<name>`); requires
    /// `unconnected_only: true`.
    net: Option<String>,
}

impl Session {
    /// Runs PCB DRC on the live in-memory board via KiCad's native IPC task
    /// API (`StartDrcTask` → `GetDrcTaskResult`), enriching unconnected-item
    /// markers with resolved endpoint coordinates, nets, and copper layers.
    pub(crate) fn pcb_drc(&mut self, req: PcbDrcRequest) -> Result<Value> {
        ensure!(
            req.unconnected_only || req.net.is_none(),
            "net filter is only supported when unconnected_only is true"
        );
        let board = self.require_document(&req.handle, DocumentType::DoctypePcb)?;
        let net_filter = if let Some(wanted) = req.net.as_deref() {
            let nets = self.client()?.board_nets(&board, &[])?;
            Some(resolve_net(&nets, wanted)?.name)
        } else {
            None
        };
        let unsaved_changes = self.document_modified_state(&board)?;
        let timeout = self.long_op_timeout(Duration::from_secs(60));
        let options = DrcTaskOptions {
            report_all_track_errors: req.report_all_track_errors,
            test_schematic_parity: !req.unconnected_only && req.schematic_parity,
            require_zones_filled: req.require_zones_filled,
        };
        let result = self.client()?.run_drc(&board, options, timeout)?;
        let endpoints = self.resolve_unconnected_endpoints(&board, &result)?;
        let mut report = format_ipc_drc_report(
            &result,
            unsaved_changes,
            &endpoints,
            req.unconnected_only,
            net_filter.as_deref(),
        );
        if let Some(fields) = report.as_object_mut() {
            fields.insert("libraries_loaded".into(), json!(self.libraries_loaded()));
        }
        Ok(report)
    }

    fn resolve_unconnected_endpoints(
        &mut self,
        board: &DocumentSpecifier,
        result: &DrcTaskResult,
    ) -> Result<HashMap<String, ResolvedEndpoint>> {
        let mut wanted_ids: HashSet<String> = HashSet::new();
        for marker in &result.violations {
            if !marker.excluded && is_unconnected_marker(marker) {
                for id in &marker.items {
                    if !id.value.is_empty() {
                        wanted_ids.insert(id.value.clone());
                    }
                }
            }
        }
        if wanted_ids.is_empty() {
            return Ok(HashMap::new());
        }

        let enabled_copper = self.enabled_copper_layers(board)?;
        let mut resolved = HashMap::with_capacity(wanted_ids.len());

        // Pads live inside FootprintInstance definitions (which also carry the
        // component reference designator).
        let footprints = self
            .client()?
            .get_items(board, &[KiCadObjectType::KotPcbFootprint])?;
        for item in footprints {
            if proto::parse_any_type_name(&item.type_url).ok()
                != Some(FootprintInstance::full_name().as_str())
            {
                continue;
            }
            let fp: FootprintInstance = item.to_msg()?;
            let reference = pcb_field_text(fp.reference_field.as_ref());
            let fp_layer = fp.layer();
            let Some(def) = fp.definition else {
                continue;
            };
            for child in def.items {
                if proto::parse_any_type_name(&child.type_url).ok()
                    != Some(Pad::full_name().as_str())
                {
                    continue;
                }
                let pad: Pad = child.to_msg()?;
                let id = kiid_str(pad.id.as_ref());
                if !wanted_ids.contains(id) {
                    continue;
                }
                let pos = pad.position.unwrap_or_default();
                let net = pad.net.as_ref().map(|n| n.name.clone()).unwrap_or_default();
                let layers: Vec<&'static str> =
                    pad_copper_layers(&pad, fp_layer, Some(&enabled_copper))
                        .into_iter()
                        .map(|l| l.as_str_name())
                        .collect();
                resolved.insert(
                    id.to_owned(),
                    ResolvedEndpoint {
                        net,
                        json: json!({
                            "kind": "pad",
                            "id": id,
                            "reference": reference,
                            "pad": pad.number,
                            "x_mm": rounded_mm(pos.x_nm),
                            "y_mm": rounded_mm(pos.y_nm),
                            "layers": layers,
                        }),
                    },
                );
            }
        }

        let remaining: Vec<Kiid> = wanted_ids
            .iter()
            .filter(|id| !resolved.contains_key(id.as_str()))
            .map(|id| Kiid { value: id.clone() })
            .collect();
        if !remaining.is_empty() {
            for item in self.client()?.get_items_by_id(board, &remaining)? {
                if let Some((id, endpoint)) = decode_non_pad_endpoint(&item, &enabled_copper)? {
                    resolved.insert(id, endpoint);
                }
            }
        }
        Ok(resolved)
    }
}

struct ResolvedEndpoint {
    net: String,
    json: Value,
}

fn is_unconnected_marker(marker: &DrcMarker) -> bool {
    marker.marker_type() == MarkerType::MtRatsnest
        || marker.error_type() == DrcErrorType::DrcetUnconnectedItems
}

fn decode_non_pad_endpoint(
    item: &Any,
    enabled_copper: &HashSet<BoardLayer>,
) -> Result<Option<(String, ResolvedEndpoint)>> {
    let Ok(type_name) = proto::parse_any_type_name(&item.type_url) else {
        return Ok(None);
    };
    if type_name == Track::full_name() {
        let trk: Track = item.to_msg()?;
        let id = kiid_str(trk.id.as_ref()).to_owned();
        if id.is_empty() {
            return Ok(None);
        }
        let layer = trk.layer().as_str_name();
        let start = trk.start.unwrap_or_default();
        let end = trk.end.unwrap_or_default();
        let net = trk.net.map(|n| n.name).unwrap_or_default();
        return Ok(Some((
            id.clone(),
            ResolvedEndpoint {
                net,
                json: json!({
                    "kind": "track",
                    "id": id,
                    "start_mm": { "x_mm": rounded_mm(start.x_nm), "y_mm": rounded_mm(start.y_nm) },
                    "end_mm": { "x_mm": rounded_mm(end.x_nm), "y_mm": rounded_mm(end.y_nm) },
                    "layers": [layer],
                }),
            },
        )));
    }
    if type_name == ArcTrack::full_name() {
        let arc: ArcTrack = item.to_msg()?;
        let id = kiid_str(arc.id.as_ref()).to_owned();
        if id.is_empty() {
            return Ok(None);
        }
        let layer = arc.layer().as_str_name();
        let start = arc.start.unwrap_or_default();
        let end = arc.end.unwrap_or_default();
        let net = arc.net.map(|n| n.name).unwrap_or_default();
        return Ok(Some((
            id.clone(),
            ResolvedEndpoint {
                net,
                json: json!({
                    "kind": "arc",
                    "id": id,
                    "start_mm": { "x_mm": rounded_mm(start.x_nm), "y_mm": rounded_mm(start.y_nm) },
                    "end_mm": { "x_mm": rounded_mm(end.x_nm), "y_mm": rounded_mm(end.y_nm) },
                    "layers": [layer],
                }),
            },
        )));
    }
    if type_name == Via::full_name() {
        let via: Via = item.to_msg()?;
        let id = kiid_str(via.id.as_ref()).to_owned();
        if id.is_empty() {
            return Ok(None);
        }
        let pos = via.position.unwrap_or_default();
        let net = via.net.as_ref().map(|n| n.name.clone()).unwrap_or_default();
        let layers: Vec<&'static str> = via_copper_layers(&via, Some(enabled_copper))
            .into_iter()
            .map(|l| l.as_str_name())
            .collect();
        return Ok(Some((
            id.clone(),
            ResolvedEndpoint {
                net,
                json: json!({
                    "kind": "via",
                    "id": id,
                    "x_mm": rounded_mm(pos.x_nm),
                    "y_mm": rounded_mm(pos.y_nm),
                    "layers": layers,
                }),
            },
        )));
    }
    if type_name == Zone::full_name() {
        let zone: Zone = item.to_msg()?;
        let id = kiid_str(zone.id.as_ref()).to_owned();
        if id.is_empty() {
            return Ok(None);
        }
        let net = match zone.settings.as_ref() {
            Some(Settings::CopperSettings(cs)) => {
                cs.net.as_ref().map(|n| n.name.clone()).unwrap_or_default()
            }
            _ => String::new(),
        };
        let layers: Vec<&'static str> = zone
            .layers
            .iter()
            .filter_map(|&raw| BoardLayer::try_from(raw).ok())
            .filter(|l| {
                is_copper_layer(*l) && (enabled_copper.is_empty() || enabled_copper.contains(l))
            })
            .map(|l| l.as_str_name())
            .collect();
        return Ok(Some((
            id.clone(),
            ResolvedEndpoint {
                net,
                json: json!({
                    "kind": "zone",
                    "id": id,
                    "layers": layers,
                }),
            },
        )));
    }
    Ok(None)
}

fn format_ipc_drc_report(
    result: &DrcTaskResult,
    unsaved_changes: Option<bool>,
    endpoints: &HashMap<String, ResolvedEndpoint>,
    unconnected_only: bool,
    net_filter: Option<&str>,
) -> Value {
    let mut violations = Vec::new();
    let mut unconnected = Vec::new();
    let mut parity = Vec::new();
    let mut error_count: usize = 0;
    let mut warning_count: usize = 0;

    for marker in &result.violations {
        if marker.excluded {
            continue;
        }
        if is_unconnected_marker(marker) {
            let (entry, marker_net) = format_unconnected_marker(marker, endpoints);
            if net_filter.is_none_or(|wanted| marker_net.as_deref() == Some(wanted)) {
                unconnected.push(entry);
            }
        } else if unconnected_only {
            continue;
        } else if marker.marker_type() == MarkerType::MtParity {
            parity.push(format_drc_marker(marker));
        } else {
            match marker.severity() {
                RuleSeverity::RsError => error_count = error_count.saturating_add(1),
                RuleSeverity::RsWarning => warning_count = warning_count.saturating_add(1),
                _ => {}
            }
            violations.push(format_drc_marker(marker));
        }
    }

    if unconnected_only {
        return json!({
            "unconnected_count": unconnected.len(),
            "unsaved_changes": unsaved_changes,
            "unconnected_items": unconnected,
        });
    }

    json!({
        "violation_count": violations.len(),
        "error_count": error_count,
        "warning_count": warning_count,
        "unconnected_count": unconnected.len(),
        "parity_count": parity.len(),
        "ignored_count": result.ignored_count,
        "excluded_count": result.excluded_count,
        "unsaved_changes": unsaved_changes,
        "violations": violations,
        "unconnected_items": unconnected,
        "schematic_parity": parity,
    })
}

fn format_unconnected_marker(
    marker: &DrcMarker,
    endpoints: &HashMap<String, ResolvedEndpoint>,
) -> (Value, Option<String>) {
    let mut value = format_drc_marker(marker);
    let mut marker_net: Option<String> = None;
    let mut resolved_endpoints = Vec::with_capacity(marker.items.len());
    for id in &marker.items {
        if let Some(ep) = endpoints.get(id.value.as_str()) {
            if marker_net.is_none() && !ep.net.is_empty() {
                marker_net = Some(ep.net.clone());
            }
            resolved_endpoints.push(ep.json.clone());
        } else if !id.value.is_empty() {
            resolved_endpoints.push(json!({ "id": id.value }));
        }
    }
    if let Some(obj) = value.as_object_mut() {
        if let Some(net) = marker_net.as_deref() {
            obj.insert("net".into(), json!(net));
        }
        if !resolved_endpoints.is_empty() {
            obj.remove("items");
            obj.insert("endpoints".into(), Value::Array(resolved_endpoints));
        }
    }
    (value, marker_net)
}

fn format_drc_marker(marker: &DrcMarker) -> Value {
    let pos = marker.position.unwrap_or_default();
    let items = marker
        .items
        .iter()
        .map(|k| k.value.as_str())
        .collect::<Vec<_>>();
    let mut obj = serde_json::Map::new();
    obj.insert("type".into(), json!(marker.error_type().as_str_name()));
    obj.insert(
        "severity".into(),
        json!(rule_severity_str(marker.severity())),
    );
    obj.insert("description".into(), json!(marker.description));
    if !marker.violating_rule.is_empty() {
        obj.insert("violating_rule".into(), json!(marker.violating_rule));
    }
    obj.insert("x_mm".into(), json!(rounded_mm(pos.x_nm)));
    obj.insert("y_mm".into(), json!(rounded_mm(pos.y_nm)));
    if marker.layer() != BoardLayer::BlUnknown && marker.layer() != BoardLayer::BlUndefined {
        obj.insert("layer".into(), json!(marker.layer().as_str_name()));
    }
    if !items.is_empty() {
        obj.insert("items".into(), json!(items));
    }
    Value::Object(obj)
}

#[cfg(test)]
mod tests {
    use proto::kiapi::{
        board::types::{CopperZoneSettings, Net},
        common::types::Vector2,
    };

    use super::*;

    #[test]
    fn format_ipc_drc_report_partitions_violations_unconnected_parity_and_enriches_endpoints() {
        let mut endpoints = HashMap::new();
        endpoints.insert(
            "pad-1".to_owned(),
            ResolvedEndpoint {
                net: "/LED_A".into(),
                json: json!({
                    "kind": "pad",
                    "id": "pad-1",
                    "reference": "R1",
                    "pad": "2",
                    "x_mm": 10.0,
                    "y_mm": 20.0,
                    "layers": ["BL_F_Cu"],
                }),
            },
        );
        endpoints.insert(
            "pad-2".to_owned(),
            ResolvedEndpoint {
                net: "/LED_A".into(),
                json: json!({
                    "kind": "pad",
                    "id": "pad-2",
                    "reference": "D1",
                    "pad": "2",
                    "x_mm": 15.0,
                    "y_mm": 20.0,
                    "layers": ["BL_F_Cu"],
                }),
            },
        );
        let task_result = DrcTaskResult {
            violations: vec![
                DrcMarker {
                    error_type: DrcErrorType::DrcetClearance as i32,
                    severity: RuleSeverity::RsError as i32,
                    marker_type: MarkerType::MtDrc as i32,
                    description: "Clearance violation".into(),
                    violating_rule: "clearance".into(),
                    layer: BoardLayer::BlFCu as i32,
                    position: Some(Vector2 {
                        x_nm: 10_000_000,
                        y_nm: 20_000_000,
                    }),
                    ..Default::default()
                },
                DrcMarker {
                    error_type: DrcErrorType::DrcetUnconnectedItems as i32,
                    severity: RuleSeverity::RsError as i32,
                    marker_type: MarkerType::MtRatsnest as i32,
                    description: "Unconnected items".into(),
                    items: vec![
                        Kiid {
                            value: "pad-1".into(),
                        },
                        Kiid {
                            value: "pad-2".into(),
                        },
                    ],
                    ..Default::default()
                },
                DrcMarker {
                    error_type: DrcErrorType::DrcetMissingFootprint as i32,
                    severity: RuleSeverity::RsWarning as i32,
                    marker_type: MarkerType::MtParity as i32,
                    description: "Missing footprint".into(),
                    ..Default::default()
                },
                DrcMarker {
                    error_type: DrcErrorType::DrcetClearance as i32,
                    severity: RuleSeverity::RsError as i32,
                    marker_type: MarkerType::MtDrc as i32,
                    description: "Excluded violation".into(),
                    excluded: true,
                    ..Default::default()
                },
            ],
            ignored_count: 3,
            excluded_count: 1,
        };

        let report = format_ipc_drc_report(&task_result, Some(true), &endpoints, false, None);

        assert!(report.get("source").is_none());
        assert_eq!(report["violation_count"], json!(1));
        assert_eq!(report["error_count"], json!(1));
        assert_eq!(report["warning_count"], json!(0));
        assert_eq!(report["unconnected_count"], json!(1));
        assert_eq!(report["parity_count"], json!(1));
        assert_eq!(report["ignored_count"], json!(3));
        assert_eq!(report["excluded_count"], json!(1));
        assert_eq!(
            report["violations"][0]["violating_rule"],
            json!("clearance")
        );
        assert_eq!(report["violations"][0]["layer"], json!("BL_F_Cu"));
        assert_eq!(report["unconnected_items"][0]["net"], json!("/LED_A"));
        assert_eq!(
            report["unconnected_items"][0]["endpoints"][0]["reference"],
            json!("R1")
        );

        let only_led =
            format_ipc_drc_report(&task_result, Some(true), &endpoints, true, Some("/LED_A"));
        assert!(only_led.get("violations").is_none());
        assert_eq!(only_led["unconnected_count"], json!(1));

        let only_other =
            format_ipc_drc_report(&task_result, Some(true), &endpoints, true, Some("/GND"));
        assert_eq!(only_other["unconnected_count"], json!(0));
    }

    #[test]
    fn decode_non_pad_endpoint_extracts_copper_zone_net_and_enabled_layers() {
        let zone = Zone {
            id: Some(Kiid {
                value: "zone-1".into(),
            }),
            layers: vec![BoardLayer::BlFCu as i32, BoardLayer::BlBCu as i32],
            settings: Some(Settings::CopperSettings(CopperZoneSettings {
                net: Some(Net {
                    name: "/GND".into(),
                    ..Default::default()
                }),
                ..Default::default()
            })),
            ..Default::default()
        };
        let any = Any::from_msg(&zone).expect("pack zone");
        let enabled: HashSet<BoardLayer> = [BoardLayer::BlBCu].into();
        let (id, ep) = decode_non_pad_endpoint(&any, &enabled)
            .expect("decode zone endpoint")
            .expect("zone endpoint present");
        assert_eq!(id, "zone-1");
        assert_eq!(ep.net, "/GND");
        assert_eq!(ep.json["kind"], json!("zone"));
        assert_eq!(ep.json["layers"], json!(["BL_B_Cu"]));
    }
}
