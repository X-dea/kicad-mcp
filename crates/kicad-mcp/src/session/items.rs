//! Typed JSON item reads and UUID-checked batch updates and deletions.

use std::collections::{HashMap, HashSet};

use anyhow::{Context, Result, ensure};
use kicad_ipc_client::{Error as ClientError, geometry};
use kicad_ipc_proto as proto;
use prost::{Message, Name};
use prost_types::Any;
use proto::kiapi::{
    board::types::{Field, FootprintInstance},
    common::types::{DocumentSpecifier, KiCadObjectType, Kiid},
    schematic::types::SchematicSymbolInstance,
};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Map, Value, json};
use tracing::warn;

use super::Session;

/// One typed protobuf JSON item update (`{"type": ..., "data": {...}}`).
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct ItemUpdate {
    /// Full protobuf message name (e.g. `kiapi.board.types.FootprintInstance`).
    #[serde(rename = "type")]
    type_name: String,
    /// Protobuf JSON fields with the item UUID (`id.value`) preserved.
    data: Map<String, Value>,
}

impl Session {
    /// Reads items from `handle`, filtered either by `KiCadObjectType` enum
    /// names (`types`, e.g. `["KOT_PCB_FOOTPRINT"]`) or by exact item UUIDs
    /// (`ids`).
    pub(crate) fn get_items(
        &mut self,
        handle: &str,
        types: Option<&[String]>,
        ids: Option<&[String]>,
    ) -> Result<Value> {
        ensure!(
            !(types.is_some() && ids.is_some()),
            "provide either `types` or `ids`, not both"
        );
        let doc = self.document(handle)?;
        if let Some(id_list) = ids {
            ensure!(!id_list.is_empty(), "ids must contain at least one UUID");
            let kiids: Vec<Kiid> = id_list
                .iter()
                .map(|id| {
                    ensure!(!id.trim().is_empty(), "item UUID must be non-empty");
                    Ok(Kiid { value: id.clone() })
                })
                .collect::<Result<_>>()?;
            let raw_items = self.client()?.get_items_by_id(&doc, &kiids)?;
            return items_json(&raw_items);
        }
        let filter = parse_object_types(types)?;
        let raw_items = self.client()?.get_items(&doc, &filter)?;
        items_json(&raw_items)
    }

    /// Updates existing items on `handle` matched by UUID.
    ///
    /// Automatically strips unchanged schematic symbol `definition` blocks to
    /// prevent pin duplication. When a footprint's definition is unchanged,
    /// its children follow edits to the parent position and orientation.
    pub(crate) fn update_items(&mut self, handle: &str, items: Vec<ItemUpdate>) -> Result<Value> {
        self.write_gate()?;
        ensure!(
            !items.is_empty(),
            "items must contain at least one item to update"
        );
        let doc = self.document(handle)?;
        let mut decoded = Vec::with_capacity(items.len());
        let mut ids = Vec::new();
        let mut seen_ids = HashSet::with_capacity(items.len());
        for (index, entry) in items.into_iter().enumerate() {
            if entry.type_name == Field::full_name() {
                let parent = entry
                    .data
                    .get("text")
                    .and_then(|t| t.pointer("/parent/value"))
                    .and_then(Value::as_str)
                    .unwrap_or("<parent UUID>");
                anyhow::bail!(
                    "item #{index} is a PCB field. No edits sent. Update its parent FootprintInstance {parent} or use pcb_move_footprints"
                );
            }
            let dynamic = proto::decode_dynamic_json(&entry.type_name, Value::Object(entry.data))?;
            let id = proto::dynamic_message_uuid(&dynamic)
                .filter(|id| !id.trim().is_empty())
                .context("each item update requires a non-empty UUID")?;
            ensure!(
                seen_ids.insert(id.clone()),
                "duplicate item UUID `{id}` in update_items batch"
            );
            if dynamic.has_field_by_name("definition")
                && (entry.type_name == FootprintInstance::full_name()
                    || entry.type_name == SchematicSymbolInstance::full_name())
            {
                ids.push(Kiid { value: id.clone() });
            }
            decoded.push((entry.type_name, id, dynamic));
        }

        // Fetch current definitions once per batch from the document being
        // edited.
        let mut current = HashMap::new();
        for item in self.client()?.get_items_by_id(&doc, &ids)? {
            let id =
                proto::decode_any_uuid(&item)?.context("KiCad returned an item without a UUID")?;
            let mut encoded = proto::decode_any_to_item_json(&item)?;
            let data = encoded.get_mut("data").context("missing item data")?.take();
            current.insert(id, (item, data));
        }
        for id in &ids {
            ensure!(
                current.contains_key(&id.value),
                "item {} not found in the document",
                id.value
            );
        }
        let payloads = decoded
            .into_iter()
            .map(|(type_name, id, dynamic)| prepare_update_item(&type_name, &id, dynamic, &current))
            .collect::<Result<Vec<_>>>()?;
        let updated = self.client()?.update_items(&doc, payloads)?;
        items_json(&updated)
    }

    /// Deletes items explicitly listed by UUID after verifying every UUID
    /// exists in the target document.
    pub(crate) fn delete_items(&mut self, handle: &str, ids: &[String]) -> Result<Value> {
        self.write_gate()?;
        ensure!(!ids.is_empty(), "ids must contain at least one item UUID");
        let doc = self.document(handle)?;

        let mut unique_ids = Vec::with_capacity(ids.len());
        let mut seen = HashSet::with_capacity(ids.len());
        for id in ids {
            ensure!(!id.trim().is_empty(), "item UUID must be non-empty");
            if seen.insert(id.as_str()) {
                unique_ids.push(id.clone());
            }
        }
        let kiids: Vec<Kiid> = unique_ids
            .iter()
            .map(|value| Kiid {
                value: value.clone(),
            })
            .collect();

        let existing = self.client()?.get_items_by_id(&doc, &kiids)?;
        let mut present = HashSet::with_capacity(existing.len());
        for item in &existing {
            if let Some(uid) = proto::decode_any_uuid(item)? {
                present.insert(uid);
            }
        }
        let missing = unique_ids
            .iter()
            .filter(|id| !present.contains(id.as_str()))
            .cloned()
            .collect::<Vec<_>>();
        ensure!(
            missing.is_empty(),
            "one or more UUIDs do not exist in the document: {missing:?}"
        );

        self.client()?.delete_items(&doc, kiids)?;
        Ok(json!({ "deleted": unique_ids }))
    }

    /// Deletes `placed_ids` after a partial batch placement fails, unless the
    /// failure left the IPC connection dropped or the write outcome uncertain.
    pub(crate) fn rollback_placed_items(
        &mut self,
        doc: &DocumentSpecifier,
        placed_ids: Vec<Kiid>,
        item_label: &str,
        err: anyhow::Error,
    ) -> anyhow::Error {
        if placed_ids.is_empty() {
            return err;
        }
        let indeterminate = err
            .downcast_ref::<ClientError>()
            .is_some_and(is_indeterminate_write_error);
        if indeterminate {
            return err.context(format!(
                "IPC write outcome became indeterminate after placing {} {item_label}(s); \
                 automatic rollback was skipped to avoid reconnecting on an uncertain write\
                 —inspect document state before retrying",
                placed_ids.len()
            ));
        }
        let cleanup_res = self.client().and_then(|client| {
            client
                .delete_items(doc, placed_ids)
                .map_err(anyhow::Error::from)
        });
        if let Err(rb_err) = cleanup_res {
            warn!(
                error = %rb_err,
                item_label,
                "failed to roll back partially placed items"
            );
            return err.context(format!(
                "rollback of partially placed {item_label}(s) also failed: {rb_err}"
            ));
        }
        err
    }
}

fn is_indeterminate_write_error(err: &ClientError) -> bool {
    matches!(
        err,
        ClientError::Transport(_) | ClientError::Connect(_) | ClientError::Response(_)
    )
}

/// Encodes returned IPC items as the public MCP array of typed JSON objects.
pub(crate) fn items_json(items: &[Any]) -> Result<Value> {
    Ok(items
        .iter()
        .map(proto::decode_any_to_item_json)
        .collect::<proto::Result<Value>>()?)
}

fn prepare_update_item(
    type_name: &str,
    id: &str,
    mut dynamic: proto::DynamicMessage,
    current: &HashMap<String, (Any, Value)>,
) -> Result<Any> {
    if let Some((prev_any, prev_json)) = current.get(id)
        && proto::parse_any_type_name(&prev_any.type_url).ok() == Some(type_name)
    {
        // Compare canonicalized protobuf JSON so JS/TS integer-valued floats
        // (e.g. `1` vs `1.0`), numeric int64s, and camelCase keys match.
        let canonical = proto::encode_dynamic_json(&dynamic)?;
        if canonical.get("definition") == prev_json.get("definition") {
            if type_name == FootprintInstance::full_name()
                && (canonical.get("position") != prev_json.get("position")
                    || canonical.get("orientation") != prev_json.get("orientation"))
            {
                let mut fp: FootprintInstance = dynamic.transcode_to()?;
                let old: FootprintInstance = prev_any.to_msg()?;
                let edited_fields = [
                    edited_field_placement(&fp.reference_field, &old.reference_field),
                    edited_field_placement(&fp.value_field, &old.value_field),
                    edited_field_placement(&fp.datasheet_field, &old.datasheet_field),
                    edited_field_placement(&fp.description_field, &old.description_field),
                ];
                let target = fp.position.unwrap_or_default();
                let angle = fp.orientation.map_or(0.0, |a| a.value_degrees);
                fp.position = old.position;
                fp.orientation = old.orientation;
                let fp = geometry::translate_footprint(fp, &target)?;
                let mut fp = geometry::rotate_footprint(fp, angle)?;
                restore_edited_fields(&mut fp, edited_fields);
                return Ok(Any::from_msg(&fp)?);
            }
            if type_name == SchematicSymbolInstance::full_name() {
                dynamic.clear_field_by_name("definition");
            }
        }
    }

    Ok(Any {
        type_url: format!("type.googleapis.com/{type_name}"),
        value: dynamic.encode_to_vec(),
    })
}

#[derive(Default)]
struct EditedFieldPose {
    position: Option<proto::kiapi::common::types::Vector2>,
    angle: Option<proto::kiapi::common::types::Angle>,
}

fn edited_field_placement(incoming: &Option<Field>, previous: &Option<Field>) -> EditedFieldPose {
    let Some(in_text) = incoming
        .as_ref()
        .and_then(|f| f.text.as_ref())
        .and_then(|bt| bt.text.as_ref())
    else {
        return EditedFieldPose::default();
    };
    let prev_text = previous
        .as_ref()
        .and_then(|f| f.text.as_ref())
        .and_then(|bt| bt.text.as_ref());
    let prev_pos = prev_text.and_then(|t| t.position).unwrap_or_default();
    let in_angle = in_text
        .attributes
        .as_ref()
        .and_then(|a| a.angle)
        .map_or(0.0, |a| a.value_degrees);
    let prev_angle = prev_text
        .and_then(|t| t.attributes.as_ref())
        .and_then(|a| a.angle)
        .map_or(0.0, |a| a.value_degrees);
    EditedFieldPose {
        position: in_text.position.filter(|&in_pos| in_pos != prev_pos),
        angle: (!angles_equivalent(in_angle, prev_angle)).then_some(
            proto::kiapi::common::types::Angle {
                value_degrees: in_angle,
            },
        ),
    }
}

fn angles_equivalent(a: f64, b: f64) -> bool {
    if !a.is_finite() || !b.is_finite() {
        return false;
    }
    let diff = (a - b).rem_euclid(360.0);
    diff < 1e-9 || (360.0 - diff) < 1e-9
}

fn restore_edited_fields(fp: &mut FootprintInstance, edited: [EditedFieldPose; 4]) {
    let slots = [
        &mut fp.reference_field,
        &mut fp.value_field,
        &mut fp.datasheet_field,
        &mut fp.description_field,
    ];
    for (slot, pose) in slots.into_iter().zip(edited) {
        let Some(text) = slot
            .as_mut()
            .and_then(|f| f.text.as_mut())
            .and_then(|bt| bt.text.as_mut())
        else {
            continue;
        };
        if let Some(pos) = pose.position {
            text.position = Some(pos);
        }
        if let Some(angle) = pose.angle {
            let attrs = text.attributes.get_or_insert_with(Default::default);
            attrs.angle = Some(angle);
        }
    }
}

fn parse_object_types(types: Option<&[String]>) -> Result<Vec<KiCadObjectType>> {
    let Some(names) = types else {
        return Ok(Vec::new());
    };
    let mut out = Vec::with_capacity(names.len());
    for name in names {
        let parsed = KiCadObjectType::from_str_name(name)
            .with_context(|| format!("unknown KiCadObjectType `{name}`"))?;
        out.push(parsed);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prepare_update_item_matches_js_normalized_definitions_and_transforms_footprints() {
        use proto::kiapi::{
            board::types::{Footprint, Footprint3DModel, Pad, PadStack},
            common::types::{Angle, Vector2, Vector3D},
            schematic::types::{SchematicPin, SchematicSymbol, SchematicSymbolChild},
        };

        let pad = Pad {
            number: "1".into(),
            position: Some(Vector2 {
                x_nm: 9_175_000,
                y_nm: 20_000_000,
            }),
            pad_stack: Some(PadStack {
                angle: Some(Angle { value_degrees: 0.0 }),
                ..Default::default()
            }),
            ..Default::default()
        };
        let model = Footprint3DModel {
            filename: "R_0603.step".into(),
            scale: Some(Vector3D {
                x_nm: 1.0,
                y_nm: 1.0,
                z_nm: 1.0,
            }),
            opacity: 1.0,
            visible: true,
            ..Default::default()
        };
        let fp = FootprintInstance {
            id: Some(Kiid {
                value: "fp-uuid".into(),
            }),
            position: Some(Vector2 {
                x_nm: 10_000_000,
                y_nm: 20_000_000,
            }),
            orientation: Some(Angle { value_degrees: 0.0 }),
            definition: Some(Footprint {
                items: vec![
                    Any::from_msg(&pad).expect("pack pad"),
                    Any::from_msg(&model).expect("pack 3d model"),
                ],
                ..Default::default()
            }),
            ..Default::default()
        };
        let fp_any = Any::from_msg(&fp).expect("pack footprint");
        let fp_json = proto::decode_any_to_item_json(&fp_any).expect("encode footprint");
        let mut current = HashMap::new();
        current.insert("fp-uuid".to_owned(), (fp_any, fp_json["data"].clone()));

        // Simulate a JS/TS MCP client converting `1.0` -> `1` and `90.0` ->
        // `90`.
        let mut incoming_fp = fp_json["data"].as_object().expect("fp object").clone();
        incoming_fp.insert(
            "position".into(),
            json!({ "x_nm": 50_000_000, "y_nm": 50_000_000 }),
        );
        incoming_fp.insert("orientation".into(), json!({ "value_degrees": 90 }));
        let model_json = &mut incoming_fp["definition"]["items"][1];
        model_json["opacity"] = json!(1);
        model_json["scale"] = json!({ "x_nm": 1, "y_nm": 1, "z_nm": 1 });

        let prepared_fp = prepare_update_item(
            &FootprintInstance::full_name(),
            "fp-uuid",
            proto::decode_dynamic_json(&FootprintInstance::full_name(), Value::Object(incoming_fp))
                .expect("decode incoming fp"),
            &current,
        )
        .expect("prepare footprint update");
        let updated_fp: FootprintInstance = prepared_fp.to_msg().expect("decode updated fp");
        let updated_pad: Pad = updated_fp.definition.as_ref().expect("def").items[0]
            .to_msg()
            .expect("decode updated pad");
        assert_eq!(
            updated_pad.position,
            Some(Vector2 {
                x_nm: 50_000_000,
                y_nm: 50_825_000,
            })
        );

        // Schematic symbol with JS-normalized integer floats in its definition
        // must still have `definition` stripped; genuinely edited
        // definitions stay intact.
        let pin = SchematicPin {
            number: "1".into(),
            name: "~".into(),
            position: Some(Vector2 {
                x_nm: 0,
                y_nm: -3_810_000,
            }),
            ..Default::default()
        };
        let sym = SchematicSymbolInstance {
            id: Some(Kiid {
                value: "sym-uuid".into(),
            }),
            definition: Some(SchematicSymbol {
                items: vec![SchematicSymbolChild {
                    item: Some(Any::from_msg(&pin).expect("pack pin")),
                    ..Default::default()
                }],
                ..Default::default()
            }),
            ..Default::default()
        };
        let sym_any = Any::from_msg(&sym).expect("pack symbol");
        let sym_json = proto::decode_any_to_item_json(&sym_any).expect("encode symbol");
        current.insert("sym-uuid".to_owned(), (sym_any, sym_json["data"].clone()));

        let mut unchanged_sym = sym_json["data"].as_object().expect("sym object").clone();
        unchanged_sym["definition"]["items"][0]["item"]["position"] =
            json!({ "x_nm": 0, "y_nm": -3_810_000 });
        let stripped = prepare_update_item(
            &SchematicSymbolInstance::full_name(),
            "sym-uuid",
            proto::decode_dynamic_json(
                &SchematicSymbolInstance::full_name(),
                Value::Object(unchanged_sym),
            )
            .expect("decode unchanged sym"),
            &current,
        )
        .expect("prepare unchanged symbol update");
        let decoded_sym: SchematicSymbolInstance = stripped.to_msg().expect("decode symbol");
        assert!(decoded_sym.definition.is_none());

        let mut edited_sym = sym_json["data"].as_object().expect("sym object").clone();
        edited_sym["definition"]["items"][0]["item"]["name"] = json!("IN");
        let kept = prepare_update_item(
            &SchematicSymbolInstance::full_name(),
            "sym-uuid",
            proto::decode_dynamic_json(
                &SchematicSymbolInstance::full_name(),
                Value::Object(edited_sym),
            )
            .expect("decode edited sym"),
            &current,
        )
        .expect("prepare edited symbol update");
        let decoded_edited: SchematicSymbolInstance = kept.to_msg().expect("decode edited symbol");
        assert!(decoded_edited.definition.is_some());
    }

    #[test]
    fn item_update_rejects_unknown_fields() {
        let err = serde_json::from_value::<ItemUpdate>(json!({
            "type": "kiapi.board.types.Track",
            "data": {},
            "id": "unexpected",
        }))
        .expect_err("unknown field should fail deserialization");
        assert!(err.to_string().contains("unknown field"));
    }

    #[test]
    fn prepare_update_item_preserves_explicit_field_edits_independently_of_default_angles() {
        use proto::kiapi::{
            board::types::{BoardText, Field, Footprint},
            common::types::{Angle, Text, TextAttributes, Vector2},
        };

        let fp = FootprintInstance {
            id: Some(Kiid {
                value: "fp-uuid".into(),
            }),
            position: Some(Vector2 {
                x_nm: 10_000_000,
                y_nm: 20_000_000,
            }),
            orientation: Some(Angle { value_degrees: 0.0 }),
            reference_field: Some(Field {
                text: Some(BoardText {
                    text: Some(Text {
                        text: "R1".into(),
                        position: Some(Vector2 {
                            x_nm: 10_000_000,
                            y_nm: 19_000_000,
                        }),
                        attributes: Some(TextAttributes {
                            angle: Some(Angle { value_degrees: 0.0 }),
                            ..Default::default()
                        }),
                        ..Default::default()
                    }),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            value_field: Some(Field {
                text: Some(BoardText {
                    text: Some(Text {
                        text: "10k".into(),
                        position: Some(Vector2 {
                            x_nm: 10_000_000,
                            y_nm: 21_000_000,
                        }),
                        attributes: Some(TextAttributes {
                            angle: Some(Angle { value_degrees: 0.0 }),
                            ..Default::default()
                        }),
                        ..Default::default()
                    }),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            datasheet_field: Some(Field {
                text: Some(BoardText {
                    text: Some(Text {
                        text: "~".into(),
                        position: Some(Vector2 {
                            x_nm: 10_000_000,
                            y_nm: 22_000_000,
                        }),
                        attributes: Some(TextAttributes {
                            angle: Some(Angle {
                                value_degrees: 45.0,
                            }),
                            ..Default::default()
                        }),
                        ..Default::default()
                    }),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            definition: Some(Footprint::default()),
            ..Default::default()
        };
        let fp_any = Any::from_msg(&fp).expect("pack footprint");
        let fp_json = proto::decode_any_to_item_json(&fp_any).expect("encode footprint");
        let mut current = HashMap::new();
        current.insert("fp-uuid".to_owned(), (fp_any, fp_json["data"].clone()));

        // 1. Omitting default zero angle (`None` vs `Some(0.0)`) must NOT block
        //    translation; changing only value_field's angle still translates
        //    value_field's position with the footprint; omitting an optional
        //    field (`datasheet_field`) leaves it `None` instead of fabricating
        //    a bogus `(0, 0)` field.
        let mut angle_only = fp_json["data"].as_object().expect("fp object").clone();
        angle_only.insert(
            "position".into(),
            json!({ "x_nm": 50_000_000, "y_nm": 50_000_000 }),
        );
        angle_only.remove("datasheet_field");
        angle_only["reference_field"]["text"]["text"]["attributes"]
            .as_object_mut()
            .expect("ref attrs")
            .remove("angle");
        angle_only["value_field"]["text"]["text"]["attributes"]["angle"] =
            json!({ "value_degrees": 90.0 });

        let prepared = prepare_update_item(
            &FootprintInstance::full_name(),
            "fp-uuid",
            proto::decode_dynamic_json(&FootprintInstance::full_name(), Value::Object(angle_only))
                .expect("decode angle_only"),
            &current,
        )
        .expect("prepare footprint update with omitted zero angle and angle-only edit");
        let updated: FootprintInstance = prepared.to_msg().expect("decode updated fp");
        assert!(
            updated.datasheet_field.is_none(),
            "omitted optional field must stay None rather than fabricating a (0, 0) Field"
        );
        assert_eq!(
            updated
                .reference_field
                .and_then(|f| f.text)
                .and_then(|bt| bt.text)
                .and_then(|t| t.position),
            Some(Vector2 {
                x_nm: 50_000_000,
                y_nm: 49_000_000,
            })
        );
        let val_text = updated
            .value_field
            .and_then(|f| f.text)
            .and_then(|bt| bt.text)
            .expect("value text");
        assert_eq!(
            val_text.position,
            Some(Vector2 {
                x_nm: 50_000_000,
                y_nm: 51_000_000,
            })
        );
        assert_eq!(
            val_text
                .attributes
                .and_then(|a| a.angle)
                .map(|a| a.value_degrees),
            Some(90.0)
        );

        // 2. Explicitly moving reference_field alongside footprint move
        //    preserves the caller's target position without double-shifting.
        let mut explicit_pos = fp_json["data"].as_object().expect("fp object").clone();
        explicit_pos.insert(
            "position".into(),
            json!({ "x_nm": 50_000_000, "y_nm": 50_000_000 }),
        );
        explicit_pos["reference_field"]["text"]["text"]["position"] =
            json!({ "x_nm": 50_000_000, "y_nm": 47_000_000 });
        let prepared_pos = prepare_update_item(
            &FootprintInstance::full_name(),
            "fp-uuid",
            proto::decode_dynamic_json(
                &FootprintInstance::full_name(),
                Value::Object(explicit_pos),
            )
            .expect("decode explicit_pos"),
            &current,
        )
        .expect("prepare footprint update with explicit field move");
        let updated_pos: FootprintInstance = prepared_pos.to_msg().expect("decode updated fp");
        assert_eq!(
            updated_pos
                .reference_field
                .and_then(|f| f.text)
                .and_then(|bt| bt.text)
                .and_then(|t| t.position),
            Some(Vector2 {
                x_nm: 50_000_000,
                y_nm: 47_000_000,
            })
        );
    }

    #[test]
    fn standalone_pcb_field_stops_the_entire_batch_before_ipc() {
        let mut session = Session::new(crate::Config {
            allow_writes: true,
            ..Default::default()
        })
        .expect("writable session");
        let doc = DocumentSpecifier {
            r#type: proto::kiapi::common::types::DocumentType::DoctypePcb as i32,
            ..Default::default()
        };
        let board = session.remember(doc).expect("remember test board");
        let handle = board["handle"].as_str().expect("board handle");
        let items = serde_json::from_value(json!([
            {"type":"kiapi.board.types.BoardText", "data":{"id":{"value":"text-id"}}},
            {"type":"kiapi.board.types.Field", "data":{"text":{"parent":{"value":"parent-id"}}}}
        ]))
        .expect("valid request items");
        let error = session
            .update_items(handle, items)
            .expect_err("field requires parent");
        assert!(error.to_string().contains("parent-id"));
        assert!(session.client.is_none());
    }

    #[test]
    fn update_items_rejects_empty_batch_blank_uuid_and_duplicate_uuid() {
        let mut session = Session::new(crate::Config {
            allow_writes: true,
            ..Default::default()
        })
        .expect("create session");
        let doc = DocumentSpecifier {
            r#type: proto::kiapi::common::types::DocumentType::DoctypePcb as i32,
            ..Default::default()
        };
        let handle = session.remember(doc).expect("remember doc")["handle"]
            .as_str()
            .expect("handle")
            .to_owned();

        let err = session
            .update_items(&handle, Vec::new())
            .expect_err("empty update_items batch must fail closed");
        assert!(err.to_string().contains("at least one item"));

        let blank_id_err = session
            .update_items(
                &handle,
                vec![ItemUpdate {
                    type_name: "kiapi.board.types.Track".into(),
                    data: json!({ "id": { "value": "   " } })
                        .as_object()
                        .expect("object")
                        .clone(),
                }],
            )
            .expect_err("blank UUID on any item must fail closed");
        assert!(blank_id_err.to_string().contains("non-empty UUID"));

        let fp_with_def = ItemUpdate {
            type_name: FootprintInstance::full_name(),
            data: json!({
                "id": { "value": "fp-1" },
                "definition": {},
            })
            .as_object()
            .expect("object")
            .clone(),
        };
        let fp_without_def = ItemUpdate {
            type_name: FootprintInstance::full_name(),
            data: json!({ "id": { "value": "fp-1" } })
                .as_object()
                .expect("object")
                .clone(),
        };
        let dup_err = session
            .update_items(&handle, vec![fp_with_def, fp_without_def])
            .expect_err("duplicate UUID across mixed definition/non-definition entries must fail");
        assert!(dup_err.to_string().contains("duplicate item UUID"));

        // Nested KIID types (e.g. DrillChart via table.id) are recognized for
        // UUID validation and deduplication.
        let chart = ItemUpdate {
            type_name: "kiapi.board.types.DrillChart".into(),
            data: json!({ "table": { "id": { "value": "chart-1" } } })
                .as_object()
                .expect("object")
                .clone(),
        };
        let chart_dup_err = session
            .update_items(&handle, vec![chart.clone(), chart])
            .expect_err("duplicate DrillChart nested UUID must fail closed");
        assert!(chart_dup_err.to_string().contains("duplicate item UUID"));
    }

    #[test]
    fn delete_items_rejects_blank_ids_before_ipc() {
        let mut session = Session::new(crate::Config {
            allow_writes: true,
            ..Default::default()
        })
        .expect("create session");
        let doc = DocumentSpecifier {
            r#type: proto::kiapi::common::types::DocumentType::DoctypePcb as i32,
            ..Default::default()
        };
        let handle = session.remember(doc).expect("remember doc")["handle"]
            .as_str()
            .expect("handle")
            .to_owned();
        let err = session
            .delete_items(&handle, &["   ".to_owned()])
            .expect_err("blank UUID must be rejected before IPC");
        assert!(err.to_string().contains("non-empty"));
    }

    #[test]
    fn indeterminate_write_errors_flag_response_failures_and_exclude_api_errors() {
        assert!(is_indeterminate_write_error(&ClientError::Response(
            "bad envelope".into()
        )));
        assert!(!is_indeterminate_write_error(&ClientError::Api {
            code: proto::kiapi::common::ApiStatusCode::AsBadRequest,
            message: "bad request".into(),
        }));
    }
}
