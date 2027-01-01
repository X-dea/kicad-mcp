//! Batched schematic placement, PCB routing, ratsnest checks, and renders.

use std::{fs, path::PathBuf};

use serde_json::{Value, json};

use super::{LiveMcpClient, kicad_cli};

#[tokio::test]
#[ignore = "requires local KiCad installation with standard symbol & footprint libraries"]
async fn batched_placement_polylines_inset_zones_rules_ratsnest_and_png_renders_work_live() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let project_dir = tmp.path().join("led_demo");
    fs::create_dir_all(&project_dir).expect("create project dir");

    let args = vec![
        "--headless".into(),
        "--kicad-cli".into(),
        kicad_cli().to_string_lossy().into_owned(),
    ];
    let dir_clone = project_dir.clone();
    LiveMcpClient::run(&project_dir, &args, move |client| {
        verify_board_layout(client, dir_clone)
    })
    .await;
}

async fn verify_board_layout(mut client: LiveMcpClient, project_dir: PathBuf) {
    // 1. Compact load_libraries summary vs verbose opt-in.
    let compact_libs = client.call_ok("load_libraries", json!({})).await;
    assert!(
        compact_libs["loaded_count"].as_u64().expect("loaded_count") > 0,
        "expected loaded libraries: {compact_libs}"
    );
    assert!(
        compact_libs.get("libraries").is_none(),
        "compact load_libraries should omit full libraries array"
    );
    let verbose_libs = client
        .call_ok("load_libraries", json!({ "verbose": true }))
        .await;
    assert_eq!(
        verbose_libs["libraries"].as_array().expect("libs").len() as u64,
        verbose_libs["total_count"].as_u64().expect("total_count")
    );

    // 2. Ranked library_search + exact library nickname filter.
    let exact = client
        .call_ok(
            "library_search",
            json!({
                "queries": ["Device:R", "Connector_Generic:Conn_01x03", "Device:R*"],
                "exact": true
            }),
        )
        .await;
    assert_eq!(
        exact["found"],
        json!(["Device:R", "Connector_Generic:Conn_01x03"])
    );
    assert_eq!(exact["missing"], json!(["Device:R*"]));
    let lib_names = client
        .call_ok(
            "library_search",
            json!({ "kind": "symbol", "query": "Device", "libraries_only": true }),
        )
        .await;
    assert!(
        lib_names["libraries"]["Device"]
            .as_u64()
            .is_some_and(|count| count > 10),
        "libraries_only should report Device count in libraries map: {lib_names}"
    );
    let page1 = client
        .call_ok(
            "library_search",
            json!({ "kind": "symbol", "library": "Device", "limit": 3 }),
        )
        .await;
    let page2 = client
        .call_ok(
            "library_search",
            json!({ "kind": "symbol", "library": "Device", "offset": 3, "limit": 3 }),
        )
        .await;
    assert_eq!(page2["offset"], 3);
    assert_eq!(page1["total_matches"], page2["total_matches"]);
    for page in [&page1, &page2] {
        let items = page["items"].as_array().expect("library listing");
        assert_eq!(items.len(), 3);
        assert!(
            items
                .iter()
                .all(|id| id.as_str().expect("library ID").starts_with("Device:"))
        );
    }
    assert_ne!(page1["items"][0], page2["items"][0]);
    let led_search = client
        .call_ok(
            "library_search",
            json!({ "kind": "symbol", "query": "LED", "limit": 5 }),
        )
        .await;
    let led_matches = led_search["items"].as_array().expect("led items");
    assert_eq!(
        led_matches[0], "Device:LED",
        "exact symbol match Device:LED should rank first: {led_search}"
    );
    let scoped = client
        .call_ok(
            "library_search",
            json!({ "kind": "symbol", "query": "R", "library": "Device", "limit": 10 }),
        )
        .await;
    let scoped_matches = scoped["items"].as_array().expect("scoped items");
    assert_eq!(scoped_matches[0], "Device:R");
    assert!(
        scoped_matches
            .iter()
            .all(|id| id.as_str().expect("library ID").starts_with("Device:")),
        "library filter should restrict results to Device: {scoped}"
    );
    // Scoped search for "D" inside "Device" must only match entry names
    // containing "D", never unrelated entries like "Device:R".
    let scoped_d = client
        .call_ok(
            "library_search",
            json!({ "kind": "symbol", "query": "D", "library": "Device", "limit": 50 }),
        )
        .await;
    assert!(
        scoped_d["items"]
            .as_array()
            .expect("scoped_d items")
            .iter()
            .all(|id| id
                .as_str()
                .expect("library ID")
                .strip_prefix("Device:")
                .expect("entry in Device")
                .to_lowercase()
                .contains('d')),
        "scoped search should match D in each entry name: {scoped_d}"
    );

    // 3. Verify cleanup when a library symbol is missing.
    let sch = client
        .call_ok(
            "open_document",
            json!({ "path": "led_demo.kicad_sch", "create": true }),
        )
        .await;
    let sch_handle = sch["handle"].as_str().expect("sch handle").to_owned();

    let rollback_err = client
        .call_err(
            "sch_place_symbols",
            json!({
                "handle": sch_handle,
                "symbols": [
                    { "library_id": "Device:R", "x_mm": 50.8, "y_mm": 50.8, "reference": "R_BAD" },
                    { "library_id": "Device:__NONEXISTENT_SYMBOL__", "x_mm": 76.2, "y_mm": 50.8, "reference": "R_BAD2" },
                ],
            }),
        )
        .await;
    assert!(
        !rollback_err.is_empty(),
        "invalid symbol batch should fail closed"
    );
    let after_rollback = client
        .call_ok("sch_summary", json!({ "handle": sch_handle }))
        .await;
    assert_eq!(
        after_rollback["symbol_count"],
        json!(0),
        "the first symbol should be removed when the second library symbol is missing"
    );

    // Duplicate annotated (reference, unit) in one batch must fail closed
    // before mutating the schematic.
    let dup_ref_err = client
        .call_err(
            "sch_place_symbols",
            json!({
                "handle": sch_handle,
                "symbols": [
                    { "library_id": "Device:R", "x_mm": 50.8, "y_mm": 50.8, "reference": "R3" },
                    { "library_id": "Device:R", "x_mm": 76.2, "y_mm": 50.8, "reference": "R3" },
                ],
            }),
        )
        .await;
    assert!(
        dup_ref_err.contains("duplicate") && dup_ref_err.contains("R3"),
        "duplicate annotated reference should fail closed: {dup_ref_err}"
    );
    let after_dup = client
        .call_ok("sch_summary", json!({ "handle": sch_handle }))
        .await;
    assert_eq!(
        after_dup["symbol_count"],
        json!(0),
        "duplicate-reference rejection must not leave partial symbols behind"
    );

    // 4. Batch place R1 and D1 with compact summaries + embedded transformed
    //    pins.
    let placed = client
        .call_ok(
            "sch_place_symbols",
            json!({
                "handle": sch_handle,
                "symbols": [
                    {
                        "library_id": scoped_matches[0],
                        "x_mm": 88.9,
                        "y_mm": 63.5,
                        "reference": "R1",
                        "value": "330",
                        "footprint": "Resistor_SMD:R_0603_1608Metric",
                        "angle_deg": 90.0,
                        "ref_pos_mm": { "x_mm": 88.9, "y_mm": 59.69 },
                        "val_visible": false,
                    },
                    {
                        "library_id": led_matches[0],
                        "x_mm": 114.3,
                        "y_mm": 63.5,
                        "reference": "D1",
                        "value": "GREEN",
                        "footprint": "LED_SMD:LED_0603_1608Metric",
                        "ref_pos_mm": { "x_mm": 114.3, "y_mm": 59.69 },
                        "val_pos_mm": { "x_mm": 114.3, "y_mm": 67.31 },
                    },
                ],
            }),
        )
        .await;
    let placed_arr = placed.as_array().expect("placed array");
    assert_eq!(placed_arr.len(), 2);
    assert!(
        placed_arr[0].get("data").is_none(),
        "default compact placement should omit raw protobuf data"
    );
    assert_eq!(placed_arr[0]["pins"].as_array().expect("R1 pins").len(), 2);
    assert_eq!(placed_arr[1]["pins"].as_array().expect("D1 pins").len(), 2);

    // Verify ref_pos_mm / val_pos_mm / val_visible actually applied during
    // sch_place_symbols.
    let placed_raw = client
        .call_ok(
            "get_items",
            json!({ "handle": sch_handle, "types": ["KOT_SCH_SYMBOL"] }),
        )
        .await;
    let raw_syms = placed_raw.as_array().expect("raw symbols");
    let raw_r1 = raw_syms
        .iter()
        .find(|s| s["data"]["reference_field"]["text"]["text"] == "R1")
        .expect("raw R1");
    assert_eq!(
        raw_r1["data"]["reference_field"]["text"]["position"],
        json!({ "x_nm": "88900000", "y_nm": "59690000" }),
        "R1 ref_pos_mm should be applied by sch_place_symbols: {raw_r1}"
    );
    assert!(
        raw_r1["data"]["reference_field"]["visible"]
            .as_bool()
            .unwrap_or(false),
        "R1 reference_field should remain visible: {raw_r1}"
    );
    assert!(
        !raw_r1["data"]["value_field"]["visible"]
            .as_bool()
            .unwrap_or(false),
        "R1 val_visible=false should be applied by sch_place_symbols: {raw_r1}"
    );
    let raw_d1 = raw_syms
        .iter()
        .find(|s| s["data"]["reference_field"]["text"]["text"] == "D1")
        .expect("raw D1");
    assert_eq!(
        raw_d1["data"]["value_field"]["text"]["position"],
        json!({ "x_nm": "114300000", "y_nm": "67310000" }),
        "D1 val_pos_mm should be applied by sch_place_symbols: {raw_d1}"
    );

    // Move R1 field visibility & read pins directly from returned summary.
    let moved_sch = client
        .call_ok(
            "sch_move_symbols",
            json!({
                "handle": sch_handle,
                "moves": [{
                    "reference": "R1",
                    "val_pos_mm": { "x_mm": 88.9, "y_mm": 67.31 },
                    "val_visible": true,
                }],
            }),
        )
        .await;
    let r1_pins = moved_sch[0]["pins"].as_array().expect("R1 pins");
    let d1_pins = placed_arr[1]["pins"].as_array().expect("D1 pins");
    let pin_xy = |arr: &[Value], num: &str| -> (f64, f64) {
        let p = arr.iter().find(|p| p["pin"] == num).expect("pin");
        (
            p["x_mm"].as_f64().expect("x"),
            p["y_mm"].as_f64().expect("y"),
        )
    };
    let (r1_1x, r1_1y) = pin_xy(r1_pins, "1");
    let (r1_2x, r1_2y) = pin_xy(r1_pins, "2");
    let (d1_1x, d1_1y) = pin_xy(d1_pins, "1"); // K
    let (d1_2x, d1_2y) = pin_xy(d1_pins, "2"); // A

    // 5. Schematic text + polyline wire routing + labels.
    let sch_texts = client
        .call_ok(
            "sch_add_texts",
            json!({
                "handle": sch_handle,
                "texts": [{
                    "text": "STATUS LED STAGE",
                    "x_mm": 88.9,
                    "y_mm": 50.8,
                    "size_mm": 2.54,
                    "bold": true,
                }],
            }),
        )
        .await;
    assert_eq!(sch_texts[0]["text"], json!("STATUS LED STAGE"));

    // Connect R1.2 to D1.2 via a 3-point polyline wire, plus stubs on R1.1 and
    // D1.1.
    let added_wires = client
        .call_ok(
            "sch_add_wires",
            json!({
                "handle": sch_handle,
                "wires": [
                    {
                        "points_mm": [
                            { "x_mm": r1_2x, "y_mm": r1_2y },
                            { "x_mm": r1_2x, "y_mm": r1_2y - 5.08 },
                            { "x_mm": d1_2x, "y_mm": r1_2y - 5.08 },
                            { "x_mm": d1_2x, "y_mm": d1_2y },
                        ],
                    },
                    {
                        "start_mm": { "x_mm": r1_1x, "y_mm": r1_1y },
                        "end_mm": { "x_mm": r1_1x - 5.08, "y_mm": r1_1y },
                    },
                    {
                        "start_mm": { "x_mm": d1_1x, "y_mm": d1_1y },
                        "end_mm": { "x_mm": d1_1x + 5.08, "y_mm": d1_1y },
                    },
                ],
            }),
        )
        .await;
    assert_eq!(
        added_wires.as_array().expect("wires").len(),
        5,
        "4-point polyline (3 segs) + 2 stubs = 5 wire segments"
    );

    client
        .call_ok(
            "sch_add_labels",
            json!({
                "handle": sch_handle,
                "labels": [
                    { "text": "VCC", "x_mm": r1_1x - 5.08, "y_mm": r1_1y },
                    { "text": "LED_A", "x_mm": d1_2x, "y_mm": r1_2y - 5.08 },
                    { "text": "GND", "x_mm": d1_1x + 5.08, "y_mm": d1_1y },
                ],
            }),
        )
        .await;

    client
        .call_ok("save_document", json!({ "handle": sch_handle }))
        .await;
    let erc = client
        .call_ok("sch_erc", json!({ "handle": sch_handle }))
        .await;
    assert_eq!(erc["error_count"], json!(0), "ERC errors: {erc}");

    // 6. Schematic PNG export (single file) + S-expr netlist export.
    let sch_png = project_dir.join("out/schematic.png");
    let sch_png_res = client
        .call_ok(
            "sch_export",
            json!({
                "handle": sch_handle,
                "output_path": "out/schematic.png",
                "format": "png",
                "dpi": 150,
            }),
        )
        .await;
    assert!(
        sch_png.is_file(),
        "schematic PNG should exist; response: {sch_png_res}"
    );
    assert_eq!(
        &fs::read(&sch_png).expect("read sch png")[..4],
        b"\x89PNG",
        "schematic PNG should have valid PNG header"
    );

    client
        .call_ok(
            "sch_export",
            json!({
                "handle": sch_handle,
                "output_path": "out/led_demo.net",
                "format": "netlist_sexpr",
            }),
        )
        .await;

    // 7. Create PCB, import netlist, test design rules & 4-layer switching.
    let pcb = client
        .call_ok(
            "open_document",
            json!({ "path": "led_demo.kicad_pcb", "kind": "pcb", "create": true }),
        )
        .await;
    let pcb_handle = pcb["handle"].as_str().expect("pcb handle").to_owned();

    let updated_rules = client
        .call_ok(
            "pcb_set_design_rules",
            json!({
                "handle": pcb_handle,
                "min_track_width_mm": 0.15,
                "min_clearance_mm": 0.15,
                "copper_edge_clearance_mm": 0.35,
                "net_classes": [{
                    "name": "Default",
                    "clearance_mm": 0.2,
                    "track_width_mm": 0.25,
                    "via_size_mm": 0.6,
                    "via_drill_mm": 0.3,
                }],
            }),
        )
        .await;
    assert_eq!(
        updated_rules["constraints"]["min_track_width_mm"],
        json!(0.15)
    );
    assert_eq!(
        updated_rules["constraints"]["copper_edge_clearance_mm"],
        json!(0.35)
    );
    let default_nc = updated_rules["net_classes"]
        .as_array()
        .expect("net_classes")
        .iter()
        .find(|nc| nc["name"] == "Default")
        .expect("Default netclass");
    assert_eq!(default_nc["clearance_mm"], json!(0.2));
    assert_eq!(default_nc["track_width_mm"], json!(0.25));
    assert_eq!(default_nc["via_size_mm"], json!(0.6));
    assert_eq!(default_nc["via_drill_mm"], json!(0.3));

    let four_layers = client
        .call_ok(
            "pcb_set_layers",
            json!({ "handle": pcb_handle, "copper_layers": 4 }),
        )
        .await;
    assert_eq!(four_layers["copper_layer_count"], json!(4));
    assert!(
        four_layers["enabled_layers"]
            .as_array()
            .expect("layers")
            .iter()
            .any(|l| l == "BL_In1_Cu")
    );
    let two_layers = client
        .call_ok(
            "pcb_set_layers",
            json!({ "handle": pcb_handle, "copper_layers": 2 }),
        )
        .await;
    assert_eq!(two_layers["copper_layer_count"], json!(2));

    client
        .call_ok(
            "pcb_update_from_sch",
            json!({ "handle": pcb_handle, "schematic_handle": sch_handle }),
        )
        .await;

    // 8. Move footprints and read pad coordinates directly from compact reply.
    let moved_fps = client
        .call_ok(
            "pcb_move_footprints",
            json!({
                "handle": pcb_handle,
                "moves": [
                    { "reference": "R1", "x_mm": 50.0, "y_mm": 50.0, "angle_deg": 0.0, "val_visible": false },
                    { "reference": "D1", "x_mm": 58.0, "y_mm": 54.0, "angle_deg": 0.0, "val_visible": false },
                ],
            }),
        )
        .await;
    let moved_arr = moved_fps.as_array().expect("moved fps");
    assert!(moved_arr[0].get("data").is_none());
    let find_embedded_pad = |ref_name: &str, pad_num: &str| -> (f64, f64) {
        let fp = moved_arr
            .iter()
            .find(|f| f["reference"] == ref_name)
            .expect("fp");
        let pad = fp["pads"]
            .as_array()
            .expect("pads")
            .iter()
            .find(|p| p["pad"] == pad_num)
            .expect("pad");
        (
            pad["x_mm"].as_f64().expect("x"),
            pad["y_mm"].as_f64().expect("y"),
        )
    };
    let (r1_p2_x, r1_p2_y) = find_embedded_pad("R1", "2");
    let (d1_p2_x, d1_p2_y) = find_embedded_pad("D1", "2");
    let (d1_p1_x, d1_p1_y) = find_embedded_pad("D1", "1");

    // Verify in-memory DRC detects unconnected LED_A net BEFORE saving.
    let before_route = client
        .call_ok(
            "pcb_drc",
            json!({ "handle": pcb_handle, "unconnected_only": true }),
        )
        .await;
    assert_eq!(
        before_route["unconnected_count"],
        json!(1),
        "before route: {before_route}"
    );
    assert_eq!(
        before_route["unconnected_items"][0]["net"],
        json!("/LED_A"),
        "before route: {before_route}"
    );
    assert!(
        before_route["unconnected_items"][0]["endpoints"]
            .as_array()
            .is_some_and(|eps| eps.len() == 2),
        "expected 2 resolved endpoints on unconnected item: {before_route}"
    );
    let filtered_gnd = client
        .call_ok(
            "pcb_drc",
            json!({ "handle": pcb_handle, "unconnected_only": true, "net": "GND" }),
        )
        .await;
    assert_eq!(filtered_gnd["unconnected_count"], json!(0));

    // 9. Rounded board outline + mitered polyline track + whole-board copper
    //    zone (clipped by KiCad's zone filler to Edge.Cuts).
    let outline_res = client
        .call_ok(
            "pcb_add_board_outline",
            json!({
                "handle": pcb_handle,
                "top_left_mm": { "x_mm": 44.0, "y_mm": 44.0 },
                "bottom_right_mm": { "x_mm": 64.0, "y_mm": 60.0 },
                "corner_radius_mm": 1.5,
            }),
        )
        .await;
    assert_eq!(outline_res[0]["shape"], json!("rectangle"));

    // Route R1.2 -> D1.2 via a 90° L-shaped polyline with automatic 1.0 mm 45°
    // miter.
    let routed = client
        .call_ok(
            "pcb_add_tracks",
            json!({
                "handle": pcb_handle,
                "tracks": [
                    {
                        "points_mm": [
                            { "x_mm": r1_p2_x, "y_mm": r1_p2_y },
                            { "x_mm": d1_p2_x, "y_mm": r1_p2_y },
                            { "x_mm": d1_p2_x, "y_mm": d1_p2_y },
                        ],
                        "miter_mm": 1.0,
                        "width_mm": 0.3,
                        "layer": "BL_F_Cu",
                        "net": "LED_A",
                    },
                    {
                        "start_mm": { "x_mm": d1_p1_x, "y_mm": d1_p1_y },
                        "end_mm": { "x_mm": d1_p1_x - 2.0, "y_mm": d1_p1_y },
                        "width_mm": 0.3,
                        "layer": "BL_F_Cu",
                        "net": "GND",
                    },
                ],
            }),
        )
        .await;
    assert_eq!(
        routed.as_array().expect("routed tracks").len(),
        4,
        "mitered 3-point polyline (3 segs) + 1 GND stub = 4 tracks"
    );

    client
        .call_ok(
            "pcb_add_vias",
            json!({
                "handle": pcb_handle,
                "vias": [{
                    "x_mm": d1_p1_x - 2.0,
                    "y_mm": d1_p1_y,
                    "size_mm": 0.6,
                    "drill_mm": 0.3,
                    "net": "GND",
                }],
            }),
        )
        .await;

    // Whole-board GND zone (omitting geometry uses the board bounding box;
    // KiCad's zone filler clips filled copper to the rounded Edge.Cuts and
    // copper_edge_clearance).
    let zone_res = client
        .call_ok(
            "pcb_add_zone",
            json!({
                "handle": pcb_handle,
                "net": "GND",
                "pad_connection": "thermal",
                "layers": ["BL_B_Cu"],
                "refill": true,
            }),
        )
        .await;
    assert_eq!(zone_res["refilled"], json!(true));
    assert_eq!(zone_res["zones"][0]["net"], json!("/GND"));

    // Verify in-memory DRC now reports 0 unconnected items BEFORE saving!
    let after_route = client
        .call_ok(
            "pcb_drc",
            json!({ "handle": pcb_handle, "unconnected_only": true }),
        )
        .await;
    assert_eq!(
        after_route["unconnected_count"],
        json!(0),
        "after route: {after_route}"
    );

    // Geometry audit must pass on the automatically mitered track!
    let audit = client
        .call_ok(
            "pcb_audit_geometry",
            json!({ "handle": pcb_handle, "min_angle_deg": 130.0 }),
        )
        .await;
    assert_eq!(audit["passed"], json!(true), "audit failed: {audit}");

    // Save + DRC with schematic parity must report 0 violations (including
    // rounded copper-to-edge clearance!).
    client
        .call_ok("save_document", json!({ "handle": pcb_handle }))
        .await;
    let drc = client
        .call_ok(
            "pcb_drc",
            json!({ "handle": pcb_handle, "schematic_parity": true }),
        )
        .await;
    assert_eq!(drc["violation_count"], json!(0), "DRC violations: {drc}");
    assert_eq!(drc["unconnected_count"], json!(0), "DRC unconnected: {drc}");
    assert_eq!(drc["parity_count"], json!(0), "DRC parity: {drc}");

    // 10. Visual exports: 2D PNG (full stackup + single-side `top_only`) + 3D
    //     top/bottom orthographic PNG renders.
    for (fmt, rel, extra) in [
        ("png", "out/pcb-2d.png", json!({ "dpi": 150 })),
        (
            "png",
            "out/pcb-top-only.png",
            json!({ "dpi": 150, "side": "top_only" }),
        ),
        (
            "render_top",
            "out/pcb-top.png",
            json!({ "width": 800, "height": 600 }),
        ),
        (
            "render_bottom",
            "out/pcb-bottom.png",
            json!({ "width": 800, "height": 600 }),
        ),
    ] {
        let mut args = json!({
            "handle": pcb_handle,
            "output_path": rel,
            "format": fmt,
        });
        if let (Some(dst), Some(src)) = (args.as_object_mut(), extra.as_object()) {
            for (k, v) in src {
                dst.insert(k.clone(), v.clone());
            }
        }
        let resp = client.call_ok("pcb_export", args).await;
        let out_file = project_dir.join(rel);
        assert!(out_file.is_file(), "expected {rel} on disk; resp={resp}");
        assert!(
            !resp["output_path"]
                .as_array()
                .expect("output_path")
                .is_empty(),
            "output_path should be populated for {fmt}: {resp}"
        );
        assert!(
            resp["output_files"].as_array().is_some_and(
                |files| files.len() == 1 && files[0]["bytes"].as_u64().unwrap_or(0) > 0
            ),
            "output_files should report non-empty verified file for {fmt}: {resp}"
        );
        if rel == "out/pcb-top-only.png" {
            assert_eq!(
                resp["layers"],
                json!(["BL_F_Cu", "BL_F_SilkS", "BL_Edge_Cuts"]),
                "top_only preset should plot only top copper, silkscreen, and edge cuts: {resp}"
            );
        }
        assert_eq!(
            &fs::read(&out_file).expect("read png")[..4],
            b"\x89PNG",
            "{rel} should start with PNG header"
        );
    }

    // 10b. Padless orphan copper islands (floating track and floating via on an
    // already-routed net) must be reported by pcb_drc(unconnected_only=true).
    let orphan_tracks = client
        .call_ok(
            "pcb_add_tracks",
            json!({
                "handle": pcb_handle,
                "tracks": [{
                    "start_mm": { "x_mm": 116.0, "y_mm": 114.0 },
                    "end_mm": { "x_mm": 118.0, "y_mm": 114.0 },
                    "width_mm": 0.25,
                    "layer": "BL_F_Cu",
                    "net": "/LED_A",
                }],
            }),
        )
        .await;
    let orphan_track_id = orphan_tracks[0]["id"]
        .as_str()
        .expect("orphan track id")
        .to_owned();
    let with_orphan_track = client
        .call_ok(
            "pcb_drc",
            json!({ "handle": pcb_handle, "unconnected_only": true }),
        )
        .await;
    assert_eq!(
        with_orphan_track["unconnected_count"],
        json!(1),
        "dangling track on routed net must report 1 unconnected item: {with_orphan_track}"
    );
    assert_eq!(
        with_orphan_track["unconnected_items"][0]["net"],
        json!("/LED_A")
    );
    assert!(
        with_orphan_track["unconnected_items"][0]["endpoints"]
            .as_array()
            .expect("endpoints")
            .iter()
            .any(|ep| ep["kind"] == "track" && ep["id"] == orphan_track_id),
        "unconnected item should reference orphan track endpoint: {with_orphan_track}"
    );
    client
        .call_ok(
            "delete_items",
            json!({ "handle": pcb_handle, "ids": [orphan_track_id] }),
        )
        .await;
    let after_track_del = client
        .call_ok(
            "pcb_drc",
            json!({ "handle": pcb_handle, "unconnected_only": true }),
        )
        .await;
    assert_eq!(after_track_del["unconnected_count"], json!(0));

    let orphan_vias = client
        .call_ok(
            "pcb_add_vias",
            json!({
                "handle": pcb_handle,
                "vias": [{
                    "x_mm": 117.0,
                    "y_mm": 114.0,
                    "size_mm": 0.6,
                    "drill_mm": 0.3,
                    "net": "/LED_A",
                }],
            }),
        )
        .await;
    let orphan_via_id = orphan_vias[0]["id"]
        .as_str()
        .expect("orphan via id")
        .to_owned();
    let with_orphan_via = client
        .call_ok(
            "pcb_drc",
            json!({ "handle": pcb_handle, "unconnected_only": true }),
        )
        .await;
    assert_eq!(
        with_orphan_via["unconnected_count"],
        json!(1),
        "floating via on routed net must report 1 unconnected item: {with_orphan_via}"
    );
    assert!(
        with_orphan_via["unconnected_items"][0]["endpoints"]
            .as_array()
            .expect("endpoints")
            .iter()
            .any(|ep| ep["kind"] == "via" && ep["id"] == orphan_via_id),
        "unconnected item should reference orphan via endpoint: {with_orphan_via}"
    );
    client
        .call_ok(
            "delete_items",
            json!({ "handle": pcb_handle, "ids": [orphan_via_id] }),
        )
        .await;
    let after_via_del = client
        .call_ok(
            "pcb_drc",
            json!({ "handle": pcb_handle, "unconnected_only": true }),
        )
        .await;
    assert_eq!(after_via_del["unconnected_count"], json!(0));

    // 11. Flip D1 to back side and verify compact summary reports BL_B_Cu +
    //     pads.
    let d1_id = moved_arr
        .iter()
        .find(|f| f["reference"] == "D1")
        .expect("D1")["id"]
        .as_str()
        .expect("D1 id");
    let d1_by_id = client
        .call_ok("get_items", json!({ "handle": pcb_handle, "ids": [d1_id] }))
        .await;
    assert_eq!(d1_by_id.as_array().expect("d1 by id").len(), 1);
    assert_eq!(
        d1_by_id[0]["data"]["reference_field"]["text"]["text"]["text"],
        json!("D1")
    );

    let flipped = client
        .call_ok(
            "pcb_flip_items",
            json!({ "handle": pcb_handle, "ids": [d1_id] }),
        )
        .await;
    assert_eq!(flipped[0]["layer"], json!("BL_B_Cu"));
    assert_eq!(
        flipped[0]["pads"].as_array().expect("flipped pads").len(),
        2
    );

    // 11b. Verify sch_add_texts persists default left alignment, angle_deg,
    //      and multiline text on disk, and pcb_add_texts persists single- and
    //      multi-line silkscreen text.
    client
        .call_ok(
            "sch_add_texts",
            json!({
                "handle": sch_handle,
                "texts": [
                    {
                        "text": "SCH ROT",
                        "x_mm": 50.8,
                        "y_mm": 50.8,
                        "angle_deg": 90.0,
                    },
                    {
                        "text": "NOTE LINE 1\r\nNOTE LINE 2",
                        "x_mm": 55.88,
                        "y_mm": 50.8,
                    },
                    {
                        "lines": ["SCH ARRAY 1", "SCH ARRAY 2"],
                        "x_mm": 60.96,
                        "y_mm": 50.8,
                    },
                ],
            }),
        )
        .await;
    client
        .call_ok("save_document", json!({ "handle": sch_handle }))
        .await;
    let saved_sch = fs::read_to_string(project_dir.join("led_demo.kicad_sch")).expect("read sch");
    let (_, sch_tail) = saved_sch
        .split_once("\"SCH ROT\"")
        .expect("SCH ROT should exist in saved .kicad_sch");
    let sch_txt_snippet: String = sch_tail.chars().take(220).collect();
    assert!(
        sch_txt_snippet.contains("(at 50.8 50.8 90)") && sch_txt_snippet.contains("(justify left)"),
        "sch_add_texts should persist angle_deg and default left align:\n{sch_txt_snippet}"
    );
    assert!(
        saved_sch.contains("\"NOTE LINE 1\\nNOTE LINE 2\""),
        "sch_add_texts should persist multiline text with normalized LF newline"
    );
    assert!(
        saved_sch.contains("\"SCH ARRAY 1\\nSCH ARRAY 2\""),
        "sch_add_texts should persist `lines` joined with LF newline"
    );

    client
        .call_ok(
            "pcb_add_texts",
            json!({
                "handle": pcb_handle,
                "texts": [
                    {
                        "text": "REV A",
                        "x_mm": 47.0,
                        "y_mm": 57.0,
                    },
                    {
                        "text": "PCB LINE 1\r\nPCB LINE 2",
                        "x_mm": 47.0,
                        "y_mm": 54.0,
                    },
                    {
                        "lines": ["PCB ARRAY 1", "PCB ARRAY 2"],
                        "x_mm": 47.0,
                        "y_mm": 51.0,
                    },
                ],
            }),
        )
        .await;
    client
        .call_ok("save_document", json!({ "handle": pcb_handle }))
        .await;
    let saved_pcb = fs::read_to_string(project_dir.join("led_demo.kicad_pcb")).expect("read pcb");
    assert!(
        saved_pcb.contains("\"REV A\""),
        "pcb_add_texts should persist REV A to .kicad_pcb"
    );
    assert!(
        saved_pcb.contains("\"PCB LINE 1\\nPCB LINE 2\""),
        "pcb_add_texts should persist multiline text with normalized LF newline"
    );
    assert!(
        saved_pcb.contains("\"PCB ARRAY 1\\nPCB ARRAY 2\""),
        "pcb_add_texts should persist `lines` joined with LF newline"
    );

    // 12. Footprint-embedded BL_Edge_Cuts milling cutouts do not block
    //     whole-board zones (KiCad's zone filler clears them automatically).
    let raw_fps = client
        .call_ok(
            "get_items",
            json!({ "handle": pcb_handle, "types": ["KOT_PCB_FOOTPRINT"] }),
        )
        .await;
    let mut raw_r1_fp = raw_fps
        .as_array()
        .expect("footprints")
        .iter()
        .find(|f| f["data"]["reference_field"]["text"]["text"]["text"] == "R1")
        .expect("raw R1 footprint")
        .clone();
    raw_r1_fp["data"]["definition"]["items"]
        .as_array_mut()
        .expect("R1 definition items")
        .push(json!({
            "@type": "type.googleapis.com/kiapi.board.types.BoardGraphicShape",
            "layer": "BL_Edge_Cuts",
            "shape": {
                "rectangle": {
                    "top_left": { "x_nm": "104000000", "y_nm": "113000000" },
                    "bottom_right": { "x_nm": "107000000", "y_nm": "115000000" },
                }
            }
        }));
    client
        .call_ok(
            "update_items",
            json!({ "handle": pcb_handle, "items": [raw_r1_fp] }),
        )
        .await;
    let slot_zone = client
        .call_ok(
            "pcb_add_zone",
            json!({
                "handle": pcb_handle,
                "net": "/GND",
                "layers": ["BL_F_Cu"],
            }),
        )
        .await;
    assert_eq!(slot_zone["refilled"], json!(true));

    client
        .call_ok("close_document", json!({ "handle": pcb_handle }))
        .await;
    client
        .call_ok("close_document", json!({ "handle": sch_handle }))
        .await;
}
