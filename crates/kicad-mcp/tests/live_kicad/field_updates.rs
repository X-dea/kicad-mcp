//! Standalone PCB field rejection and live field-angle reporting on rotated
//! footprints.

use serde_json::{Value, json};

use super::{LiveMcpClient, kicad_cli};

#[tokio::test]
#[ignore = "requires local KiCad installation with standard footprint libraries"]
async fn invalid_field_batches_leave_text_untouched_and_report_field_angles() {
    let tmp = tempfile::tempdir().expect("test project");
    let args = [
        "--headless".into(),
        "--kicad-cli".into(),
        kicad_cli().to_string_lossy().into_owned(),
        "--allow-writes".into(),
    ];
    LiveMcpClient::run(tmp.path(), &args, verify_field_updates).await;
}

async fn verify_field_updates(mut client: LiveMcpClient) {
    let path = "fields.kicad_pcb";
    let pcb = client
        .call_ok("open_document", json!({ "path": path, "create": true }))
        .await;
    let handle = &pcb["handle"];
    let placed = client
        .call_ok(
            "pcb_place_footprints",
            json!({
                "handle": handle,
                "footprints": [{
                    "reference": "C1",
                    "x_mm": 10,
                    "y_mm": 10,
                    "angle_deg": 90,
                    "library_id": "Capacitor_SMD:C_0603_1608Metric"
                }]
            }),
        )
        .await;
    let fp_id = &placed[0]["id"];
    let fp = get_item(&mut client, handle, fp_id).await;
    let field_id = &fp["data"]["reference_field"]["text"]["id"]["value"];
    let field = get_item(&mut client, handle, field_id).await;
    let texts = client
        .call_ok(
            "pcb_add_texts",
            json!({
                "handle": handle,
                "texts": [{ "text": "IN", "x_mm": 4.8, "y_mm": 6 }]
            }),
        )
        .await;
    let text_id = &texts[0]["id"];
    let mut text = get_item(&mut client, handle, text_id).await;
    text["data"]["text"]["position"]["x_nm"] = json!("5300000");
    let error = client
        .call_err(
            "update_items",
            json!({
                "handle": handle,
                "items": [text, field]
            }),
        )
        .await;
    assert!(
        error.contains("No edits sent") && error.contains(fp_id.as_str().expect("footprint UUID")),
        "{error}"
    );
    let unchanged = get_item(&mut client, handle, text_id).await;
    assert_eq!(unchanged["data"]["text"]["position"]["x_nm"], "4800000");

    let summary = client
        .call_ok("pcb_summary", json!({ "handle": handle }))
        .await;
    assert!(summary["footprints"][0]["ref_angle_deg"].is_number());
    let audit = client
        .call_ok(
            "pcb_audit_geometry",
            json!({ "handle": handle, "silkscreen": {} }),
        )
        .await;
    assert_eq!(audit["silkscreen_checks"]["require_horizontal"], true);
}

async fn get_item(client: &mut LiveMcpClient, handle: &Value, id: &Value) -> Value {
    let items = client
        .call_ok("get_items", json!({ "handle": handle, "ids": [id] }))
        .await;
    items[0].clone()
}
