//! Schematic-to-PCB routing, verification, and exports for a voltage divider.

use std::{
    fs,
    path::{Path, PathBuf},
};

use serde_json::json;

use super::{LiveMcpClient, kicad_cli, normalize_js_numbers};

#[tokio::test]
#[ignore = "requires local KiCad installation with standard symbol & footprint libraries"]
async fn end_to_end_schematic_to_pcb_route_verify_drc_and_export() {
    let tmp = tempfile::tempdir().expect("tempdir");
    // TODO: Remove this canonicalize workaround once upstream KiCad fixes the
    // headless `api-server` dangling `PROJECT*` crash (seen in 11.0.0-rc1):
    // opening the schematic via an un-canonicalized symlink path (e.g. macOS
    // `/var/...`) and the PCB via `../divider/...` (resolved through cwd to
    // `/private/var/...`) leaves `_eeschema.kiface` with a freed `PROJECT*`
    // that SIGSEGVs in `PackProject` on `list_documents`.
    let root = dunce::canonicalize(tmp.path()).expect("canonicalize tempdir");
    let agent_dir = root.join("agent");
    fs::create_dir(&agent_dir).expect("create working directory");
    let project_dir = root.join("divider");

    let args = vec![
        "--headless".into(),
        "--kicad-cli".into(),
        kicad_cli().to_string_lossy().into_owned(),
        "--allow-raw".into(),
    ];
    LiveMcpClient::run(&agent_dir, &args, move |client| {
        verify_divider(client, project_dir)
    })
    .await;
}

async fn verify_divider(mut client: LiveMcpClient, project_dir: PathBuf) {
    // 1. Session status and raw IPC.
    let status = client.call_ok("status", json!({})).await;
    assert_eq!(status["proto_commit"], kicad_ipc_proto::PROTO_COMMIT);
    assert_eq!(status["writes_enabled"], json!(true));
    assert_eq!(status["raw_enabled"], json!(true));

    let ping = client
        .call_ok(
            "raw_ipc",
            json!({
                "request_type": "kiapi.common.commands.Ping",
                "response_type": "google.protobuf.Empty",
                "payload": {},
            }),
        )
        .await;
    assert_eq!(ping, json!({}));

    // 2. Create schematic, search libraries, place 2 resistors, wire & label
    //    them.
    let sch = client
        .call_ok(
            "open_document",
            json!({ "path": project_dir.join("divider.kicad_sch"), "kind": "schematic", "create": true }),
        )
        .await;
    let sch_handle = sch["handle"].as_str().expect("sch handle").to_owned();

    let search = client
        .call_ok(
            "library_search",
            json!({ "kind": "symbol", "queries": ["R_Small", "C"], "library": "Device", "limit": 20 }),
        )
        .await;
    assert_eq!(
        search["results"].as_array().expect("batch results").len(),
        2
    );
    assert!(
        search["results"][0]["total_matches"]
            .as_u64()
            .expect("matches")
            > 0
    );

    let list_device = client
        .call_ok(
            "library_search",
            json!({ "kind": "symbol", "library": "Device", "limit": 10 }),
        )
        .await;
    assert!(list_device["total_matches"].as_u64().expect("list total") > 10);

    let placed = client
        .call_ok(
            "sch_place_symbols",
            json!({
                "handle": sch_handle,
                "symbols": [
                    {
                        "library_id": "Device:R",
                        "x_mm": 101.6,
                        "y_mm": 63.5,
                        "reference": "R1",
                        "value": "10k",
                        "footprint": "Resistor_SMD:R_0603_1608Metric",
                    },
                    {
                        "library_id": "Device:R",
                        "x_mm": 101.6,
                        "y_mm": 88.9,
                        "reference": "R2",
                        "value": "10k",
                        "footprint": "Resistor_SMD:R_0603_1608Metric",
                    },
                ],
            }),
        )
        .await;
    assert!(placed[0]["ref_pos_mm"]["x_mm"].is_number());
    assert!(placed[0]["val_pos_mm"]["y_mm"].is_number());
    let r2_ref_y_before = placed[1]["ref_pos_mm"]["y_mm"]
        .as_f64()
        .expect("R2 initial ref_pos_mm.y_mm");

    // Move R2 closer and update value using batched sch_move_symbols.
    let moved = client
        .call_ok(
            "sch_move_symbols",
            json!({
                "handle": sch_handle,
                "moves": [{
                    "reference": "R2",
                    "x_mm": 101.6,
                    "y_mm": 76.2,
                    "value": "4.7k",
                }],
            }),
        )
        .await;
    let r2_ref_y_after = moved[0]["ref_pos_mm"]["y_mm"]
        .as_f64()
        .expect("R2 moved ref_pos_mm.y_mm");
    assert!((r2_ref_y_after - (r2_ref_y_before - 12.7)).abs() < 0.01);

    let root_sheet = client
        .call_ok(
            "sch_select_sheet",
            json!({ "handle": sch_handle, "sheet_path": "/" }),
        )
        .await;
    let sheet_handle = root_sheet["handle"]
        .as_str()
        .expect("sheet handle")
        .to_owned();
    assert_eq!(root_sheet["sheet_view"], json!(true));
    assert_eq!(root_sheet["parent_handle"], json!(sch_handle));
    let closed_sheet = client
        .call_ok("close_document", json!({ "handle": sheet_handle }))
        .await;
    assert_eq!(closed_sheet["document_closed"], json!(false));
    assert_eq!(closed_sheet["sheet_view_only"], json!(true));
    assert_eq!(closed_sheet["parent_handle"], json!(sch_handle));

    // Inspect exact pin coordinates and wire R1.2 -> R2.1 plus net labels.
    let pins = client
        .call_ok("sch_pins", json!({ "handle": sch_handle }))
        .await;
    let pin_list = pins.as_array().expect("pins array");
    let find_pin = |r: &str, p: &str| -> (f64, f64) {
        let entry = pin_list
            .iter()
            .find(|x| x["reference"] == r && x["pin"] == p)
            .expect("pin exists");
        (
            entry["x_mm"].as_f64().expect("x_mm"),
            entry["y_mm"].as_f64().expect("y_mm"),
        )
    };
    let (r1_p1_x, r1_p1_y) = find_pin("R1", "1");
    let (r1_p2_x, r1_p2_y) = find_pin("R1", "2");
    let (r2_p1_x, r2_p1_y) = find_pin("R2", "1");
    let (r2_p2_x, r2_p2_y) = find_pin("R2", "2");

    let _ = client
        .call_ok(
            "sch_add_wires",
            json!({
                "handle": sch_handle,
                "wires": [
                    { "start_mm": { "x_mm": r1_p1_x, "y_mm": r1_p1_y }, "end_mm": { "x_mm": r1_p1_x - 5.08, "y_mm": r1_p1_y } },
                    { "start_mm": { "x_mm": r1_p2_x, "y_mm": r1_p2_y }, "end_mm": { "x_mm": r2_p1_x, "y_mm": r2_p1_y } },
                    { "start_mm": { "x_mm": r2_p2_x, "y_mm": r2_p2_y }, "end_mm": { "x_mm": r2_p2_x - 5.08, "y_mm": r2_p2_y } },
                ],
            }),
        )
        .await;
    let _ = client
        .call_ok(
            "sch_add_labels",
            json!({
                "handle": sch_handle,
                "labels": [
                    { "text": "VIN", "x_mm": r1_p1_x - 5.08, "y_mm": r1_p1_y },
                    { "text": "VOUT", "x_mm": r1_p2_x, "y_mm": (r1_p2_y + r2_p1_y) / 2.0 },
                    { "text": "GND", "x_mm": r2_p2_x - 5.08, "y_mm": r2_p2_y },
                ],
            }),
        )
        .await;

    let sch_summary = client
        .call_ok("sch_summary", json!({ "handle": sch_handle }))
        .await;
    assert_eq!(sch_summary["symbol_count"], json!(2));
    assert!(sch_summary.get("page").is_none());
    assert!(sch_summary.get("symbols").is_none());
    let root_summary = &sch_summary["sheets"][0];
    assert_eq!(root_summary["path"], "/");
    assert_eq!(root_summary["symbol_count"], json!(2));
    assert!(root_summary["page"]["size"].as_str().is_some());
    assert!(root_summary["page"]["width_mm"].as_f64().unwrap_or(0.0) > 0.0);
    assert!(root_summary["page"]["height_mm"].as_f64().unwrap_or(0.0) > 0.0);
    assert!(root_summary["symbols"][0]["ref_pos_mm"]["x_mm"].is_number());
    assert!(root_summary["symbols"][0]["val_pos_mm"]["y_mm"].is_number());
    let nets = client
        .call_ok("sch_netlist", json!({ "handle": sch_handle }))
        .await;
    let vout = nets
        .as_array()
        .expect("nets")
        .iter()
        .find(|n| n["name"] == "/VOUT")
        .expect("divider output");
    let sheet = &vout["sheets"][0];
    assert_eq!(sheet["path"], "/");
    assert_eq!(sheet["pins"], json!(["R1.2", "R2.1"]));
    assert!(sheet.get("items").is_none());

    let verbose_nets = client
        .call_ok(
            "sch_netlist",
            json!({ "handle": sch_handle, "verbose": true }),
        )
        .await;
    let verbose_vout = verbose_nets
        .as_array()
        .expect("verbose nets")
        .iter()
        .find(|n| n["name"] == "/VOUT")
        .expect("verbose divider output");
    let verbose_sheet = &verbose_vout["sheets"][0];
    assert_eq!(verbose_sheet["pins"], json!(["R1.2", "R2.1"]));
    assert!(
        verbose_sheet["items"]
            .as_array()
            .expect("net item UUIDs")
            .len()
            >= 2
    );
    assert!(verbose_sheet["path"]["path"].is_array());

    let _ = client
        .call_ok("save_document", json!({ "handle": sch_handle }))
        .await;

    let erc = client
        .call_ok("sch_erc", json!({ "handle": sch_handle }))
        .await;
    assert_eq!(erc["error_count"], json!(0), "ERC errors: {erc}");

    let _ = client
        .call_ok(
            "sch_export",
            json!({ "handle": sch_handle, "output_path": "out/sch-svg", "format": "svg" }),
        )
        .await;
    let netlist_path = "../exports/divider.net";
    let _ = client
        .call_ok(
            "sch_export",
            json!({ "handle": sch_handle, "output_path": netlist_path, "format": "netlist_sexpr" }),
        )
        .await;
    assert!(project_dir.join(netlist_path).is_file());

    // 3. Create PCB, import netlist, place footprints, route, pour zone, verify
    //    DRC & export.
    let pcb = client
        .call_ok(
            "open_document",
            json!({ "path": "../divider/divider.kicad_pcb", "kind": "pcb", "create": true }),
        )
        .await;
    let pcb_handle = pcb["handle"].as_str().expect("pcb handle").to_owned();
    let empty = client
        .call_ok(
            "pcb_audit_geometry",
            json!({
                "handle":pcb_handle, "require_routing": true
            }),
        )
        .await;
    assert_eq!(empty["has_routing"], false);
    assert_eq!(empty["passed"], false);

    let listed = client.call_ok("list_documents", json!({})).await;
    assert_eq!(listed.as_array().expect("doc list").len(), 2);

    let synced = client
        .call_ok(
            "pcb_update_from_sch",
            json!({ "handle": pcb_handle, "schematic_handle": sch_handle }),
        )
        .await;
    assert_eq!(synced["new_footprint_count"], json!(2), "sync: {synced}");

    let back_sync = client
        .call_ok(
            "sch_update_from_pcb",
            json!({
                "handle": sch_handle,
                "pcb_handle": pcb_handle,
                "dry_run": true,
            }),
        )
        .await;
    assert_eq!(back_sync["error_count"], json!(0), "back sync: {back_sync}");

    let _ = client
        .call_ok(
            "pcb_move_footprints",
            json!({
                "handle": pcb_handle,
                "moves": [
                    { "reference": "R1", "x_mm": 50.0, "y_mm": 50.0, "angle_deg": 0.0, "val_visible": false },
                    { "reference": "R2", "x_mm": 56.0, "y_mm": 50.0, "angle_deg": 0.0, "val_visible": false },
                ],
            }),
        )
        .await;

    let filtered_fps = client
        .call_ok(
            "get_items",
            json!({ "handle": pcb_handle, "types": ["KOT_PCB_FOOTPRINT"] }),
        )
        .await;
    assert_eq!(filtered_fps.as_array().expect("fp array").len(), 2);

    let pads = client
        .call_ok("pcb_pads", json!({ "handle": pcb_handle }))
        .await;
    let pad_list = pads.as_array().expect("pads array");
    let find_pad = |r: &str, p: &str| -> (f64, f64) {
        let entry = pad_list
            .iter()
            .find(|x| x["reference"] == r && x["pad"] == p)
            .expect("pad exists");
        (
            entry["x_mm"].as_f64().expect("x_mm"),
            entry["y_mm"].as_f64().expect("y_mm"),
        )
    };
    let (r1_pad2_x, r1_pad2_y) = find_pad("R1", "2");
    let (r2_pad1_x, r2_pad1_y) = find_pad("R2", "1");
    let (r2_pad2_x, r2_pad2_y) = find_pad("R2", "2");

    let _ = client
        .call_ok(
            "pcb_add_board_outline",
            json!({
                "handle": pcb_handle,
                "top_left_mm": { "x_mm": 44.0, "y_mm": 45.0 },
                "bottom_right_mm": { "x_mm": 62.0, "y_mm": 55.0 },
                "corner_radius_mm": 1.5,
            }),
        )
        .await;

    let _ = client
        .call_ok(
            "pcb_add_tracks",
            json!({
                "handle": pcb_handle,
                "tracks": [
                    {
                        "start_mm": { "x_mm": r1_pad2_x, "y_mm": r1_pad2_y },
                        "end_mm": { "x_mm": r2_pad1_x, "y_mm": r2_pad1_y },
                        "width_mm": 0.3,
                        "layer": "BL_F_Cu",
                        "net": "VOUT",
                    },
                    {
                        "start_mm": { "x_mm": r2_pad2_x, "y_mm": r2_pad2_y },
                        "end_mm": { "x_mm": r2_pad2_x + 2.0, "y_mm": r2_pad2_y },
                        "width_mm": 0.3,
                        "layer": "BL_F_Cu",
                        "net": "GND",
                    },
                ],
            }),
        )
        .await;

    let _ = client
        .call_ok(
            "pcb_add_vias",
            json!({
                "handle": pcb_handle,
                "vias": [{
                    "x_mm": r2_pad2_x + 2.0,
                    "y_mm": r2_pad2_y,
                    "size_mm": 0.6,
                    "drill_mm": 0.3,
                    "net": "GND",
                }],
            }),
        )
        .await;

    let _ = client
        .call_ok(
            "pcb_add_zone",
            json!({
                "handle": pcb_handle,
                "net": "GND",
                "top_left_mm": { "x_mm": 45.0, "y_mm": 46.0 },
                "bottom_right_mm": { "x_mm": 61.0, "y_mm": 54.0 },
                "layers": ["BL_B_Cu"],
                "refill": true,
            }),
        )
        .await;

    let _ = client
        .call_ok(
            "pcb_add_texts",
            json!({
                "handle": pcb_handle,
                "texts": [{
                    "text": "DIVIDER REV1",
                    "x_mm": 53.0,
                    "y_mm": 47.0,
                    "layer": "BL_F_SilkS",
                    "size_mm": 1.0,
                }],
            }),
        )
        .await;

    let pcb_summary = client
        .call_ok("pcb_summary", json!({ "handle": pcb_handle }))
        .await;
    assert_eq!(pcb_summary["footprint_count"], json!(2));
    assert_eq!(pcb_summary["track_count"], json!(2));
    assert_eq!(pcb_summary["via_count"], json!(1));
    assert_eq!(pcb_summary["zone_count"], json!(1));
    let summary_nets: Vec<&str> = pcb_summary["nets"]
        .as_array()
        .expect("summary nets")
        .iter()
        .filter_map(serde_json::Value::as_str)
        .collect();
    assert!(
        summary_nets.contains(&"/GND")
            && summary_nets.contains(&"/VIN")
            && summary_nets.contains(&"/VOUT"),
        "expected /GND, /VIN, and /VOUT in pcb_summary nets: {summary_nets:?}"
    );
    let bounds = &pcb_summary["board_bounds_mm"];
    assert!(
        bounds["width_mm"]
            .as_f64()
            .is_some_and(|w| (w - 18.0).abs() <= 0.5),
        "expected ~18mm board width, got: {bounds}"
    );
    assert!(
        bounds["height_mm"]
            .as_f64()
            .is_some_and(|h| (h - 10.0).abs() <= 0.5),
        "expected ~10mm board height, got: {bounds}"
    );

    let _ = client
        .call_ok("save_document", json!({ "handle": pcb_handle }))
        .await;

    let audit = client
        .call_ok(
            "pcb_audit_geometry",
            json!({ "handle": pcb_handle, "min_angle_deg": 130.0, "require_routing": true }),
        )
        .await;
    assert_eq!(audit["has_routing"], true);
    assert_eq!(audit["checked_tracks"], 2);
    assert_eq!(
        audit["passed"],
        json!(true),
        "geometry audit failed: {audit}"
    );

    let drc = client
        .call_ok(
            "pcb_drc",
            json!({ "handle": pcb_handle, "schematic_parity": true }),
        )
        .await;
    assert_eq!(drc["libraries_loaded"], true);
    assert_eq!(drc["violation_count"], json!(0), "DRC violations: {drc}");
    assert_eq!(drc["unconnected_count"], json!(0), "DRC unconnected: {drc}");
    assert_eq!(drc["parity_count"], json!(0), "DRC parity: {drc}");

    let _ = client
        .call_ok(
            "pcb_export",
            json!({ "handle": pcb_handle, "output_path": "out/board.svg", "format": "svg" }),
        )
        .await;
    let _ = client
        .call_ok(
            "pcb_export",
            json!({ "handle": pcb_handle, "output_path": "out/gerbers", "format": "gerbers" }),
        )
        .await;
    let _ = client
        .call_ok(
            "pcb_export",
            json!({ "handle": pcb_handle, "output_path": "out/drill", "format": "drill" }),
        )
        .await;
    let pos_res = client
        .call_ok(
            "pcb_export",
            json!({ "handle": pcb_handle, "output_path": "out/pos.csv", "format": "position" }),
        )
        .await;

    assert!(project_dir.join("out/board.svg").is_file());
    assert!(
        project_dir.join("out/pos.csv").is_file(),
        "expected out/pos.csv on disk; response was {pos_res}"
    );

    client
        .call_ok("close_document", json!({ "handle": sch_handle }))
        .await;
    // The footprint JSON was read before closing the schematic. Its pads must
    // still follow a generic placement update on the board even after a
    // JS/TS-style JSON round-trip converts whole-number floats into integers.
    let mut r1 = filtered_fps
        .as_array()
        .expect("footprints")
        .iter()
        .find(|fp| fp["data"]["reference_field"]["text"]["text"]["text"] == "R1")
        .expect("R1")
        .clone();
    r1["data"]["position"] = json!({ "x_nm": "70000000", "y_nm": "40000000" });
    r1["data"]["orientation"] = json!({ "value_degrees": 90.0 });
    normalize_js_numbers(&mut r1);
    client
        .call_ok(
            "update_items",
            json!({ "handle": pcb_handle, "items": [r1] }),
        )
        .await;
    let moved_pads = client
        .call_ok(
            "pcb_pads",
            json!({ "handle": pcb_handle, "reference": "R1" }),
        )
        .await;
    let moved_pads = moved_pads.as_array().expect("pads");
    assert_eq!(moved_pads.len(), 2);
    for pad in moved_pads {
        let (x, y) = find_pad("R1", pad["pad"].as_str().expect("pad number"));
        assert!((pad["x_mm"].as_f64().expect("x") - (70.0 + y - 50.0)).abs() < 1e-6);
        assert!((pad["y_mm"].as_f64().expect("y") - (40.0 - x + 50.0)).abs() < 1e-6);
    }

    let csv = project_dir.join("out/pos.csv");
    let copper = project_dir.join("out/gerbers/divider-F_Cu.gtl");
    let track_start = "X7770000Y-5550000D02*";
    assert_eq!(csv_placement(&csv, "R1"), [50.0, -50.0, 0.0]);
    assert!(
        !fs::read_to_string(&copper)
            .expect("first Gerber")
            .contains(track_start)
    );
    client
        .call_ok(
            "pcb_add_tracks",
            json!({
                "handle": pcb_handle, "tracks": [{
                    "start_mm": { "x_mm": 77.7, "y_mm": 55.5 },
                    "end_mm": { "x_mm": 82.2, "y_mm": 55.5 }, "width_mm": 0.3
                }]
            }),
        )
        .await;
    // Headless PCB export must reject unsaved boards without creating output
    // directories.
    let unsaved_dir = project_dir.join("out/unsaved-gerbers");
    let unsaved_err = client
        .call_err(
            "pcb_export",
            json!({
                "handle": pcb_handle,
                "format": "gerbers",
                "output_path": "out/unsaved-gerbers",
            }),
        )
        .await;
    assert!(
        unsaved_err.contains("save_document"),
        "expected unsaved export error, got: {unsaved_err}"
    );
    assert!(
        !unsaved_dir.exists(),
        "rejected headless pcb_export must not create output directory"
    );
    client
        .call_ok("save_document", json!({ "handle": pcb_handle }))
        .await;
    for (format, output) in [("position", "out/pos.csv"), ("gerbers", "out/gerbers")] {
        client
            .call_ok(
                "pcb_export",
                json!({ "handle": pcb_handle, "format": format, "output_path": output }),
            )
            .await;
    }
    assert_eq!(csv_placement(&csv, "R1"), [70.0, -40.0, 90.0]);
    assert!(
        fs::read_to_string(copper)
            .expect("updated Gerber")
            .contains(track_start)
    );
    client
        .call_ok("close_document", json!({ "handle": pcb_handle }))
        .await;
}

fn csv_placement(path: &Path, reference: &str) -> Vec<f64> {
    let csv = fs::read_to_string(path).expect("read position CSV");
    let row = csv
        .lines()
        .find(|row| {
            row.split_once(',')
                .is_some_and(|(r, _)| r.trim_matches('"') == reference)
        })
        .expect("reference in position CSV");
    row.split(',')
        .skip(3)
        .take(3)
        .map(|field| {
            field
                .trim_matches('"')
                .parse()
                .expect("numeric position or rotation")
        })
        .collect()
}
