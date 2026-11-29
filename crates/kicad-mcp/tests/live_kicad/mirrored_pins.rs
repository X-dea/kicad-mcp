//! Netlist connectivity for mirrored and rotated schematic symbols.

use std::{fs, panic, path::PathBuf};

use serde_json::json;

use super::{LiveMcpClient, kicad_cli, normalize_js_numbers};

#[tokio::test]
#[ignore = "requires local KiCad installation with standard symbol libraries"]
async fn repeated_netlist_export_connects_the_reported_pins_of_mirrored_rotated_symbols() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let xml = tmp.path().join("pins.xml");
    let args = [
        "--headless".into(),
        "--kicad-cli".into(),
        kicad_cli().to_string_lossy().into_owned(),
        "--allow-writes".into(),
    ];
    LiveMcpClient::run(tmp.path(), &args, move |client| {
        verify_mirrored_pins(client, xml)
    })
    .await;
}

async fn verify_mirrored_pins(mut client: LiveMcpClient, xml: PathBuf) {
    let doc = client
        .call_ok(
            "open_document",
            json!({
                "kind": "schematic", "path": "pins.kicad_sch", "create": true
            }),
        )
        .await;
    let handle = &doc["handle"];
    client
        .call_ok(
            "sch_place_symbols",
            json!({
                "handle": handle,
                "symbols": [
                    { "library_id": "Device:R", "reference": "R1", "value": "10k", "x_mm": 50.8, "y_mm": 50.8 },
                    { "library_id": "Device:Q_NMOS", "reference": "Q1", "value": "2N7002", "x_mm": 101.6, "y_mm": 50.8 },
                    { "library_id": "Device:Q_NMOS", "reference": "Q2", "value": "2N7002", "x_mm": 152.4, "y_mm": 50.8 },
                ],
            }),
        )
        .await;
    let export = json!({ "handle": handle, "format": "netlist_xml", "output_path": xml });
    client.call_ok("sch_export", export.clone()).await;
    let first = fs::read_to_string(&xml).expect("first netlist");
    assert!(first.contains("<value>10k</value>"));
    assert!(!first.contains("/R1P1"));
    let plot = json!({ "handle": handle, "format": "svg", "output_path": "plots" });
    let svg = xml.with_file_name("plots").join("pins.svg");
    client.call_ok("sch_export", plot.clone()).await;
    assert!(
        !fs::read_to_string(&svg)
            .expect("first SVG")
            .contains("R1P1")
    );

    client
        .call_ok(
            "sch_move_symbols",
            json!({ "handle": handle, "moves": [
                { "reference": "R1", "angle_deg": 90, "mirror_x": true },
                { "reference": "Q1", "angle_deg": 90, "mirror_y": true },
                { "reference": "Q2", "angle_deg": 270, "mirror_y": true }
            ] }),
        )
        .await;
    let symbols = client
        .call_ok(
            "get_items",
            json!({ "handle": handle, "types": ["KOT_SCH_SYMBOL"] }),
        )
        .await;
    let mut r1 = symbols
        .as_array()
        .expect("symbols")
        .iter()
        .find(|s| s["data"]["reference_field"]["text"]["text"] == "R1")
        .expect("R1")
        .clone();
    r1["data"]["value_field"]["text"]["text"] = json!("24.9k");
    normalize_js_numbers(&mut r1);
    // Sending back the full symbol definition (even after JS-style number
    // normalization) must strip the unchanged definition and preserve its pins.
    client
        .call_ok("update_items", json!({ "handle": handle, "items": [r1] }))
        .await;
    let pins = client
        .call_ok("sch_pins", json!({ "handle": handle }))
        .await;
    let pins = pins.as_array().expect("pins");
    assert_eq!(pins.len(), 8);
    let mut wires = Vec::new();
    let mut labels = Vec::new();
    for pin in pins {
        let reference = pin["reference"].as_str().expect("reference");
        let number = pin["pin"].as_str().expect("pin");
        let x = pin["x_mm"].as_f64().expect("x");
        let y = pin["y_mm"].as_f64().expect("y");
        // Extend each wire outward opposite to the pin's inward body direction.
        let (dx, dy) = match pin["orientation"].as_str().expect("orientation") {
            "SPO_RIGHT" => (-2.54, 0.0),
            "SPO_LEFT" => (2.54, 0.0),
            "SPO_UP" => (0.0, 2.54),
            "SPO_DOWN" => (0.0, -2.54),
            other => panic!("unexpected pin orientation: {other}"),
        };
        wires.push(json!({
            "start_mm": { "x_mm": x, "y_mm": y },
            "end_mm": { "x_mm": x + dx, "y_mm": y + dy }
        }));
        labels.push(json!({
            "text": format!("{reference}P{number}"),
            "x_mm": x + dx,
            "y_mm": y + dy
        }));
    }
    client
        .call_ok("sch_add_wires", json!({ "handle": handle, "wires": wires }))
        .await;
    client
        .call_ok(
            "sch_add_labels",
            json!({ "handle": handle, "labels": labels }),
        )
        .await;
    // Headless SVG export must reject unsaved schematic edits without creating
    // the output directory.
    let unsaved_svg_dir = xml.with_file_name("unsaved-plots");
    let unsaved_err = client
        .call_err(
            "sch_export",
            json!({ "handle": handle, "format": "svg", "output_path": "unsaved-plots" }),
        )
        .await;
    assert!(
        unsaved_err.contains("save_document"),
        "expected unsaved export error, got: {unsaved_err}"
    );
    assert!(
        !unsaved_svg_dir.exists(),
        "rejected headless sch_export must not create output directory"
    );

    client.call_ok("sch_export", export).await;
    client.call_ok("sch_export", plot).await;
    assert!(
        fs::read_to_string(svg)
            .expect("updated SVG")
            .contains("R1P1")
    );
    let second = fs::read_to_string(xml).expect("updated netlist");
    assert!(second.contains("<value>24.9k</value>"));
    for (reference, expected_pins) in [
        ("R1", &["1", "2"][..]),
        ("Q1", &["D", "G", "S"][..]),
        ("Q2", &["D", "G", "S"][..]),
    ] {
        for pin in expected_pins {
            let name = format!("name=\"/{reference}P{pin}\"");
            let (_, nodes) = second.split_once(&name).expect("named net");
            let (nodes, _) = nodes.split_once("</net>").expect("end of net");
            assert!(
                nodes.contains(&format!("<node ref=\"{reference}\" pin=\"{pin}\"")),
                "{name}: {nodes}"
            );
        }
    }
}
