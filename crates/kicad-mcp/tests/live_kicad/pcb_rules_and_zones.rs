//! Footprint attributes, safe forward-annotation defaults, netclass
//! assignments, and whole-board copper zones with NPTH mounting holes.

use std::fs;

use serde_json::{Value, json};

use super::{LiveMcpClient, kicad_cli};

#[tokio::test]
#[ignore = "requires local KiCad installation with standard symbol & footprint libraries"]
async fn footprint_attributes_safe_sync_netclass_assignments_and_whole_board_zone_with_mounting_holes()
 {
    let tmp = tempfile::tempdir().expect("tempdir");
    let project_dir = tmp.path().join("rules_zones_board");
    fs::create_dir_all(&project_dir).expect("create project dir");

    let args = vec![
        "--headless".into(),
        "--kicad-cli".into(),
        kicad_cli().to_string_lossy().into_owned(),
        "--allow-writes".into(),
    ];
    LiveMcpClient::run(&project_dir, &args, verify_pcb_rules_and_zones).await;
    LiveMcpClient::run(&project_dir, &args, verify_saved_netclasses).await;
}

async fn verify_pcb_rules_and_zones(mut client: LiveMcpClient) {
    // 1. Minimal schematic with R1 on +5V and GND.
    let sch = client
        .call_ok(
            "open_document",
            json!({ "path": "rules_zones_board.kicad_sch", "create": true }),
        )
        .await;
    let sch_handle = sch["handle"].as_str().expect("sch handle").to_owned();

    let placed_sym = client
        .call_ok(
            "sch_place_symbols",
            json!({
                "handle": sch_handle,
                "symbols": [{
                    "library_id": "Device:R",
                    "x_mm": 101.6,
                    "y_mm": 63.5,
                    "reference": "R1",
                    "value": "10k",
                    "footprint": "Resistor_SMD:R_0603_1608Metric",
                }],
            }),
        )
        .await;
    let r1_pins = placed_sym[0]["pins"].as_array().expect("R1 pins");
    let p1 = r1_pins.iter().find(|p| p["pin"] == "1").expect("pin 1");
    let p2 = r1_pins.iter().find(|p| p["pin"] == "2").expect("pin 2");
    let (p1x, p1y) = (
        p1["x_mm"].as_f64().expect("p1x"),
        p1["y_mm"].as_f64().expect("p1y"),
    );
    let (p2x, p2y) = (
        p2["x_mm"].as_f64().expect("p2x"),
        p2["y_mm"].as_f64().expect("p2y"),
    );

    client
        .call_ok(
            "sch_add_wires",
            json!({
                "handle": sch_handle,
                "wires": [
                    { "start_mm": { "x_mm": p1x, "y_mm": p1y }, "end_mm": { "x_mm": p1x, "y_mm": p1y - 5.08 } },
                    { "start_mm": { "x_mm": p2x, "y_mm": p2y }, "end_mm": { "x_mm": p2x, "y_mm": p2y + 5.08 } },
                ],
            }),
        )
        .await;
    client
        .call_ok(
            "sch_add_labels",
            json!({
                "handle": sch_handle,
                "labels": [
                    { "text": "+5V", "x_mm": p1x, "y_mm": p1y - 5.08 },
                    { "text": "GND", "x_mm": p2x, "y_mm": p2y + 5.08 },
                ],
            }),
        )
        .await;
    client
        .call_ok("save_document", json!({ "handle": sch_handle }))
        .await;

    // 2. Create PCB and forward-annotate R1.
    let pcb = client
        .call_ok(
            "open_document",
            json!({ "path": "rules_zones_board.kicad_pcb", "create": true }),
        )
        .await;
    let pcb_handle = pcb["handle"].as_str().expect("pcb handle").to_owned();

    client
        .call_ok(
            "pcb_update_from_sch",
            json!({ "handle": pcb_handle, "schematic_handle": sch_handle }),
        )
        .await;
    let moved_r1 = client
        .call_ok(
            "pcb_move_footprints",
            json!({
                "handle": pcb_handle,
                "moves": [{
                    "reference": "R1",
                    "x_mm": 23.0,
                    "y_mm": 17.0,
                    "val_visible": false,
                }],
            }),
        )
        .await;
    let r1_gnd_pad = moved_r1[0]["pads"]
        .as_array()
        .expect("R1 pads")
        .iter()
        .find(|p| p["net"] == "/GND")
        .expect("GND pad");
    let (gnd_x, gnd_y) = (
        r1_gnd_pad["x_mm"].as_f64().expect("gx"),
        r1_gnd_pad["y_mm"].as_f64().expect("gy"),
    );

    // 3. Place H1 (with value + not_in_schematic directly) and H2 (plain first,
    //    then updated via pcb_move_footprints).
    let holes = client
        .call_ok(
            "pcb_place_footprints",
            json!({
                "handle": pcb_handle,
                "footprints": [
                    {
                        "library_id": "MountingHole:MountingHole_3.2mm_M3",
                        "x_mm": 6.0,
                        "y_mm": 6.0,
                        "reference": "H1",
                        "value": "M3_HOLE",
                        "attributes": {
                            "not_in_schematic": true,
                            "exclude_from_bom": true,
                            "exclude_from_position_files": true,
                        },
                    },
                    {
                        "library_id": "MountingHole:MountingHole_3.2mm_M3",
                        "x_mm": 40.0,
                        "y_mm": 28.0,
                        "reference": "H2",
                        "value": "M3_HOLE",
                    },
                ],
            }),
        )
        .await;
    assert_eq!(holes[0]["value"], json!("M3_HOLE"));
    assert_eq!(holes[0]["attributes"]["not_in_schematic"], json!(true));
    assert_eq!(holes[0]["attributes"]["exclude_from_bom"], json!(true));
    assert_eq!(
        holes[0]["attributes"]["exclude_from_position_files"],
        json!(true)
    );
    assert_eq!(holes[1]["value"], json!("M3_HOLE"));

    // Re-running pcb_update_from_sch with default options must preserve H2
    // even before not_in_schematic is set on it.
    client
        .call_ok(
            "pcb_update_from_sch",
            json!({ "handle": pcb_handle, "schematic_handle": sch_handle }),
        )
        .await;
    let after_sync = client
        .call_ok("pcb_summary", json!({ "handle": pcb_handle }))
        .await;
    assert_eq!(
        after_sync["footprint_count"],
        json!(3),
        "default pcb_update_from_sch must preserve extra footprints: {after_sync}"
    );

    // Update H2 attributes directly via pcb_move_footprints.
    let updated_h2 = client
        .call_ok(
            "pcb_move_footprints",
            json!({
                "handle": pcb_handle,
                "moves": [{
                    "reference": "H2",
                    "attributes": {
                        "not_in_schematic": true,
                        "exclude_from_bom": true,
                        "exclude_from_position_files": true,
                    },
                }],
            }),
        )
        .await;
    assert_eq!(updated_h2[0]["attributes"]["not_in_schematic"], json!(true));

    // Even with explicit delete_extra_footprints: true, H1 and H2 must survive
    // because both have not_in_schematic: true.
    client
        .call_ok(
            "pcb_update_from_sch",
            json!({
                "handle": pcb_handle,
                "schematic_handle": sch_handle,
                "delete_extra_footprints": true,
            }),
        )
        .await;
    let after_strict_sync = client
        .call_ok("pcb_summary", json!({ "handle": pcb_handle }))
        .await;
    assert_eq!(after_strict_sync["footprint_count"], json!(3));

    // 4. Configure netclass "Power" and assign +5V / GND to it, plus a pattern.
    let rules = client
        .call_ok(
            "pcb_set_design_rules",
            json!({
                "handle": pcb_handle,
                "min_clearance_mm": 0.15,
                "min_track_width_mm": 0.15,
                "copper_edge_clearance_mm": 0.3,
                "hole_clearance_mm": 0.25,
                "net_classes": [{
                    "name": "Power",
                    "clearance_mm": 0.25,
                    "track_width_mm": 0.6,
                    "via_size_mm": 0.8,
                    "via_drill_mm": 0.4,
                }, { "name": "Signal", "clearance_mm": 0.2 }],
                "net_class_assignments": [
                    { "net": "+5V", "netclasses": ["Power"] },
                    { "net": "GND", "netclasses": ["Power"] },
                    { "net": "/FUTURE", "netclasses": ["Power", "Signal"], "mode": "direct" },
                ],
                "net_class_patterns": [
                    { "pattern": "/PWR_*", "netclass": "Power" },
                ],
            }),
        )
        .await;
    assert_power_patterns(&rules);
    let direct = &rules["net_class_assignments"][0];
    assert_eq!(direct["mode"], "direct");
    assert_eq!(direct["net"], "/FUTURE");
    let classes = direct["netclasses"].as_array().expect("direct classes");
    assert!(classes.contains(&json!("Power")) && classes.contains(&json!("Signal")));
    assert!(rules["net_class_assignments_warning"].is_string());

    let cleared = client
        .call_ok(
            "pcb_set_design_rules",
            json!({
                "handle": pcb_handle,
                "net_class_assignments": [{"net": "/FUTURE", "netclasses": [], "mode": "direct"}],
            }),
        )
        .await;
    assert_eq!(cleared["net_class_assignments"], json!([]));
    assert!(cleared.get("net_class_assignments_warning").is_none());
    assert_power_patterns(&cleared);

    // A bad pattern must not remove the existing rule or partially update
    // constraints.
    client
        .call_err(
            "pcb_set_design_rules",
            json!({
                "handle": pcb_handle,
                "copper_edge_clearance_mm": 1.2,
                "net_class_patterns": [{"pattern": "/PWR_*", "netclass": "   "}],
            }),
        )
        .await;
    let unchanged = client
        .call_ok("pcb_design_rules", json!({"handle": pcb_handle}))
        .await;
    assert_eq!(unchanged["constraints"], rules["constraints"]);
    assert_power_patterns(&unchanged);

    // 5. Rounded-rect board outline 46x34 + GND via + whole-board GND zone
    //    WITHOUT any prior pcb_drc call.
    client
        .call_ok(
            "pcb_add_board_outline",
            json!({
                "handle": pcb_handle,
                "top_left_mm": { "x_mm": 0.0, "y_mm": 0.0 },
                "bottom_right_mm": { "x_mm": 46.0, "y_mm": 34.0 },
                "corner_radius_mm": 1.5,
            }),
        )
        .await;
    client
        .call_ok(
            "pcb_add_tracks",
            json!({
                "handle": pcb_handle,
                "tracks": [{
                    "start_mm": { "x_mm": gnd_x, "y_mm": gnd_y },
                    "end_mm": { "x_mm": gnd_x, "y_mm": gnd_y + 2.0 },
                    "width_mm": 0.6,
                    "layer": "BL_F_Cu",
                    "net": "GND",
                }],
            }),
        )
        .await;
    client
        .call_ok(
            "pcb_add_vias",
            json!({
                "handle": pcb_handle,
                "vias": [{
                    "x_mm": gnd_x,
                    "y_mm": gnd_y + 2.0,
                    "size_mm": 0.8,
                    "drill_mm": 0.4,
                    "net": "GND",
                }],
            }),
        )
        .await;

    client
        .call_ok(
            "pcb_add_zone",
            json!({
                "handle": pcb_handle,
                "net": "GND",
                "layers": ["BL_B_Cu"],
                "refill": true,
            }),
        )
        .await;

    let (min_x_nm, max_x_nm) = first_zone_fill_x_span_nm(&mut client, &pcb_handle).await;
    assert!(
        min_x_nm >= 300_000 && max_x_nm <= 45_700_000,
        "expected filled copper clipped to 0.3 mm edge clearance, got x=[{min_x_nm}, {max_x_nm}] nm"
    );

    client
        .call_ok("save_document", json!({ "handle": pcb_handle }))
        .await;
    let drc = client
        .call_ok(
            "pcb_drc",
            json!({ "handle": pcb_handle, "schematic_parity": true }),
        )
        .await;
    assert_eq!(drc["parity_count"], json!(0), "DRC parity: {drc}");
    assert_eq!(drc["unconnected_count"], json!(0), "DRC unconnected: {drc}");
    assert_eq!(drc["violation_count"], json!(0), "DRC violations: {drc}");

    // 6. Raising copper_edge_clearance_mm and immediately calling
    //    pcb_refill_zones must pick up the new rule without requiring a manual
    //    pcb_drc call first.
    client
        .call_ok(
            "pcb_set_design_rules",
            json!({
                "handle": pcb_handle,
                "copper_edge_clearance_mm": 0.8,
            }),
        )
        .await;
    client
        .call_ok("pcb_refill_zones", json!({ "handle": pcb_handle }))
        .await;

    let (min_x_nm2, max_x_nm2) = first_zone_fill_x_span_nm(&mut client, &pcb_handle).await;
    assert!(
        min_x_nm2 >= 800_000 && max_x_nm2 <= 45_200_000,
        "expected refilled copper clipped to updated 0.8 mm edge clearance, got x=[{min_x_nm2}, {max_x_nm2}] nm"
    );

    let drc_after_rule_change = client
        .call_ok(
            "pcb_drc",
            json!({ "handle": pcb_handle, "schematic_parity": true }),
        )
        .await;
    assert_eq!(
        drc_after_rule_change["violation_count"],
        json!(0),
        "DRC violations after edge-clearance update + refill: {drc_after_rule_change}"
    );

    // These tracks leave a 0.5 mm gap, violating only the tighter Power
    // clearance.
    client
        .call_ok(
            "pcb_set_design_rules",
            json!({
                "handle": pcb_handle,
                "net_classes": [{"name": "Power", "clearance_mm": 0.65}],
            }),
        )
        .await;
    let track = |net: &str, y: f64| {
        json!({
            "net": net, "width_mm": 0.25,
            "start_mm": { "x_mm": 10, "y_mm": y },
            "end_mm": { "x_mm": 20, "y_mm": y },
        })
    };
    client
        .call_ok(
            "pcb_add_tracks",
            json!({
                "handle": pcb_handle,
                "tracks": [track("GND", 9.0), track("+5V", 9.75)],
            }),
        )
        .await;
    for _ in 0..2 {
        assert_power_clearance(&mut client, &pcb_handle).await;
    }

    client
        .call_ok("save_document", json!({ "handle": pcb_handle }))
        .await;
    client
        .call_ok("close_document", json!({ "handle": pcb_handle }))
        .await;
    client
        .call_ok("close_document", json!({ "handle": sch_handle }))
        .await;
}

async fn verify_saved_netclasses(mut client: LiveMcpClient) {
    let board = client
        .call_ok(
            "open_document",
            json!({"path": "rules_zones_board.kicad_pcb"}),
        )
        .await;
    let handle = board["handle"].as_str().expect("reopened PCB");
    let sch = client
        .call_ok(
            "open_document",
            json!({"path": "rules_zones_board.kicad_sch"}),
        )
        .await;
    client
        .call_ok(
            "pcb_update_from_sch",
            json!({
                "handle": handle, "schematic_handle": sch["handle"], "dry_run": true,
            }),
        )
        .await;
    assert_power_clearance(&mut client, handle).await;

    // Check that the escaped '+' matches even when /GND no longer has the rule.
    let clear = |net: &str| {
        json!({
            "handle": handle,
            "net_class_assignments": [{"net": net, "netclasses": []}],
        })
    };
    client.call_ok("pcb_set_design_rules", clear("/GND")).await;
    let drc = client.call_ok("pcb_drc", json!({"handle": handle})).await;
    assert!(
        has_clearance_violation(&drc),
        "/+5V lost its clearance: {drc}"
    );
    let cleared = client.call_ok("pcb_set_design_rules", clear("/+5V")).await;
    assert_eq!(
        cleared["net_class_patterns"],
        json!([{"pattern": "/PWR_*", "netclass": "Power"}])
    );
    let drc = client.call_ok("pcb_drc", json!({"handle": handle})).await;
    assert!(
        !has_clearance_violation(&drc),
        "Power rules still applied after clearing them: {drc}"
    );
}

async fn assert_power_clearance(client: &mut LiveMcpClient, handle: &str) {
    let drc = client.call_ok("pcb_drc", json!({"handle": handle})).await;
    assert!(
        has_clearance_violation(&drc),
        "Power clearance was lost: {drc}"
    );
    let rules = client
        .call_ok("pcb_design_rules", json!({"handle": handle}))
        .await;
    assert_power_patterns(&rules);
}

fn has_clearance_violation(drc: &Value) -> bool {
    drc["violations"]
        .as_array()
        .expect("DRC violations")
        .iter()
        .any(|marker| marker["type"] == "DRCET_CLEARANCE")
}

fn assert_power_patterns(rules: &Value) {
    let patterns = rules["net_class_patterns"]
        .as_array()
        .expect("netclass patterns");
    for expected in [r"^/\+5V$", "^/GND$", "/PWR_*"] {
        assert!(
            patterns
                .iter()
                .any(|p| p["pattern"] == expected && p["netclass"] == "Power"),
            "missing Power pattern {expected}: {patterns:?}"
        );
    }
}

async fn first_zone_fill_x_span_nm(client: &mut LiveMcpClient, pcb_handle: &str) -> (i64, i64) {
    let zones = client
        .call_ok(
            "get_items",
            json!({ "handle": pcb_handle, "types": ["KOT_PCB_ZONE"] }),
        )
        .await;
    let nodes = zones[0]["data"]["filled_polygons"][0]["shapes"]["polygons"][0]["outline"]["nodes"]
        .as_array()
        .expect("filled zone polygon nodes");
    let xs: Vec<i64> = nodes
        .iter()
        .filter_map(|node: &Value| {
            node["point"]["x_nm"]
                .as_str()
                .and_then(|s| s.parse::<i64>().ok())
        })
        .collect();
    assert!(!xs.is_empty(), "expected non-empty filled zone vertices");
    (
        *xs.iter().min().expect("min x"),
        *xs.iter().max().expect("max x"),
    )
}
