//! Board design rules, project netclasses, and layer configuration.

use std::collections::HashSet;

use anyhow::{Context, Result, ensure};
use kicad_ipc_client::geometry;
use kicad_ipc_proto as proto;
use proto::kiapi::{
    board::{
        BoardDesignRules, BoardStackup, MinimumConstraints,
        types::{BoardLayer, DrillProperties, PadStack, PadStackLayer, PadStackType},
    },
    common::{
        project::{NetClass, NetClassBoardSettings, NetClassType},
        types::{Distance, DocumentType, MapMergeMode, Vector2},
    },
};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};

use self::assignments::{
    AssignmentMode, NetClassAssignmentSpec, NetClassPatternSpec, build_assignment_updates,
};
use super::{is_copper_layer, parse_board_layer};
use crate::{Session, rounded_mm};

mod assignments;

/// Partial netclass update (merged by name).
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct NetClassRuleSpec {
    /// Netclass name (e.g. `"Default"`, `"Power"`).
    name: String,
    /// Copper clearance in mm.
    clearance_mm: Option<f64>,
    /// Default trace width in mm.
    track_width_mm: Option<f64>,
    /// Diff-pair trace width in mm.
    diff_pair_track_width_mm: Option<f64>,
    /// Diff-pair gap in mm.
    diff_pair_gap_mm: Option<f64>,
    /// Diff-pair via gap in mm.
    diff_pair_via_gap_mm: Option<f64>,
    /// Default via outer diameter in mm.
    via_size_mm: Option<f64>,
    /// Default via drill diameter in mm.
    via_drill_mm: Option<f64>,
}

/// Partial update for board minimum DRC constraints, project netclasses, and
/// netclass assignments.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct BoardDesignRulesUpdateRequest {
    /// Active PCB handle.
    handle: String,
    /// Min copper clearance in mm.
    min_clearance_mm: Option<f64>,
    /// Min track width in mm.
    min_track_width_mm: Option<f64>,
    /// Min connection width in mm.
    min_connection_width_mm: Option<f64>,
    /// Min via outer diameter in mm.
    min_via_size_mm: Option<f64>,
    /// Min through-hole drill in mm.
    min_through_drill_mm: Option<f64>,
    /// Min via annular ring in mm.
    min_via_annular_width_mm: Option<f64>,
    /// Min microvia outer diameter in mm.
    min_microvia_size_mm: Option<f64>,
    /// Min microvia drill in mm.
    min_microvia_drill_mm: Option<f64>,
    /// Min copper-to-edge clearance in mm.
    copper_edge_clearance_mm: Option<f64>,
    /// Min copper-to-hole clearance in mm.
    hole_clearance_mm: Option<f64>,
    /// Min hole-to-hole clearance in mm.
    hole_to_hole_min_mm: Option<f64>,
    /// Min silkscreen clearance in mm.
    silk_clearance_mm: Option<f64>,
    /// Min silkscreen text height in mm.
    min_silk_text_height_mm: Option<f64>,
    /// Min silkscreen stroke width in mm.
    min_silk_text_thickness_mm: Option<f64>,
    /// Min routed slot width in mm.
    min_groove_width_mm: Option<f64>,
    /// Min thermal relief spokes count.
    min_resolved_spokes: Option<i32>,
    /// Netclass updates merged by name.
    net_classes: Option<Vec<NetClassRuleSpec>>,
    /// Preferred for single-net rules: defaults to persistent escaped patterns
    /// and resolves bare names (e.g. `DP` -> `/DP`) against board nets. Use
    /// `mode: "direct"` only for multi-class schematic-managed assignments.
    net_class_assignments: Option<Vec<NetClassAssignmentSpec>>,
    /// Wildcard or regex KiCad netclass patterns (e.g. `"/PWR/*"`) matched
    /// against full net paths (e.g. `"/DP"`), merged by pattern text. Prefer
    /// `net_class_assignments` for single nets.
    net_class_patterns: Option<Vec<NetClassPatternSpec>>,
}

impl Session {
    /// Reads board DRC minimum constraints, enabled layers, stackup summary,
    /// project netclasses, and netclass assignments in millimetres.
    pub(crate) fn pcb_design_rules(&mut self, handle: &str) -> Result<Value> {
        let board = self.require_document(handle, DocumentType::DoctypePcb)?;
        let rules_resp = self.client()?.board_design_rules(&board)?;
        let layers_resp = self.client()?.board_enabled_layers(&board)?;
        let stackup = self.client()?.board_stackup(&board)?;
        let net_classes = self.client()?.net_classes(board.project.as_ref())?;
        let assignments_resp = self
            .client()?
            .net_class_assignments(board.project.as_ref())?;

        let constraints = rules_resp
            .rules
            .as_ref()
            .and_then(|r| r.constraints.as_ref())
            .map(summarize_constraints)
            .unwrap_or(Value::Null);
        let enabled_layers = layers_resp
            .layers
            .iter()
            .filter_map(|&raw| BoardLayer::try_from(raw).ok().map(|l| l.as_str_name()))
            .collect::<Vec<_>>();

        let mut snapshot = json!({
            "handle": handle,
            "custom_rules_status": rules_resp.custom_rules_status().as_str_name(),
            "constraints": constraints,
            "copper_layer_count": layers_resp.copper_layer_count,
            "enabled_layers": enabled_layers,
            "stackup": stackup.as_ref().map(summarize_stackup).unwrap_or(Value::Null),
            "net_classes": net_classes.iter().map(summarize_net_class).collect::<Vec<_>>(),
            "net_class_assignments": assignments_resp
                .assignments
                .iter()
                .map(|a| json!({ "net": a.net, "netclasses": a.netclasses, "mode": AssignmentMode::Direct }))
                .collect::<Vec<_>>(),
            "net_class_patterns": assignments_resp
                .pattern_assignments
                .iter()
                .map(|p| json!({ "pattern": p.pattern, "netclass": p.netclass }))
                .collect::<Vec<_>>(),
        });
        if !assignments_resp.assignments.is_empty()
            && let Some(fields) = snapshot.as_object_mut()
        {
            fields.insert(
                "net_class_assignments_warning".into(),
                json!("KiCad can rebuild direct assignments from the schematic on load, sync, ERC and parity DRC. Use persistent per-net patterns for project rules."),
            );
        }
        Ok(snapshot)
    }

    /// Updates board minimum DRC constraints, project netclasses, and/or
    /// netclass assignments via read-modify-write, returning the refreshed
    /// design-rules snapshot.
    pub(crate) fn pcb_set_design_rules(
        &mut self,
        req: BoardDesignRulesUpdateRequest,
    ) -> Result<Value> {
        self.write_gate()?;
        let board = self.require_document(&req.handle, DocumentType::DoctypePcb)?;

        let has_constraint_updates =
            apply_constraint_updates(&mut MinimumConstraints::default(), &req)?;
        let has_netclass_updates = req.net_classes.as_ref().is_some_and(|v| !v.is_empty());
        let by_net = req.net_class_assignments.as_deref().unwrap_or_default();
        let patterns = req.net_class_patterns.as_deref().unwrap_or_default();
        let has_assignment_updates = !by_net.is_empty() || !patterns.is_empty();
        ensure!(
            has_constraint_updates || has_netclass_updates || has_assignment_updates,
            "provide at least one constraint field, net_classes, net_class_assignments, or net_class_patterns entry to update"
        );

        // Read and validate all constraint, netclass, and assignment updates in
        // memory before mutating KiCad so invalid inputs never leave partial
        // writes applied to the board or project.
        let rules_to_write = if has_constraint_updates {
            let current = self.client()?.board_design_rules(&board)?;
            let mut rules: BoardDesignRules = current.rules.unwrap_or_default();
            let c = rules.constraints.get_or_insert_with(Default::default);
            apply_constraint_updates(c, &req)?;
            Some(rules)
        } else {
            None
        };

        let existing_net_classes = if has_netclass_updates || has_assignment_updates {
            self.client()?.net_classes(board.project.as_ref())?
        } else {
            Vec::new()
        };

        let net_classes_to_write = if let Some(updates) = req.net_classes.as_deref()
            && !updates.is_empty()
        {
            Some(merge_net_class_updates(&existing_net_classes, updates)?)
        } else {
            None
        };

        let assignments_to_write = if has_assignment_updates {
            let known = existing_net_classes
                .iter()
                .chain(net_classes_to_write.iter().flatten())
                .map(|nc| nc.name.as_str())
                .collect();
            let (nets, current) = if by_net.is_empty() {
                Default::default()
            } else {
                let client = self.client()?;
                (
                    client.board_nets(&board, &[])?,
                    client.net_class_assignments(board.project.as_ref())?,
                )
            };
            Some(build_assignment_updates(
                by_net, patterns, &nets, &current, &known,
            )?)
        } else {
            None
        };

        let mut completed_steps: Vec<&'static str> = Vec::new();
        if let Some(rules) = rules_to_write {
            self.client()?.set_board_design_rules(&board, rules)?;
            completed_steps.push("set_board_design_rules");
        }
        if let Some(merged) = net_classes_to_write {
            let result = self.client()?.set_net_classes(
                board.project.as_ref(),
                merged,
                MapMergeMode::MmmMerge,
            );
            if let Err(err) = result {
                if !completed_steps.is_empty() {
                    return Err(err).with_context(|| {
                        format!(
                            "{} already succeeded, but set_net_classes failed; inspect pcb_design_rules before retrying",
                            completed_steps.join(" and ")
                        )
                    });
                }
                return Err(err.into());
            }
            completed_steps.push("set_net_classes");
        }
        if let Some(updates) = assignments_to_write {
            let result = self.client()?.set_net_class_assignments(
                board.project.as_ref(),
                updates.direct,
                updates.patterns,
                MapMergeMode::MmmMerge,
            );
            if let Err(err) = result {
                if !completed_steps.is_empty() {
                    return Err(err).with_context(|| {
                        format!(
                            "{} already succeeded, but set_net_class_assignments failed; inspect pcb_design_rules before retrying",
                            completed_steps.join(" and ")
                        )
                    });
                }
                return Err(err.into());
            }
        }

        self.pcb_design_rules(&req.handle)
    }

    /// Configures the PCB copper layer count (e.g. `2`, `4`, `6`) and
    /// optionally replaces the complete set of enabled non-copper layers.
    ///
    /// When `non_copper_layers` is provided, it replaces the entire enabled
    /// non-copper layer set (not additive); omit it to preserve all currently
    /// enabled non-copper layers. Disabling any copper or non-copper layer
    /// permanently deletes items on removed layers.
    pub(crate) fn pcb_set_layers(
        &mut self,
        handle: &str,
        copper_layer_count: u32,
        non_copper_layers: Option<&[String]>,
    ) -> Result<Value> {
        self.write_gate()?;
        ensure!(
            (2..=32).contains(&copper_layer_count) && copper_layer_count.is_multiple_of(2),
            "copper_layers must be an even integer in 2..=32, got {copper_layer_count}"
        );
        let board = self.require_document(handle, DocumentType::DoctypePcb)?;
        let non_copper = if let Some(requested) = non_copper_layers {
            let mut parsed = Vec::with_capacity(requested.len());
            for name in requested {
                let layer = parse_board_layer(name)?;
                ensure!(
                    !is_copper_layer(layer),
                    "non_copper_layers must not include copper layer `{name}`; set copper_layers instead"
                );
                parsed.push(layer);
            }
            parsed
        } else {
            self.client()?
                .board_enabled_layers(&board)?
                .layers
                .into_iter()
                .filter_map(|raw| BoardLayer::try_from(raw).ok())
                .filter(|&layer| !is_copper_layer(layer))
                .collect()
        };

        let updated =
            self.client()?
                .set_board_enabled_layers(&board, copper_layer_count, &non_copper)?;
        let stackup = self.client()?.board_stackup(&board)?;
        let enabled_layers = updated
            .layers
            .iter()
            .filter_map(|&raw| BoardLayer::try_from(raw).ok().map(|l| l.as_str_name()))
            .collect::<Vec<_>>();
        Ok(json!({
            "handle": handle,
            "copper_layer_count": updated.copper_layer_count,
            "enabled_layers": enabled_layers,
            "stackup": stackup.as_ref().map(summarize_stackup).unwrap_or(Value::Null),
        }))
    }
}

fn merge_net_class_updates(
    existing: &[NetClass],
    updates: &[NetClassRuleSpec],
) -> Result<Vec<NetClass>> {
    let mut seen_names = HashSet::with_capacity(updates.len());
    let mut merged = Vec::with_capacity(updates.len());
    for spec in updates {
        let trimmed = spec.name.trim();
        ensure!(!trimmed.is_empty(), "netclass name must be non-empty");
        ensure!(
            seen_names.insert(trimmed),
            "duplicate netclass `{trimmed}` in net_classes update"
        );
        let mut nc = existing
            .iter()
            .find(|n| n.name == trimmed)
            .cloned()
            .unwrap_or_else(|| NetClass {
                name: trimmed.to_owned(),
                r#type: NetClassType::NctExplicit as i32,
                ..Default::default()
            });
        let b: &mut NetClassBoardSettings = nc.board.get_or_insert_with(Default::default);
        apply_opt_distance(&mut b.clearance, spec.clearance_mm, "clearance_mm")?;
        apply_opt_distance(&mut b.track_width, spec.track_width_mm, "track_width_mm")?;
        apply_opt_distance(
            &mut b.diff_pair_track_width,
            spec.diff_pair_track_width_mm,
            "diff_pair_track_width_mm",
        )?;
        apply_opt_distance(
            &mut b.diff_pair_gap,
            spec.diff_pair_gap_mm,
            "diff_pair_gap_mm",
        )?;
        apply_opt_distance(
            &mut b.diff_pair_via_gap,
            spec.diff_pair_via_gap_mm,
            "diff_pair_via_gap_mm",
        )?;
        if spec.via_size_mm.is_some() || spec.via_drill_mm.is_some() {
            let ps = b.via_stack.get_or_insert_with(|| PadStack {
                r#type: PadStackType::PstNormal as i32,
                ..Default::default()
            });
            if let Some(drill_mm) = spec.via_drill_mm {
                ensure!(
                    drill_mm.is_finite() && drill_mm > 0.0,
                    "via_drill_mm must be finite and positive"
                );
                let drill_nm = geometry::mm_to_nm(drill_mm)?;
                let drill = ps.drill.get_or_insert_with(|| DrillProperties {
                    start_layer: BoardLayer::BlFCu as i32,
                    end_layer: BoardLayer::BlBCu as i32,
                    ..Default::default()
                });
                drill.diameter = Some(Vector2 {
                    x_nm: drill_nm,
                    y_nm: drill_nm,
                });
            }
            if let Some(size_mm) = spec.via_size_mm {
                ensure!(
                    size_mm.is_finite() && size_mm > 0.0,
                    "via_size_mm must be finite and positive"
                );
                let dia_nm = geometry::mm_to_nm(size_mm)?;
                let size_vec = Some(Vector2 {
                    x_nm: dia_nm,
                    y_nm: dia_nm,
                });
                if ps.copper_layers.is_empty() {
                    ps.copper_layers.push(PadStackLayer {
                        layer: BoardLayer::BlFCu as i32,
                        size: size_vec,
                        ..Default::default()
                    });
                } else {
                    for layer in &mut ps.copper_layers {
                        layer.size = size_vec;
                    }
                }
            }
            let eff_drill_nm = ps
                .drill
                .as_ref()
                .and_then(|d| d.diameter)
                .map(|sz| sz.x_nm.max(sz.y_nm))
                .unwrap_or(0);
            let eff_size_nm = ps
                .copper_layers
                .first()
                .and_then(|l| l.size)
                .map(|sz| sz.x_nm.max(sz.y_nm))
                .unwrap_or(0);
            if eff_drill_nm > 0 && eff_size_nm > 0 {
                ensure!(
                    eff_size_nm > eff_drill_nm,
                    "netclass `{}` via requires via_drill_mm ({:.4} mm) < via_size_mm ({:.4} mm)",
                    spec.name,
                    geometry::nm_to_mm(eff_drill_nm),
                    geometry::nm_to_mm(eff_size_nm)
                );
            }
        }
        merged.push(nc);
    }
    Ok(merged)
}

fn apply_constraint_updates(
    c: &mut MinimumConstraints,
    req: &BoardDesignRulesUpdateRequest,
) -> Result<bool> {
    let mut changed = false;
    for (slot, value, name) in [
        (
            &mut c.min_clearance,
            req.min_clearance_mm,
            "min_clearance_mm",
        ),
        (
            &mut c.min_track_width,
            req.min_track_width_mm,
            "min_track_width_mm",
        ),
        (
            &mut c.min_connection_width,
            req.min_connection_width_mm,
            "min_connection_width_mm",
        ),
        (&mut c.min_via_size, req.min_via_size_mm, "min_via_size_mm"),
        (
            &mut c.min_through_drill,
            req.min_through_drill_mm,
            "min_through_drill_mm",
        ),
        (
            &mut c.min_via_annular_width,
            req.min_via_annular_width_mm,
            "min_via_annular_width_mm",
        ),
        (
            &mut c.min_microvia_size,
            req.min_microvia_size_mm,
            "min_microvia_size_mm",
        ),
        (
            &mut c.min_microvia_drill,
            req.min_microvia_drill_mm,
            "min_microvia_drill_mm",
        ),
        (
            &mut c.copper_edge_clearance,
            req.copper_edge_clearance_mm,
            "copper_edge_clearance_mm",
        ),
        (
            &mut c.hole_clearance,
            req.hole_clearance_mm,
            "hole_clearance_mm",
        ),
        (
            &mut c.hole_to_hole_min,
            req.hole_to_hole_min_mm,
            "hole_to_hole_min_mm",
        ),
        (
            &mut c.silk_clearance,
            req.silk_clearance_mm,
            "silk_clearance_mm",
        ),
        (
            &mut c.min_silk_text_height,
            req.min_silk_text_height_mm,
            "min_silk_text_height_mm",
        ),
        (
            &mut c.min_silk_text_thickness,
            req.min_silk_text_thickness_mm,
            "min_silk_text_thickness_mm",
        ),
        (
            &mut c.min_groove_width,
            req.min_groove_width_mm,
            "min_groove_width_mm",
        ),
    ] {
        changed |= apply_opt_distance(slot, value, name)?;
    }
    if let Some(spokes) = req.min_resolved_spokes {
        ensure!(
            (0..=4).contains(&spokes),
            "min_resolved_spokes must be within 0..=4, got {spokes}"
        );
        c.min_resolved_spokes = spokes;
        changed = true;
    }
    Ok(changed)
}

fn apply_opt_distance(
    slot: &mut Option<Distance>,
    value_mm: Option<f64>,
    field_name: &str,
) -> Result<bool> {
    if let Some(mm) = value_mm {
        ensure!(
            mm.is_finite() && mm >= 0.0,
            "{field_name} must be finite and non-negative, got {mm}"
        );
        *slot = Some(geometry::distance_mm(mm)?);
        return Ok(true);
    }
    Ok(false)
}

fn opt_dist_mm(dist: Option<Distance>) -> Value {
    match dist {
        Some(d) => json!(rounded_mm(d.value_nm)),
        None => Value::Null,
    }
}

fn summarize_constraints(c: &MinimumConstraints) -> Value {
    json!({
        "min_clearance_mm": opt_dist_mm(c.min_clearance),
        "min_track_width_mm": opt_dist_mm(c.min_track_width),
        "min_connection_width_mm": opt_dist_mm(c.min_connection_width),
        "min_via_size_mm": opt_dist_mm(c.min_via_size),
        "min_through_drill_mm": opt_dist_mm(c.min_through_drill),
        "min_via_annular_width_mm": opt_dist_mm(c.min_via_annular_width),
        "min_microvia_size_mm": opt_dist_mm(c.min_microvia_size),
        "min_microvia_drill_mm": opt_dist_mm(c.min_microvia_drill),
        "copper_edge_clearance_mm": opt_dist_mm(c.copper_edge_clearance),
        "hole_clearance_mm": opt_dist_mm(c.hole_clearance),
        "hole_to_hole_min_mm": opt_dist_mm(c.hole_to_hole_min),
        "silk_clearance_mm": opt_dist_mm(c.silk_clearance),
        "min_silk_text_height_mm": opt_dist_mm(c.min_silk_text_height),
        "min_silk_text_thickness_mm": opt_dist_mm(c.min_silk_text_thickness),
        "min_groove_width_mm": opt_dist_mm(c.min_groove_width),
        "min_resolved_spokes": c.min_resolved_spokes,
    })
}

fn summarize_stackup(stackup: &BoardStackup) -> Value {
    let layers = stackup
        .layers
        .iter()
        .map(|layer| {
            json!({
                "layer": layer.layer().as_str_name(),
                "user_name": layer.user_name,
                "type": layer.r#type().as_str_name(),
                "enabled": layer.enabled,
                "thickness_mm": opt_dist_mm(layer.thickness),
                "material": layer.material_name,
            })
        })
        .collect::<Vec<_>>();
    json!({
        "finish": stackup.finish.as_ref().map(|f| f.type_name.as_str()).unwrap_or(""),
        "impedance_controlled": stackup.impedance.as_ref().is_some_and(|i| i.is_controlled),
        "layers": layers,
    })
}

fn summarize_net_class(nc: &NetClass) -> Value {
    let board = nc.board.as_ref();
    let via_size_mm = board
        .and_then(|b| b.via_stack.as_ref())
        .and_then(|ps| ps.copper_layers.first())
        .and_then(|l| l.size)
        .map(|sz| json!(rounded_mm(sz.x_nm.max(sz.y_nm))))
        .unwrap_or(Value::Null);
    let via_drill_mm = board
        .and_then(|b| b.via_stack.as_ref())
        .and_then(|ps| ps.drill.as_ref())
        .and_then(|d| d.diameter)
        .map(|sz| json!(rounded_mm(sz.x_nm.max(sz.y_nm))))
        .unwrap_or(Value::Null);
    json!({
        "name": nc.name,
        "type": nc.r#type().as_str_name(),
        "priority": nc.priority,
        "clearance_mm": opt_dist_mm(board.and_then(|b| b.clearance)),
        "track_width_mm": opt_dist_mm(board.and_then(|b| b.track_width)),
        "diff_pair_track_width_mm": opt_dist_mm(board.and_then(|b| b.diff_pair_track_width)),
        "diff_pair_gap_mm": opt_dist_mm(board.and_then(|b| b.diff_pair_gap)),
        "diff_pair_via_gap_mm": opt_dist_mm(board.and_then(|b| b.diff_pair_via_gap)),
        "via_size_mm": via_size_mm,
        "via_drill_mm": via_drill_mm,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn merge_net_class_updates_validates_single_sided_via_overrides_and_duplicates() {
        let existing = vec![NetClass {
            name: "Default".into(),
            r#type: NetClassType::NctExplicit as i32,
            board: Some(NetClassBoardSettings {
                via_stack: Some(PadStack {
                    r#type: PadStackType::PstNormal as i32,
                    drill: Some(DrillProperties {
                        diameter: Some(Vector2 {
                            x_nm: 300_000,
                            y_nm: 300_000,
                        }),
                        ..Default::default()
                    }),
                    copper_layers: vec![PadStackLayer {
                        layer: BoardLayer::BlFCu as i32,
                        size: Some(Vector2 {
                            x_nm: 600_000,
                            y_nm: 600_000,
                        }),
                        ..Default::default()
                    }],
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        }];

        let mk = |name: &str, size: Option<f64>, drill: Option<f64>| NetClassRuleSpec {
            name: name.into(),
            clearance_mm: None,
            track_width_mm: None,
            diff_pair_track_width_mm: None,
            diff_pair_gap_mm: None,
            diff_pair_via_gap_mm: None,
            via_size_mm: size,
            via_drill_mm: drill,
        };

        // Enlarging drill past existing pad size fails closed.
        assert!(merge_net_class_updates(&existing, &[mk("Default", None, Some(0.6))]).is_err());
        // Shrinking pad size to/below existing drill fails closed.
        assert!(merge_net_class_updates(&existing, &[mk("Default", Some(0.3), None)]).is_err());
        // Duplicate netclass name in one batch fails closed.
        assert!(
            merge_net_class_updates(
                &existing,
                &[
                    mk("Default", Some(0.7), None),
                    mk("Default", None, Some(0.35))
                ]
            )
            .is_err()
        );
        // Valid single-sided override succeeds and trims whitespace when
        // matching existing netclasses.
        let updated = merge_net_class_updates(&existing, &[mk(" Default ", Some(0.8), None)])
            .expect("trimmed netclass update");
        assert_eq!(updated.len(), 1);
        assert_eq!(updated[0].name, "Default");
    }
}
