//! Schematic BOM/PDF exports, native PCB keepout rule areas, and expanded
//! geometry/SI/silkscreen audits against live KiCad 11.

use std::{fs, path::PathBuf};

use serde_json::json;

use super::{LiveMcpClient, kicad_cli};

#[tokio::test]
#[ignore = "requires local KiCad installation with standard symbol & footprint libraries"]
async fn schematic_bom_pdf_native_keepouts_and_stackup_geometry_audits_work_live() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let project_dir = tmp.path().join("audit_demo");
    fs::create_dir_all(&project_dir).expect("create project dir");

    let args = vec![
        "--headless".into(),
        "--kicad-cli".into(),
        kicad_cli().to_string_lossy().into_owned(),
        "--allow-writes".into(),
    ];
    let dir_clone = project_dir.clone();
    LiveMcpClient::run(&project_dir, &args, move |client| {
        verify_keepouts_bom_and_audits(client, dir_clone)
    })
    .await;
}

async fn verify_keepouts_bom_and_audits(mut client: LiveMcpClient, project_dir: PathBuf) {
    // 1. Create a small schematic and verify BOM + PDF exports return verified
    //    non-empty files.
    let sch = client
        .call_ok(
            "open_document",
            json!({ "path": "audit_demo.kicad_sch", "create": true }),
        )
        .await;
    let sch_handle = sch["handle"].as_str().expect("sch handle").to_owned();

    let placed = client
        .call_ok(
            "sch_place_symbols",
            json!({
                "handle": sch_handle,
                "symbols": [
                    {
                        "library_id": "Device:R",
                        "x_mm": 88.9,
                        "y_mm": 63.5,
                        "reference": "R1",
                        "value": "10k",
                        "footprint": "Resistor_SMD:R_0603_1608Metric",
                    },
                    {
                        "library_id": "Device:R",
                        "x_mm": 101.6,
                        "y_mm": 63.5,
                        "reference": "R2",
                        "value": "10k",
                        "footprint": "Resistor_SMD:R_0603_1608Metric",
                    },
                ],
            }),
        )
        .await;
    let r1_p1 = &placed[0]["pins"][0];
    let r1_p2 = &placed[0]["pins"][1];
    let r2_p1 = &placed[1]["pins"][0];
    let r2_p2 = &placed[1]["pins"][1];
    let pt = |v: &serde_json::Value| {
        json!({
            "x_mm": v["x_mm"].as_f64().expect("x"),
            "y_mm": v["y_mm"].as_f64().expect("y"),
        })
    };
    client
        .call_ok(
            "sch_add_labels",
            json!({
                "handle": sch_handle,
                "labels": [
                    { "text": "+12V", "x_mm": pt(r1_p1)["x_mm"], "y_mm": pt(r1_p1)["y_mm"] },
                    { "text": "+3V3", "x_mm": pt(r1_p2)["x_mm"], "y_mm": pt(r1_p2)["y_mm"] },
                    { "text": "+3V3", "x_mm": pt(r2_p1)["x_mm"], "y_mm": pt(r2_p1)["y_mm"] },
                    { "text": "GND", "x_mm": pt(r2_p2)["x_mm"], "y_mm": pt(r2_p2)["y_mm"] },
                ],
            }),
        )
        .await;
    client
        .call_ok("save_document", json!({ "handle": sch_handle }))
        .await;

    let bom_res = client
        .call_ok(
            "sch_export",
            json!({
                "handle": sch_handle,
                "output_path": "out/bom.csv",
                "format": "bom",
            }),
        )
        .await;
    assert!(
        bom_res["output_files"]
            .as_array()
            .is_some_and(|files| files.len() == 1 && files[0]["bytes"].as_u64().unwrap_or(0) > 0),
        "BOM export should report non-empty output_files: {bom_res}"
    );
    let bom_csv = fs::read_to_string(project_dir.join("out/bom.csv")).expect("read bom.csv");
    assert!(
        bom_csv.lines().count() == 2 && bom_csv.contains("R1,R2") && bom_csv.contains("10k"),
        "BOM CSV should contain R1, R2, and 10k:\n{bom_csv}"
    );

    client
        .call_ok(
            "sch_export",
            json!({
                "handle": sch_handle, "output_path": "out/parts.csv",
                "format": "bom", "group_symbols": false
            }),
        )
        .await;
    let parts = fs::read_to_string(project_dir.join("out/parts.csv")).expect("read parts");
    assert_eq!(parts.lines().count(), 3, "{parts}");
    assert!(
        parts.contains("\"R1\"") && parts.contains("\"R2\""),
        "{parts}"
    );

    let pdf_res = client
        .call_ok(
            "sch_export",
            json!({
                "handle": sch_handle,
                "output_path": "out/schematic.pdf",
                "format": "pdf",
            }),
        )
        .await;
    assert!(
        pdf_res["output_files"]
            .as_array()
            .is_some_and(|files| files.len() == 1 && files[0]["bytes"].as_u64().unwrap_or(0) > 0),
        "PDF export should report non-empty output_files: {pdf_res}"
    );
    let pdf_bytes = fs::read(project_dir.join("out/schematic.pdf")).expect("read schematic.pdf");
    assert_eq!(&pdf_bytes[..4], b"%PDF", "expected valid PDF header");

    // 2. Create a 4-layer PCB with an RF keepout rule area and split In2_Cu
    //    power zones (+12V on left, +3V3 on right).
    let pcb = client
        .call_ok(
            "open_document",
            json!({ "path": "audit_demo.kicad_pcb", "kind": "pcb", "create": true }),
        )
        .await;
    let pcb_handle = pcb["handle"].as_str().expect("pcb handle").to_owned();

    client
        .call_ok(
            "pcb_set_layers",
            json!({ "handle": pcb_handle, "copper_layers": 4 }),
        )
        .await;
    client
        .call_ok(
            "pcb_update_from_sch",
            json!({ "handle": pcb_handle, "schematic_handle": sch_handle }),
        )
        .await;
    client
        .call_ok(
            "pcb_add_board_outline",
            json!({
                "handle": pcb_handle,
                "top_left_mm": { "x_mm": 0.0, "y_mm": 0.0 },
                "bottom_right_mm": { "x_mm": 50.0, "y_mm": 30.0 },
            }),
        )
        .await;
    client
        .call_ok(
            "pcb_move_footprints",
            json!({
                "handle": pcb_handle,
                "moves": [
                    { "reference": "R1", "x_mm": 10.0, "y_mm": 15.0, "val_visible": false },
                    { "reference": "R2", "x_mm": 35.0, "y_mm": 15.0, "val_visible": false },
                ],
            }),
        )
        .await;

    let disabled = client
        .call_err(
            "pcb_add_keepout",
            json!({
                "handle": pcb_handle,
                "layers": ["BL_F_Cu", "BL_In3_Cu"],
                "top_left_mm": { "x_mm": 40.0, "y_mm": 0.0 },
                "bottom_right_mm": { "x_mm": 50.0, "y_mm": 10.0 },
                "refill": false,
            }),
        )
        .await;
    assert!(disabled.contains("BL_In3_Cu"), "{disabled}");
    let summary = client
        .call_ok("pcb_summary", json!({"handle": pcb_handle}))
        .await;
    assert_eq!(summary["zone_count"], 0, "{summary}");

    // Native RF keepout across all 4 copper layers at top-right corner.
    let keepout_res = client
        .call_ok(
            "pcb_add_keepout",
            json!({
                "handle": pcb_handle,
                "name": "RF_ANTENNA",
                "top_left_mm": { "x_mm": 40.0, "y_mm": 0.0 },
                "bottom_right_mm": { "x_mm": 50.0, "y_mm": 10.0 },
                "refill": false,
            }),
        )
        .await;
    assert_eq!(keepout_res["keepouts"][0]["kind"], json!("rule_area"));
    assert_eq!(keepout_res["keepouts"][0]["name"], json!("RF_ANTENNA"));
    assert_eq!(
        keepout_res["keepouts"][0]["layers"]
            .as_array()
            .expect("layers")
            .len(),
        4
    );

    // H1 is 3.5 mm from the In1_Cu trace centerline and 3.375 mm from its edge.
    client
        .call_ok(
            "pcb_place_footprints",
            json!({
                "handle": pcb_handle,
                "footprints": [{
                    "library_id": "MountingHole:MountingHole_3.2mm_M3",
                    "reference": "H1", "x_mm": 8, "y_mm": 8.5
                }]
            }),
        )
        .await;

    // Add split power zones on In2_Cu (+12V left [2..20], +3V3 right [24..46])
    // and refill so KiCad populates filled_polygons.
    client
        .call_ok(
            "pcb_add_zone",
            json!({
                "handle": pcb_handle,
                "net": "+12V",
                "top_left_mm": { "x_mm": 2.0, "y_mm": 2.0 },
                "bottom_right_mm": { "x_mm": 20.0, "y_mm": 28.0 },
                "layers": ["BL_In2_Cu"],
                "refill": false,
            }),
        )
        .await;
    client
        .call_ok(
            "pcb_add_zone",
            json!({
                "handle": pcb_handle,
                "net": "+3V3",
                "top_left_mm": { "x_mm": 24.0, "y_mm": 2.0 },
                "bottom_right_mm": { "x_mm": 48.0, "y_mm": 28.0 },
                "layers": ["BL_In2_Cu"],
                "refill": true,
            }),
        )
        .await;

    // Deliberately add:
    // - a trace intruding into RF_ANTENNA keepout,
    // - a trace on forbidden In1_Cu GND layer,
    // - a B_Cu trace crossing the In2_Cu split gap (x=10 -> x=30).
    let tracks = client
        .call_ok(
            "pcb_add_tracks",
            json!({
                "handle": pcb_handle,
                "tracks": [
                    {
                        "start_mm": { "x_mm": 42.0, "y_mm": 5.0 },
                        "end_mm": { "x_mm": 48.0, "y_mm": 5.0 },
                        "width_mm": 0.25,
                        "layer": "BL_F_Cu",
                        "net": "+3V3",
                    },
                    {
                        "start_mm": { "x_mm": 5.0, "y_mm": 5.0 },
                        "end_mm": { "x_mm": 12.0, "y_mm": 5.0 },
                        "width_mm": 0.25,
                        "layer": "BL_In1_Cu",
                        "net": "GND",
                    },
                    {
                        "start_mm": { "x_mm": 10.0, "y_mm": 20.0 },
                        "end_mm": { "x_mm": 30.0, "y_mm": 20.0 },
                        "width_mm": 0.25,
                        "layer": "BL_B_Cu",
                        "net": "+3V3",
                    },
                ],
            }),
        )
        .await;

    let audit = client
        .call_ok(
            "pcb_audit_geometry",
            json!({
                "handle": pcb_handle,
                "forbid_trace_layers": ["BL_In1_Cu"],
                "reference_plane_checks": [
                    { "signal_layer": "BL_B_Cu", "reference_layer": "BL_In2_Cu" },
                ],
                "silkscreen": {},
            }),
        )
        .await;
    assert_eq!(audit["passed"], json!(false), "audit should fail: {audit}");
    assert_eq!(audit["checked_keepouts"], 0, "{audit}");
    assert_eq!(audit["keepout_violation_count"], 0, "{audit}");
    let drc = client
        .call_ok(
            "pcb_drc",
            json!({
                "handle": pcb_handle, "schematic_parity": false, "report_all_track_errors": true
            }),
        )
        .await;
    assert!(
        drc["violations"]
            .as_array()
            .expect("DRC markers")
            .iter()
            .any(|m| m["type"] == "DRCET_ALLOWED_ITEMS"
                && m["items"]
                    .as_array()
                    .is_some_and(|items| items.contains(&tracks[0]["id"]))),
        "KiCad should flag the track inside RF_ANTENNA: {drc}"
    );
    let stackup = audit["stackup_violations"].as_array().expect("stackup");
    assert!(
        stackup.iter().any(|v| v["kind"] == "forbidden_trace_layer"),
        "expected forbidden_trace_layer violation on BL_In1_Cu: {audit}"
    );
    assert!(
        stackup
            .iter()
            .any(|v| v["kind"] == "reference_plane_split_crossing"),
        "expected reference_plane_split_crossing violation for BL_B_Cu over BL_In2_Cu: {audit}"
    );
    assert_eq!(audit["silkscreen_coverage_pct"], json!(100.0));

    // The two circles cover separate traces. The native RF rule stays with DRC.
    let circles = client
        .call_ok(
            "pcb_audit_geometry",
            json!({
                "handle": pcb_handle,
                "auto_mounting_hole_radius_mm": 3.5,
                "keepouts": [{
                    "label": "manual", "center_mm": { "x_mm": 20, "y_mm": 21 }, "radius_mm": 1
                }]
            }),
        )
        .await;
    assert_eq!(circles["passed"], false, "{circles}");
    assert_eq!(circles["checked_keepouts"], 2, "{circles}");
    assert_eq!(circles["keepout_violation_count"], 2, "{circles}");
    let hits = circles["keepout_violations"]
        .as_array()
        .expect("circle hits");
    for (label, trace, distance) in [("H1", &tracks[1], 3.375), ("manual", &tracks[2], 0.875)] {
        assert!(
            hits.iter().any(|v| v["keepout"] == label
                && v["item_id"] == trace["id"]
                && v["edge_distance_mm"] == distance),
            "{circles}"
        );
    }

    // A rotated roundrect's corner is outside the copper but inside its box.
    let placed = client
        .call_ok(
            "pcb_place_footprints",
            json!({
                "handle": pcb_handle, "footprints": [{
                    "library_id": "Resistor_SMD:R_0603_1608Metric",
                    "reference": "R3", "x_mm": 25, "y_mm": 26, "angle_deg": 90
                }]
            }),
        )
        .await;
    let pad = &placed[0]["pads"][0];
    let x = pad["x_mm"].as_f64().expect("pad x");
    let y = pad["y_mm"].as_f64().expect("pad y");
    let traces = client.call_ok("pcb_add_tracks", json!({
        "handle": pcb_handle, "tracks": [
            {"start_mm": {"x_mm": x+0.35, "y_mm": y}, "end_mm": {"x_mm": x+2.0, "y_mm": y}},
            {"start_mm": {"x_mm": x-0.46, "y_mm": y+0.39}, "end_mm": {"x_mm": x-2.0, "y_mm": y+0.39}}
        ]
    })).await;
    client
        .call_ok(
            "pcb_add_texts",
            json!({
                "handle": pcb_handle, "texts": [{"text":"ALIGN", "x_mm":x, "y_mm":y}]
            }),
        )
        .await;
    let actual = client
        .call_ok(
            "pcb_audit_geometry",
            json!({
                "handle": pcb_handle, "silkscreen": {}
            }),
        )
        .await;
    let alignments = actual["alignment_violations"]
        .as_array()
        .expect("alignments");
    assert!(
        alignments
            .iter()
            .any(|a| a["track_id"] == traces[0]["id"] && a["reference"] == "R3"),
        "{actual}"
    );
    assert!(
        !alignments.iter().any(|a| a["track_id"] == traces[1]["id"]),
        "{actual}"
    );
    assert!(
        actual["silkscreen_violations"]
            .as_array()
            .expect("silkscreen")
            .iter()
            .any(|v| v["label"] == "ALIGN" && v["pad_reference"] == "R3"),
        "{actual}"
    );

    client
        .call_ok("close_document", json!({ "handle": pcb_handle }))
        .await;
    client
        .call_ok("close_document", json!({ "handle": sch_handle }))
        .await;

    // The placement tool cannot mark a symbol DNP. Edit the saved fixture
    // after closing it so the next headless export reads the new attribute.
    let path = project_dir.join("audit_demo.kicad_sch");
    let original = fs::read_to_string(&path).expect("read saved schematic");
    assert_eq!(original.matches("(dnp no)").count(), 2);
    fs::write(&path, original.replacen("(dnp no)", "(dnp yes)", 1)).expect("mark one part DNP");
    let reopened = client.call_ok("open_document", json!({"path": path})).await;
    for exclude in [true, false] {
        let mut args = json!({
            "handle": reopened["handle"], "output_path": "out/bom.csv", "format": "bom",
        });
        if !exclude {
            args["exclude_dnp"] = json!(false);
        }
        client.call_ok("sch_export", args).await;
        let csv = fs::read_to_string(project_dir.join("out/bom.csv")).expect("read revised BOM");
        assert_eq!(csv.lines().count(), if exclude { 2 } else { 3 }, "{csv}");
        assert_eq!(
            csv.lines().skip(1).any(|row| row.contains("DNP")),
            !exclude,
            "{csv}"
        );
    }
    client
        .call_ok("close_document", json!({"handle": reopened["handle"]}))
        .await;
}
