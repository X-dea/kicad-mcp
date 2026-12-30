//! Sheet-space pin inspection and pin remapping on placed schematic symbols.

use std::collections::{HashMap, HashSet};

use anyhow::{Context, Result, ensure};
use kicad_ipc_client::geometry;
use kicad_ipc_proto as proto;
use prost::Name;
use prost_types::Any;
use proto::kiapi::{
    common::types::{DocumentType, ElectricalPinType, KiCadObjectType},
    schematic::types::{SchematicPin, SchematicSymbol, SchematicSymbolInstance},
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{find_matching_symbol_index, summarize_symbol};
use crate::{Session, default_true, kiid_str, schematic::sch_field_text};

/// Pin remapping rule for a placed schematic symbol instance.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct PinRemapSpec {
    /// Existing pin number.
    old_number: String,
    /// Replacement pin number.
    new_number: String,
    /// Replacement pin name (e.g. `VDD`, `GND`).
    new_name: String,
    /// Replacement `ElectricalPinType` enum name (e.g. `EPT_POWER_INPUT`,
    /// `EPT_PASSIVE`).
    electrical_type: Option<String>,
}

/// Request payload for remapping pins on a placed schematic symbol instance.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct PinRemapRequest {
    /// Active schematic handle.
    handle: String,
    /// Symbol reference designator (optional when `id` is supplied).
    reference: Option<String>,
    /// 1-based unit number for multi-unit symbols.
    unit: Option<i32>,
    /// Item UUID (optional when `reference` uniquely identifies the symbol).
    id: Option<String>,
    /// Pin remapping rules.
    remaps: Vec<PinRemapSpec>,
    /// Include updated pin coordinates (default `true`).
    #[serde(default = "default_true")]
    include_pins: bool,
    /// Return raw protobuf JSON (default `false`).
    #[serde(default)]
    verbose: bool,
}

impl Session {
    /// Reads exact sheet-level millimetre coordinates, electrical types, and
    /// orientations for placed symbol pins (optionally filtered by
    /// `reference`).
    pub(crate) fn sch_pins(&mut self, handle: &str, reference: Option<&str>) -> Result<Value> {
        let doc = self.require_document(handle, DocumentType::DoctypeSchematic)?;
        let items = self
            .client()?
            .get_items(&doc, &[KiCadObjectType::KotSchSymbol])?;
        let mut pins = Vec::new();
        for item in items {
            let symbol: SchematicSymbolInstance = item.to_msg()?;
            let sym_ref = sch_field_text(symbol.reference_field.as_ref());
            if reference.is_some_and(|wanted| wanted != sym_ref) {
                continue;
            }
            let symbol_id = kiid_str(symbol.id.as_ref());
            let unit = symbol.unit.map_or(1, |unit| unit.unit);
            visit_transformed_pins(&symbol, symbol.definition.as_ref(), |pin| {
                pins.push(json!(PlacedPin {
                    reference: &sym_ref,
                    symbol_id,
                    unit,
                    pin,
                }));
            })?;
        }
        Ok(Value::Array(pins))
    }

    /// Remaps pin numbers, names, and optional electrical types on a placed
    /// symbol instance.
    pub(crate) fn sch_remap_symbol_pins(&mut self, req: PinRemapRequest) -> Result<Value> {
        let PinRemapRequest {
            handle,
            reference,
            unit,
            id,
            remaps,
            include_pins,
            verbose,
        } = req;
        self.write_gate()?;
        ensure!(
            !remaps.is_empty(),
            "remaps must contain at least one pin mapping"
        );
        let doc = self.require_document(&handle, DocumentType::DoctypeSchematic)?;
        let parsed = parse_pin_remaps(&remaps)?;

        let items = self
            .client()?
            .get_items(&doc, &[KiCadObjectType::KotSchSymbol])?;
        let symbols: Vec<SchematicSymbolInstance> = items
            .into_iter()
            .map(|item| Ok(item.to_msg()?))
            .collect::<Result<_>>()?;
        let idx = find_matching_symbol_index(&symbols, reference.as_deref(), unit, id.as_deref())?;
        let mut sym = symbols
            .get(idx)
            .cloned()
            .context("matched symbol index out of bounds")?;
        let def = sym
            .definition
            .as_mut()
            .context("symbol instance has no definition to remap")?;
        let label = reference.as_deref().or(id.as_deref()).unwrap_or("<symbol>");
        apply_pin_remaps(def, label, &parsed)?;

        let updated = self
            .client()?
            .update_items(&doc, vec![Any::from_msg(&sym)?])?;
        let first = updated
            .first()
            .context("KiCad did not return updated symbol instance")?;
        if verbose {
            return Ok(proto::decode_any_to_item_json(first)?);
        }
        let updated_sym: SchematicSymbolInstance = first.to_msg()?;
        summarize_symbol(&updated_sym, sym.definition.as_ref(), include_pins)
    }
}

type ParsedPinRemaps<'a> = HashMap<&'a str, (&'a str, &'a str, Option<ElectricalPinType>)>;

fn parse_pin_remaps(remaps: &[PinRemapSpec]) -> Result<ParsedPinRemaps<'_>> {
    let mut parsed = HashMap::with_capacity(remaps.len());
    let mut new_numbers = HashSet::with_capacity(remaps.len());
    for entry in remaps {
        ensure!(
            !entry.new_number.trim().is_empty(),
            "replacement pin new_number must be non-empty"
        );
        ensure!(
            new_numbers.insert(entry.new_number.as_str()),
            "duplicate replacement pin number `{}` in remaps",
            entry.new_number
        );
        let elec = entry
            .electrical_type
            .as_deref()
            .map(|name| {
                let parsed_type = ElectricalPinType::from_str_name(name)
                    .with_context(|| format!("unknown ElectricalPinType `{name}`"))?;
                ensure!(
                    parsed_type != ElectricalPinType::EptUnknown,
                    "electrical_type cannot be EPT_UNKNOWN"
                );
                Ok(parsed_type)
            })
            .transpose()?;
        ensure!(
            parsed
                .insert(
                    entry.old_number.as_str(),
                    (entry.new_number.as_str(), entry.new_name.as_str(), elec),
                )
                .is_none(),
            "duplicate old_number `{}` in remaps",
            entry.old_number
        );
    }
    Ok(parsed)
}

fn apply_pin_remaps(
    def: &mut SchematicSymbol,
    reference: &str,
    parsed: &ParsedPinRemaps<'_>,
) -> Result<()> {
    let mut matched_numbers = HashSet::with_capacity(parsed.len());
    let target_numbers: HashSet<&str> = parsed.values().map(|&(new_num, ..)| new_num).collect();
    let mut final_pins: Vec<(usize, i32, SchematicPin, bool)> = Vec::new();

    for (idx, child) in def.items.iter().enumerate() {
        let Some(any) = child.item.as_ref() else {
            continue;
        };
        if proto::parse_any_type_name(&any.type_url).ok()
            != Some(SchematicPin::full_name().as_str())
        {
            continue;
        }
        let mut pin: SchematicPin = any.to_msg()?;
        let body_style = child.body_style.map_or(0, |s| s.style);
        let remapped = if let Some(&(new_num, new_name, elec)) = parsed.get(pin.number.as_str()) {
            matched_numbers.insert(pin.number.clone());
            pin.number = new_num.to_owned();
            pin.name = new_name.to_owned();
            if let Some(elec_type) = elec {
                pin.electrical_type = elec_type as i32;
            }
            true
        } else {
            false
        };
        final_pins.push((idx, body_style, pin, remapped));
    }

    let mut missing: Vec<&str> = parsed
        .keys()
        .copied()
        .filter(|old| !matched_numbers.contains(*old))
        .collect();
    missing.sort_unstable();
    ensure!(
        missing.is_empty(),
        "pin(s) {missing:?} not found on symbol `{reference}`"
    );

    let mut unremapped_styles: HashMap<&str, Vec<i32>> = HashMap::new();
    for (_, style, pin, remapped) in &final_pins {
        if !*remapped && target_numbers.contains(pin.number.as_str()) {
            unremapped_styles
                .entry(pin.number.as_str())
                .or_default()
                .push(*style);
        }
    }
    let mut duplicates: Vec<&str> = Vec::new();
    for (_, style, pin, remapped) in &final_pins {
        if !*remapped {
            continue;
        }
        let num = pin.number.as_str();
        if let Some(existing_styles) = unremapped_styles.get(num)
            && existing_styles
                .iter()
                .any(|&other| other == 0 || *style == 0 || other == *style)
            && !duplicates.contains(&num)
        {
            duplicates.push(num);
        }
    }
    duplicates.sort_unstable();
    ensure!(
        duplicates.is_empty(),
        "remapping pins on symbol `{reference}` would create duplicate pin number(s) {duplicates:?}"
    );

    for (idx, _, pin, remapped) in final_pins {
        if remapped && let Some(child) = def.items.get_mut(idx) {
            child.item = Some(Any::from_msg(&pin)?);
        }
    }
    Ok(())
}

/// Visits the pins belonging to the active unit and body style in sheet
/// coordinates.
pub(super) fn visit_transformed_pins(
    sym: &SchematicSymbolInstance,
    def: Option<&SchematicSymbol>,
    mut visit: impl FnMut(SheetPin),
) -> Result<()> {
    let origin = sym.position.unwrap_or_default();
    let transform = sym.transform.unwrap_or_default();
    visit_active_pins(sym, def, |pin| {
        let (x_mm, y_mm) = geometry::transform_schematic_pin(
            &origin,
            &transform,
            &pin.position.unwrap_or_default(),
        );
        let sheet_orient =
            geometry::transform_schematic_pin_orientation(pin.orientation(), &transform);
        visit(SheetPin {
            electrical_type: pin.electrical_type().as_str_name(),
            orientation: sheet_orient.as_str_name(),
            pin: pin.number,
            name: pin.name,
            visible: pin.visible,
            x_mm,
            y_mm,
        });
    })
}

pub(in crate::schematic) fn visit_active_pins(
    sym: &SchematicSymbolInstance,
    def: Option<&SchematicSymbol>,
    mut visit: impl FnMut(SchematicPin),
) -> Result<()> {
    let Some(definition) = def else {
        return Ok(());
    };
    let sym_unit = sym.unit.map_or(1, |u| u.unit);
    let sym_body_style = sym.body_style.map_or(1, |b| b.style);
    for child in &definition.items {
        if let Some(child_unit) = child.unit
            && child_unit.unit != 0
            && child_unit.unit != sym_unit
        {
            continue;
        }
        if let Some(child_style) = child.body_style
            && child_style.style != 0
            && child_style.style != sym_body_style
        {
            continue;
        }
        let Some(any) = child.item.as_ref() else {
            continue;
        };
        if proto::parse_any_type_name(&any.type_url).ok()
            != Some(SchematicPin::full_name().as_str())
        {
            continue;
        }
        visit(any.to_msg()?);
    }
    Ok(())
}

/// Pin data shared by symbol summaries and flat schematic pin results.
#[derive(Serialize)]
pub(super) struct SheetPin {
    pin: String,
    name: String,
    electrical_type: &'static str,
    orientation: &'static str,
    visible: bool,
    x_mm: f64,
    y_mm: f64,
}

#[derive(Serialize)]
struct PlacedPin<'a> {
    reference: &'a str,
    symbol_id: &'a str,
    unit: i32,
    #[serde(flatten)]
    pin: SheetPin,
}

#[cfg(test)]
mod tests {
    use proto::kiapi::schematic::types::{
        SchematicSymbolBodyStyle, SchematicSymbolChild, SchematicSymbolUnit,
    };

    use super::*;

    #[test]
    fn fallback_definitions_report_only_common_pins_and_pins_of_the_selected_unit_and_style()
    -> Result<()> {
        let symbol = SchematicSymbolInstance {
            unit: Some(SchematicSymbolUnit { unit: 2 }),
            body_style: Some(SchematicSymbolBodyStyle { style: 1 }),
            ..Default::default()
        };
        let mut definition = SchematicSymbol::default();
        for (number, unit, style) in [
            ("1", None, None),
            ("2", Some(0), Some(0)),
            ("3", Some(2), Some(1)),
            ("4", Some(1), None),
            ("5", None, Some(2)),
        ] {
            definition.items.push(SchematicSymbolChild {
                item: Some(Any::from_msg(&SchematicPin {
                    number: number.to_owned(),
                    ..Default::default()
                })?),
                unit: unit.map(|unit| SchematicSymbolUnit { unit }),
                body_style: style.map(|style| SchematicSymbolBodyStyle { style }),
                ..Default::default()
            });
        }

        let summary = summarize_symbol(&symbol, Some(&definition), true)?;
        let pins = summary["pins"].as_array().expect("pin summaries");
        let numbers: Vec<_> = pins.iter().map(|pin| pin["pin"].as_str()).collect();
        assert_eq!(numbers, [Some("1"), Some("2"), Some("3")]);
        Ok(())
    }

    #[test]
    fn pin_remaps_update_matching_pins_and_reject_invalid_specs() -> Result<()> {
        let mk_pin =
            |number: &str, name: &str, elec: ElectricalPinType| -> Result<SchematicSymbolChild> {
                Ok(SchematicSymbolChild {
                    item: Some(Any::from_msg(&SchematicPin {
                        number: number.to_owned(),
                        name: name.to_owned(),
                        electrical_type: elec as i32,
                        ..Default::default()
                    })?),
                    ..Default::default()
                })
            };
        let mut def = SchematicSymbol {
            items: vec![
                mk_pin("1", "A", ElectricalPinType::EptPassive)?,
                mk_pin("2", "B", ElectricalPinType::EptPassive)?,
            ],
            ..Default::default()
        };

        let remaps = vec![
            PinRemapSpec {
                old_number: "1".into(),
                new_number: "10".into(),
                new_name: "VDD".into(),
                electrical_type: Some("EPT_POWER_INPUT".into()),
            },
            PinRemapSpec {
                old_number: "2".into(),
                new_number: "20".into(),
                new_name: "GND".into(),
                electrical_type: None,
            },
        ];
        let parsed = parse_pin_remaps(&remaps)?;
        apply_pin_remaps(&mut def, "U1", &parsed)?;

        let p1: SchematicPin = def.items[0].item.as_ref().expect("pin 1").to_msg()?;
        assert_eq!(p1.number, "10");
        assert_eq!(p1.name, "VDD");
        assert_eq!(p1.electrical_type(), ElectricalPinType::EptPowerInput);

        let p2: SchematicPin = def.items[1].item.as_ref().expect("pin 2").to_msg()?;
        assert_eq!(p2.number, "20");
        assert_eq!(p2.name, "GND");
        assert_eq!(p2.electrical_type(), ElectricalPinType::EptPassive);

        // Colliding with an unremapped existing pin fails closed without
        // mutating the symbol definition.
        let collision = vec![PinRemapSpec {
            old_number: "10".into(),
            new_number: "20".into(),
            new_name: "COLLIDE".into(),
            electrical_type: None,
        }];
        let parsed_collision = parse_pin_remaps(&collision)?;
        let collision_err = apply_pin_remaps(&mut def, "U1", &parsed_collision)
            .expect_err("remapping onto an unremapped existing pin must fail closed");
        assert!(collision_err.to_string().contains("duplicate pin number"));
        let p1_after: SchematicPin = def.items[0].item.as_ref().expect("pin 1").to_msg()?;
        assert_eq!(p1_after.number, "10");

        // Swapping two existing pin numbers succeeds without false conflict.
        let swap = vec![
            PinRemapSpec {
                old_number: "10".into(),
                new_number: "20".into(),
                new_name: "GND".into(),
                electrical_type: None,
            },
            PinRemapSpec {
                old_number: "20".into(),
                new_number: "10".into(),
                new_name: "VDD".into(),
                electrical_type: None,
            },
        ];
        let parsed_swap = parse_pin_remaps(&swap)?;
        apply_pin_remaps(&mut def, "U1", &parsed_swap)?;
        let swapped_p1: SchematicPin = def.items[0].item.as_ref().expect("pin 1").to_msg()?;
        let swapped_p2: SchematicPin = def.items[1].item.as_ref().expect("pin 2").to_msg()?;
        assert_eq!(swapped_p1.number, "20");
        assert_eq!(swapped_p2.number, "10");

        // De Morgan alternate body styles sharing the same physical pin number
        // remain allowed while colliding within a body style is still rejected.
        let mut demorgan = SchematicSymbol {
            items: vec![
                SchematicSymbolChild {
                    item: Some(Any::from_msg(&SchematicPin {
                        number: "1".into(),
                        name: "IN".into(),
                        ..Default::default()
                    })?),
                    body_style: Some(SchematicSymbolBodyStyle { style: 1 }),
                    ..Default::default()
                },
                SchematicSymbolChild {
                    item: Some(Any::from_msg(&SchematicPin {
                        number: "1".into(),
                        name: "IN".into(),
                        ..Default::default()
                    })?),
                    body_style: Some(SchematicSymbolBodyStyle { style: 2 }),
                    ..Default::default()
                },
                SchematicSymbolChild {
                    item: Some(Any::from_msg(&SchematicPin {
                        number: "2".into(),
                        name: "OUT".into(),
                        ..Default::default()
                    })?),
                    body_style: Some(SchematicSymbolBodyStyle { style: 1 }),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        let dm_ok_specs = [PinRemapSpec {
            old_number: "1".into(),
            new_number: "3".into(),
            new_name: "IN_A".into(),
            electrical_type: None,
        }];
        let dm_ok = parse_pin_remaps(&dm_ok_specs)?;
        apply_pin_remaps(&mut demorgan, "U2", &dm_ok)?;
        let dm_collide_specs = [PinRemapSpec {
            old_number: "3".into(),
            new_number: "2".into(),
            new_name: "DUP".into(),
            electrical_type: None,
        }];
        let dm_collide = parse_pin_remaps(&dm_collide_specs)?;
        assert!(apply_pin_remaps(&mut demorgan, "U2", &dm_collide).is_err());

        // Multi-unit shared pins (e.g. per-unit power pins with the same
        // body style) can be renumbered or renamed in place, while colliding
        // with a different unremapped pin on another unit is still rejected.
        let mut multi_unit = SchematicSymbol {
            items: vec![
                SchematicSymbolChild {
                    item: Some(Any::from_msg(&SchematicPin {
                        number: "8".into(),
                        name: "V+".into(),
                        ..Default::default()
                    })?),
                    unit: Some(SchematicSymbolUnit { unit: 1 }),
                    body_style: Some(SchematicSymbolBodyStyle { style: 1 }),
                    ..Default::default()
                },
                SchematicSymbolChild {
                    item: Some(Any::from_msg(&SchematicPin {
                        number: "8".into(),
                        name: "V+".into(),
                        ..Default::default()
                    })?),
                    unit: Some(SchematicSymbolUnit { unit: 2 }),
                    body_style: Some(SchematicSymbolBodyStyle { style: 1 }),
                    ..Default::default()
                },
                SchematicSymbolChild {
                    item: Some(Any::from_msg(&SchematicPin {
                        number: "5".into(),
                        name: "IN+".into(),
                        ..Default::default()
                    })?),
                    unit: Some(SchematicSymbolUnit { unit: 2 }),
                    body_style: Some(SchematicSymbolBodyStyle { style: 1 }),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        let mu_renumber_specs = [PinRemapSpec {
            old_number: "8".into(),
            new_number: "14".into(),
            new_name: "VCC".into(),
            electrical_type: None,
        }];
        let mu_renumber = parse_pin_remaps(&mu_renumber_specs)?;
        apply_pin_remaps(&mut multi_unit, "U3", &mu_renumber)?;
        let mu_rename_specs = [PinRemapSpec {
            old_number: "14".into(),
            new_number: "14".into(),
            new_name: "VDD".into(),
            electrical_type: Some("EPT_POWER_INPUT".into()),
        }];
        let mu_rename = parse_pin_remaps(&mu_rename_specs)?;
        apply_pin_remaps(&mut multi_unit, "U3", &mu_rename)?;
        for idx in [0, 1] {
            let p: SchematicPin = multi_unit.items[idx].item.as_ref().expect("pin").to_msg()?;
            assert_eq!(p.number, "14");
            assert_eq!(p.name, "VDD");
            assert_eq!(p.electrical_type(), ElectricalPinType::EptPowerInput);
        }
        let mu_collide_specs = [PinRemapSpec {
            old_number: "14".into(),
            new_number: "5".into(),
            new_name: "DUP".into(),
            electrical_type: None,
        }];
        let mu_collide = parse_pin_remaps(&mu_collide_specs)?;
        assert!(apply_pin_remaps(&mut multi_unit, "U3", &mu_collide).is_err());

        // Missing old pin fails closed.
        let missing = vec![PinRemapSpec {
            old_number: "99".into(),
            new_number: "1".into(),
            new_name: "X".into(),
            electrical_type: None,
        }];
        let parsed_missing = parse_pin_remaps(&missing)?;
        assert!(apply_pin_remaps(&mut def, "U1", &parsed_missing).is_err());

        // Blank new_number, duplicate old/new numbers, and EPT_UNKNOWN fail
        // closed.
        assert!(
            parse_pin_remaps(&[PinRemapSpec {
                old_number: "1".into(),
                new_number: " ".into(),
                new_name: "X".into(),
                electrical_type: None,
            }])
            .is_err()
        );
        assert!(
            parse_pin_remaps(&[
                PinRemapSpec {
                    old_number: "1".into(),
                    new_number: "A".into(),
                    new_name: "X".into(),
                    electrical_type: None,
                },
                PinRemapSpec {
                    old_number: "1".into(),
                    new_number: "B".into(),
                    new_name: "Y".into(),
                    electrical_type: None,
                },
            ])
            .is_err()
        );
        assert!(
            parse_pin_remaps(&[
                PinRemapSpec {
                    old_number: "1".into(),
                    new_number: "A".into(),
                    new_name: "X".into(),
                    electrical_type: None,
                },
                PinRemapSpec {
                    old_number: "2".into(),
                    new_number: "A".into(),
                    new_name: "Y".into(),
                    electrical_type: None,
                },
            ])
            .is_err()
        );
        assert!(
            parse_pin_remaps(&[PinRemapSpec {
                old_number: "1".into(),
                new_number: "2".into(),
                new_name: "X".into(),
                electrical_type: Some("EPT_UNKNOWN".into()),
            }])
            .is_err()
        );
        Ok(())
    }
}
