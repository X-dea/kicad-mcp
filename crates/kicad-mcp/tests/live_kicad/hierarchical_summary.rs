//! Live verification of per-sheet `page` and `symbols` grouping in
//! `sch_summary` on a hierarchical schematic with repeated subsheets and mixed
//! paper sizes.

use std::{fs, path::PathBuf};

use serde_json::{Value, json};

use super::{LiveMcpClient, kicad_cli};

const ROOT_SCH: &str = r#"(kicad_sch
  (version 20231120)
  (generator "eeschema")
  (generator_version "8.0")
  (uuid "00000000-0000-4000-8000-000000000001")
  (paper "A5")
  (lib_symbols)
  (sheet (at 25.4 25.4) (size 25.4 25.4)
    (stroke (width 0.1524) (type solid))
    (fill (color 0 0 0 0.0000))
    (uuid "11111111-1111-4111-8111-111111111111")
    (property "Sheetname" "ChannelA" (at 25.4 24.6884 0)
      (effects (font (size 1.27 1.27)) (justify left bottom)))
    (property "Sheetfile" "channel.kicad_sch" (at 25.4 51.3846 0)
      (effects (font (size 1.27 1.27)) (justify left top)))
    (instances
      (project "hier"
        (path "/00000000-0000-4000-8000-000000000001" (page "2"))))
  )
  (sheet (at 63.5 25.4) (size 25.4 25.4)
    (stroke (width 0.1524) (type solid))
    (fill (color 0 0 0 0.0000))
    (uuid "22222222-2222-4222-8222-222222222222")
    (property "Sheetname" "ChannelB" (at 63.5 24.6884 0)
      (effects (font (size 1.27 1.27)) (justify left bottom)))
    (property "Sheetfile" "channel.kicad_sch" (at 63.5 51.3846 0)
      (effects (font (size 1.27 1.27)) (justify left top)))
    (instances
      (project "hier"
        (path "/00000000-0000-4000-8000-000000000001" (page "3"))))
  )
  (sheet (at 101.6 25.4) (size 25.4 25.4)
    (stroke (width 0.1524) (type solid))
    (fill (color 0 0 0 0.0000))
    (uuid "44444444-4444-4444-8444-444444444444")
    (property "Sheetname" "SubA" (at 101.6 24.6884 0)
      (effects (font (size 1.27 1.27)) (justify left bottom)))
    (property "Sheetfile" "sub_a/parent.kicad_sch" (at 101.6 51.3846 0)
      (effects (font (size 1.27 1.27)) (justify left top)))
    (instances
      (project "hier"
        (path "/00000000-0000-4000-8000-000000000001" (page "4"))))
  )
  (sheet (at 139.7 25.4) (size 25.4 25.4)
    (stroke (width 0.1524) (type solid))
    (fill (color 0 0 0 0.0000))
    (uuid "55555555-5555-4555-8555-555555555555")
    (property "Sheetname" "SubB" (at 139.7 24.6884 0)
      (effects (font (size 1.27 1.27)) (justify left bottom)))
    (property "Sheetfile" "sub_b/parent.kicad_sch" (at 139.7 51.3846 0)
      (effects (font (size 1.27 1.27)) (justify left top)))
    (instances
      (project "hier"
        (path "/00000000-0000-4000-8000-000000000001" (page "6"))))
  )
  (sheet_instances
    (path "/" (page "1")))
)
"#;

const CHANNEL_SCH: &str = r#"(kicad_sch
  (version 20231120)
  (generator "eeschema")
  (generator_version "8.0")
  (uuid "33333333-3333-4333-8333-333333333333")
  (paper "A3" portrait)
  (lib_symbols)
)
"#;

const SUB_A_PARENT_SCH: &str = r#"(kicad_sch
  (version 20231120)
  (generator "eeschema")
  (generator_version "8.0")
  (uuid "66666666-6666-4666-8666-666666666666")
  (paper "A4")
  (lib_symbols)
  (sheet (at 25.4 25.4) (size 25.4 25.4)
    (stroke (width 0.1524) (type solid))
    (fill (color 0 0 0 0.0000))
    (uuid "77777777-7777-4777-8777-777777777777")
    (property "Sheetname" "Leaf" (at 25.4 24.6884 0)
      (effects (font (size 1.27 1.27)) (justify left bottom)))
    (property "Sheetfile" "leaf.kicad_sch" (at 25.4 51.3846 0)
      (effects (font (size 1.27 1.27)) (justify left top)))
  )
)
"#;

const SUB_B_PARENT_SCH: &str = r#"(kicad_sch
  (version 20231120)
  (generator "eeschema")
  (generator_version "8.0")
  (uuid "88888888-8888-4888-8888-888888888888")
  (paper "A4")
  (lib_symbols)
  (sheet (at 25.4 25.4) (size 25.4 25.4)
    (stroke (width 0.1524) (type solid))
    (fill (color 0 0 0 0.0000))
    (uuid "99999999-9999-4999-8999-999999999999")
    (property "Sheetname" "Leaf" (at 25.4 24.6884 0)
      (effects (font (size 1.27 1.27)) (justify left bottom)))
    (property "Sheetfile" "leaf.kicad_sch" (at 25.4 51.3846 0)
      (effects (font (size 1.27 1.27)) (justify left top)))
  )
)
"#;

const LEAF_A_SCH: &str = r#"(kicad_sch
  (version 20231120)
  (generator "eeschema")
  (generator_version "8.0")
  (uuid "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa")
  (paper "A2" portrait)
  (lib_symbols)
)
"#;

const LEAF_B_SCH: &str = r#"(kicad_sch
  (version 20231120)
  (generator "eeschema")
  (generator_version "8.0")
  (uuid "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb")
  (paper "A4" portrait)
  (lib_symbols)
)
"#;

#[tokio::test]
#[ignore = "requires local KiCad installation with standard symbol libraries"]
async fn hierarchical_sch_summary_groups_page_and_symbols_by_sheet_and_scopes_selected_sheet() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let root = dunce::canonicalize(tmp.path()).expect("canonicalize tempdir");
    let project_dir = root.join("hier");
    fs::create_dir(&project_dir).expect("create project dir");
    fs::create_dir(project_dir.join("sub_a")).expect("create sub_a dir");
    fs::create_dir(project_dir.join("sub_b")).expect("create sub_b dir");
    fs::write(project_dir.join("hier.kicad_pro"), "{}\n").expect("write kicad_pro");
    fs::write(project_dir.join("hier.kicad_sch"), ROOT_SCH).expect("write root sch");
    fs::write(project_dir.join("channel.kicad_sch"), CHANNEL_SCH).expect("write child sch");
    fs::write(
        project_dir.join("sub_a").join("parent.kicad_sch"),
        SUB_A_PARENT_SCH,
    )
    .expect("write sub_a parent sch");
    fs::write(
        project_dir.join("sub_b").join("parent.kicad_sch"),
        SUB_B_PARENT_SCH,
    )
    .expect("write sub_b parent sch");
    fs::write(project_dir.join("sub_a").join("leaf.kicad_sch"), LEAF_A_SCH)
        .expect("write sub_a leaf sch");
    fs::write(project_dir.join("sub_b").join("leaf.kicad_sch"), LEAF_B_SCH)
        .expect("write sub_b leaf sch");

    let args = vec![
        "--headless".into(),
        "--kicad-cli".into(),
        kicad_cli().to_string_lossy().into_owned(),
    ];
    LiveMcpClient::run(&root, &args, move |client| {
        verify_hierarchical_summary(client, project_dir)
    })
    .await;
}

async fn verify_hierarchical_summary(mut client: LiveMcpClient, project_dir: PathBuf) {
    let sch = client
        .call_ok(
            "open_document",
            json!({ "path": project_dir.join("hier.kicad_sch"), "kind": "schematic" }),
        )
        .await;
    let doc_handle = sch["handle"].as_str().expect("root handle").to_owned();

    let root_view = client
        .call_ok(
            "sch_select_sheet",
            json!({ "handle": doc_handle, "sheet_path": "/" }),
        )
        .await;
    let root_handle = root_view["handle"].as_str().expect("root view").to_owned();

    let ch_a_view = client
        .call_ok(
            "sch_select_sheet",
            json!({ "handle": doc_handle, "sheet_path": "/ChannelA/" }),
        )
        .await;
    let ch_a_handle = ch_a_view["handle"].as_str().expect("ch_a view").to_owned();

    // Place R1 on the A5 root sheet and R101 on the shared A3 portrait child
    // sheet (which instantiates in both /ChannelA/ and /ChannelB/).
    let _ = client
        .call_ok(
            "sch_place_symbols",
            json!({
                "handle": root_handle,
                "symbols": [{
                    "library_id": "Device:R",
                    "x_mm": 101.6,
                    "y_mm": 76.2,
                    "reference": "R1",
                    "value": "10k",
                }],
            }),
        )
        .await;
    let _ = client
        .call_ok(
            "sch_place_symbols",
            json!({
                "handle": ch_a_handle,
                "symbols": [{
                    "library_id": "Device:R",
                    "x_mm": 241.3,
                    "y_mm": 304.8,
                    "reference": "R101",
                    "value": "4.7k",
                }],
            }),
        )
        .await;

    // Save and reopen so KiCad materializes symbol instances for both
    // repeated subsheets sharing `channel.kicad_sch`.
    let _ = client
        .call_ok("save_document", json!({ "handle": doc_handle }))
        .await;
    let _ = client
        .call_ok("close_document", json!({ "handle": doc_handle }))
        .await;
    let sch = client
        .call_ok(
            "open_document",
            json!({ "path": project_dir.join("hier.kicad_sch"), "kind": "schematic" }),
        )
        .await;
    let doc_handle = sch["handle"]
        .as_str()
        .expect("reopened root handle")
        .to_owned();
    let ch_b_view = client
        .call_ok(
            "sch_select_sheet",
            json!({ "handle": doc_handle, "sheet_path": "/ChannelB/" }),
        )
        .await;
    let ch_b_handle = ch_b_view["handle"]
        .as_str()
        .expect("reopened ch_b view")
        .to_owned();

    // Whole-document summary: 7 sheets, each carrying its own page and symbols.
    let all = client
        .call_ok("sch_summary", json!({ "handle": doc_handle }))
        .await;
    assert_eq!(all["sheet_path"], Value::Null);
    assert!(all.get("page").is_none());
    assert!(all.get("symbols").is_none());
    assert_eq!(all["symbol_count"], json!(3), "summary={all:#}");

    let sheets = all["sheets"].as_array().expect("sheets array");
    assert_eq!(sheets.len(), 7);
    let find_sheet = |path: &str| -> &Value {
        sheets
            .iter()
            .find(|s| s["path"] == path)
            .unwrap_or_else(|| panic!("missing sheet `{path}` in {all}"))
    };

    let root_sheet = find_sheet("/");
    assert_eq!(root_sheet["page"]["size"], "PS_A5");
    assert_eq!(root_sheet["page"]["orientation"], "PO_LANDSCAPE");
    assert_eq!(root_sheet["page"]["width_mm"], json!(210.0));
    assert_eq!(root_sheet["page"]["height_mm"], json!(148.0));
    assert_eq!(root_sheet["symbol_count"], json!(1));
    assert_eq!(root_sheet["symbols"][0]["reference"], "R1");

    for sub in ["/ChannelA/", "/ChannelB/"] {
        let sub_sheet = find_sheet(sub);
        assert_eq!(sub_sheet["page"]["size"], "PS_A3");
        assert_eq!(sub_sheet["page"]["orientation"], "PO_PORTRAIT");
        assert_eq!(sub_sheet["page"]["width_mm"], json!(297.0));
        assert_eq!(sub_sheet["page"]["height_mm"], json!(420.0));
        assert_eq!(sub_sheet["symbol_count"], json!(1));
        assert_eq!(sub_sheet["symbols"][0]["y_mm"], json!(304.8));
    }

    // Distinct subsheets in different subdirectories share the same relative
    // filename (`leaf.kicad_sch`) and must keep their own page sizes.
    let leaf_a = find_sheet("/SubA/Leaf/");
    assert_eq!(leaf_a["page"]["size"], "PS_A2");
    assert_eq!(leaf_a["page"]["orientation"], "PO_PORTRAIT");
    assert_eq!(leaf_a["page"]["width_mm"], json!(420.0));
    assert_eq!(leaf_a["page"]["height_mm"], json!(594.0));

    let leaf_b = find_sheet("/SubB/Leaf/");
    assert_eq!(leaf_b["page"]["size"], "PS_A4");
    assert_eq!(leaf_b["page"]["orientation"], "PO_PORTRAIT");
    assert_eq!(leaf_b["page"]["width_mm"], json!(210.0));
    assert_eq!(leaf_b["page"]["height_mm"], json!(297.0));

    // Sheet-scoped summary: sheets[] contains only the selected sheet and
    // top-level counts match its scope.
    let ch_b = client
        .call_ok("sch_summary", json!({ "handle": ch_b_handle }))
        .await;
    assert_eq!(ch_b["sheet_path"], "/ChannelB/");
    assert_eq!(ch_b["symbol_count"], json!(1));
    assert_eq!(ch_b["net_count"], json!(2));
    let ch_b_sheets = ch_b["sheets"].as_array().expect("scoped sheets");
    assert_eq!(ch_b_sheets.len(), 1);
    assert_eq!(ch_b_sheets[0]["path"], "/ChannelB/");
    assert_eq!(ch_b_sheets[0]["page"]["size"], "PS_A3");
    assert_eq!(ch_b_sheets[0]["page"]["orientation"], "PO_PORTRAIT");
    assert_eq!(ch_b_sheets[0]["page"]["width_mm"], json!(297.0));
    assert_eq!(ch_b_sheets[0]["page"]["height_mm"], json!(420.0));
    assert_eq!(ch_b_sheets[0]["symbol_count"], json!(1));
}
