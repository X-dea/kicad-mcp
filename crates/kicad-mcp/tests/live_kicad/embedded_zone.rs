//! Footprint transforms for an embedded copper zone.

use std::fs;

use serde_json::{Value, json};

use super::{LiveMcpClient, kicad_cli};

#[tokio::test]
#[ignore = "requires local KiCad installation with standard footprint libraries"]
async fn footprint_embedded_zone_roundtrip_matches_native_placement() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let project_dir = tmp.path().join("zone_fp");
    fs::create_dir_all(&project_dir).expect("create project dir");

    let args = vec![
        "--headless".into(),
        "--kicad-cli".into(),
        kicad_cli().to_string_lossy().into_owned(),
        "--allow-writes".into(),
    ];
    LiveMcpClient::run(&project_dir, &args, verify_embedded_zone).await;
}

async fn verify_embedded_zone(mut client: LiveMcpClient) {
    let pcb = client
        .call_ok(
            "open_document",
            json!({ "path": "zone_fp.kicad_pcb", "kind": "pcb", "create": true }),
        )
        .await;
    let pcb_handle = pcb["handle"].as_str().expect("pcb handle").to_owned();

    let extract_zone_nodes = |fp: &Value| -> Value {
        fp["data"]["definition"]["items"]
            .as_array()
            .expect("def items")
            .iter()
            .find(|it| {
                it["@type"]
                    .as_str()
                    .is_some_and(|t| t.ends_with("kiapi.board.types.Zone"))
            })
            .expect("footprint has embedded Zone")["outline"]["polygons"][0]["outline"]["nodes"]
            .clone()
    };

    let placed = client
        .call_ok(
            "pcb_place_footprints",
            json!({
                "handle": pcb_handle,
                "verbose": true,
                "footprints": [
                    {
                        "library_id": "Connector_Coaxial:U.FL_Hirose_U.FL-R-SMT-1_Vertical",
                        "x_mm": 10.0,
                        "y_mm": 20.0,
                        "reference": "J1",
                        "angle_deg": 0.0,
                    },
                    {
                        "library_id": "Connector_Coaxial:U.FL_Hirose_U.FL-R-SMT-1_Vertical",
                        "x_mm": 50.0,
                        "y_mm": 60.0,
                        "reference": "J2",
                        "angle_deg": 90.0,
                    },
                ],
            }),
        )
        .await;
    let placed_arr = placed.as_array().expect("placed footprints array");
    let fp_a = &placed_arr[0];
    let fp_b = &placed_arr[1];

    let _nodes_a_before = extract_zone_nodes(fp_a);
    let nodes_b_native = extract_zone_nodes(fp_b);

    // At +90 degrees the positive local X edge extends 1.1 mm upwards.
    let tracks = client.call_ok("pcb_add_tracks", json!({
        "handle": pcb_handle,
        "tracks": [
            { "start_mm": {"x_mm": 9, "y_mm": 20}, "end_mm": {"x_mm": 11, "y_mm": 20} },
            { "start_mm": {"x_mm": 49, "y_mm": 58.94}, "end_mm": {"x_mm": 51, "y_mm": 58.94}, "width_mm": 0.1 },
            { "start_mm": {"x_mm": 49, "y_mm": 60}, "end_mm": {"x_mm": 51, "y_mm": 60}, "layer": "BL_B_Cu" }
        ]
    })).await;
    let audit = client
        .call_ok("pcb_audit_geometry", json!({"handle": pcb_handle}))
        .await;
    assert_eq!(audit["checked_keepouts"], 0, "{audit}");
    let drc = client
        .call_ok(
            "pcb_drc",
            json!({
                "handle": pcb_handle, "schematic_parity": false, "report_all_track_errors": true
            }),
        )
        .await;
    let markers = drc["violations"].as_array().expect("DRC markers");
    for (i, track) in tracks
        .as_array()
        .expect("created tracks")
        .iter()
        .enumerate()
    {
        let blocked = markers.iter().any(|m| {
            m["type"] == "DRCET_ALLOWED_ITEMS"
                && m["items"]
                    .as_array()
                    .is_some_and(|ids| ids.contains(&track["id"]))
        });
        assert_eq!(blocked, i < 2, "track {i}: {drc}");
    }

    // Move + rotate J1 to match J2's exact position and angle, then re-read.
    let moved = client
        .call_ok(
            "pcb_move_footprints",
            json!({
                "handle": pcb_handle,
                "verbose": true,
                "moves": [{
                    "reference": "J1",
                    "x_mm": 50.0,
                    "y_mm": 60.0,
                    "angle_deg": 90.0,
                }],
            }),
        )
        .await;
    let nodes_a_after = extract_zone_nodes(&moved[0]);

    assert_eq!(
        nodes_a_after, nodes_b_native,
        "moved+rotated footprint embedded Zone.outline must match native KiCad placement"
    );
}
