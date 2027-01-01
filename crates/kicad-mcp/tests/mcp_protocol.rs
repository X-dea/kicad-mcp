//! Real stdio JSON-RPC 2.0 MCP protocol tests against the compiled `kicad-mcp`
//! binary (runs without requiring a KiCad installation).

#![allow(
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic,
    clippy::unwrap_used,
    reason = "integration test harness may panic on protocol assertion failures"
)]

use std::{path::Path, process::Stdio, time::Duration};

use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    process::{Child, ChildStdin, ChildStdout, Command},
    time::timeout,
};

struct StdioMcpClient {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    next_id: u64,
}

impl StdioMcpClient {
    async fn spawn(working_dir: &Path, extra_args: &[&str]) -> Self {
        Self::spawn_with_env(working_dir, extra_args, &[]).await
    }

    async fn spawn_with_env(
        working_dir: &Path,
        extra_args: &[&str],
        extra_env: &[(&str, &str)],
    ) -> Self {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_kicad-mcp"));
        cmd.args(extra_args)
            .current_dir(working_dir)
            .env_remove("KICAD_MCP_HEADLESS")
            .env_remove("KICAD_MCP_READ_ONLY")
            .env_remove("KICAD_MCP_CLI")
            .env_remove("KICAD_API_SOCKET")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        for (k, v) in extra_env {
            cmd.env(k, v);
        }
        let mut child = cmd.spawn().expect("spawn kicad-mcp binary");
        let stdin = child.stdin.take().expect("child stdin");
        let stdout = BufReader::new(child.stdout.take().expect("child stdout"));
        Self {
            child,
            stdin,
            stdout,
            next_id: 1,
        }
    }

    async fn send_request(&mut self, method: &str, params: Value) -> Value {
        let id = self.next_id;
        self.next_id = self.next_id.saturating_add(1);
        let msg = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        let mut line = serde_json::to_string(&msg).expect("serialize request");
        line.push('\n');
        self.stdin
            .write_all(line.as_bytes())
            .await
            .expect("write JSON-RPC line");
        self.stdin.flush().await.expect("flush stdin");

        loop {
            let mut buf = String::new();
            let read = timeout(Duration::from_secs(10), self.stdout.read_line(&mut buf))
                .await
                .expect("timed out waiting for MCP response")
                .expect("read stdout line");
            assert!(read > 0, "kicad-mcp closed stdout unexpectedly");
            let value: Value = serde_json::from_str(buf.trim()).expect("valid JSON-RPC frame");
            if value.get("id").and_then(Value::as_u64) == Some(id) {
                return value;
            }
        }
    }

    async fn send_notification(&mut self, method: &str, params: Value) {
        let msg = json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params,
        });
        let mut line = serde_json::to_string(&msg).expect("serialize notification");
        line.push('\n');
        self.stdin
            .write_all(line.as_bytes())
            .await
            .expect("write notification");
        self.stdin.flush().await.expect("flush stdin");
    }

    async fn initialize(&mut self) -> Value {
        let reply = self
            .send_request(
                "initialize",
                json!({
                    "protocolVersion": "2025-03-26",
                    "capabilities": {},
                    "clientInfo": { "name": "kicad-mcp-test", "version": "0.1.0" },
                }),
            )
            .await;
        self.send_notification("notifications/initialized", json!({}))
            .await;
        reply
    }

    async fn call_tool(&mut self, name: &str, arguments: Value) -> Value {
        self.send_request(
            "tools/call",
            json!({
                "name": name,
                "arguments": arguments,
            }),
        )
        .await
    }

    async fn close(mut self) {
        drop(self.stdin);
        let _ = timeout(Duration::from_secs(5), self.child.wait()).await;
    }
}

fn tool_payload(reply: &Value) -> Value {
    let result = &reply["result"];
    assert_ne!(
        result["isError"],
        json!(true),
        "unexpected tool error: {reply}"
    );
    assert!(
        result.get("structuredContent").is_none(),
        "tools should emit JSON once via text content without duplicate structuredContent: {reply}"
    );
    let text = result["content"][0]["text"]
        .as_str()
        .expect("text content block");
    serde_json::from_str(text).expect("valid JSON text payload")
}

#[tokio::test]
async fn stdio_handshake_exposes_compact_tools_annotations_and_fail_closed_gates() {
    let dir = tempfile::tempdir().expect("tempdir");

    // 1. Default mode allows writes, hides raw_ipc/api_messages/api_schema, and
    //    strips schema boilerplate.
    let mut client = StdioMcpClient::spawn(dir.path(), &[]).await;

    let init = client.initialize().await;
    assert_eq!(init["result"]["serverInfo"]["name"], "kicad-mcp");

    let list = client.send_request("tools/list", json!({})).await;
    let tools = list["result"]["tools"].as_array().expect("tools array");
    assert_eq!(tools.len(), 45, "expected 45 standard MCP tools");

    let by_name: std::collections::HashMap<&str, &Value> = tools
        .iter()
        .map(|t| (t["name"].as_str().expect("tool name"), t))
        .collect();

    assert!(!by_name.contains_key("raw_ipc"));
    assert!(!by_name.contains_key("api_messages"));
    assert!(!by_name.contains_key("api_schema"));
    assert!(!by_name.contains_key("pcb_unconnected"));
    assert!(by_name.contains_key("pcb_place_footprints"));
    assert!(by_name.contains_key("pcb_add_keepout"));
    assert!(by_name.contains_key("pcb_add_texts"));

    // Verify compact schema post-processing removed `$schema`,
    // `"format":"double"`, and opaque `outputSchema` wrappers.
    let serialized = serde_json::to_string(tools).expect("serialize tools");
    assert!(
        !serialized.contains("\"$schema\""),
        "per-tool $schema boilerplate should be stripped"
    );
    assert!(
        !serialized.contains("\"format\":\"double\""),
        "redundant double format boilerplate should be stripped"
    );
    assert!(
        !serialized.contains("\"outputSchema\""),
        "opaque array outputSchema boilerplate should not be emitted"
    );

    for name in ["sch_add_texts", "pcb_add_texts"] {
        let texts = &by_name[name]["inputSchema"]["properties"]["texts"];
        assert_eq!(texts["minItems"], 1, "{name}");
        let item = &texts["items"];
        assert_eq!(item["additionalProperties"], false, "{name}");
        let lines = &item["properties"]["lines"];
        assert_eq!(lines["contains"]["minLength"], 1, "{name}");
        assert_eq!(lines["items"]["not"]["pattern"], r"[\r\n]", "{name}");
        let choices = item["oneOf"].as_array().expect("inline text choices");
        assert_eq!(choices.len(), 2);
        for (field, kind) in [("text", "string"), ("lines", "array")] {
            assert!(
                choices.iter().any(|choice| {
                    choice["required"] == json!([field])
                        && choice["properties"][field]["type"] == kind
                }),
                "{name} must require a non-null {field} in its branch"
            );
        }
    }

    // Verify read-only vs mutating MCP ToolAnnotations.
    assert_eq!(
        by_name["status"]["annotations"]["readOnlyHint"],
        json!(true)
    );
    assert_eq!(
        by_name["pcb_audit_geometry"]["annotations"]["readOnlyHint"],
        json!(true)
    );
    assert_eq!(
        by_name["pcb_drc"]["annotations"]["readOnlyHint"],
        json!(true)
    );
    assert_eq!(
        by_name["pcb_design_rules"]["annotations"]["readOnlyHint"],
        json!(true)
    );
    assert_eq!(
        by_name["delete_items"]["annotations"]["destructiveHint"],
        json!(true)
    );
    assert_eq!(
        by_name["pcb_update_from_sch"]["annotations"]["destructiveHint"],
        json!(true)
    );
    assert_eq!(
        by_name["sch_update_from_pcb"]["annotations"]["readOnlyHint"],
        json!(false)
    );
    assert_eq!(
        by_name["sch_update_from_pcb"]["annotations"]["destructiveHint"],
        json!(true)
    );
    for destructive_tool in [
        "update_items",
        "close_document",
        "pcb_move_footprints",
        "pcb_flip_items",
        "pcb_set_design_rules",
        "pcb_export",
        "sch_move_symbols",
        "sch_remap_symbol_pins",
        "sch_export",
    ] {
        assert_eq!(
            by_name[destructive_tool]["annotations"]["destructiveHint"],
            json!(true),
            "{destructive_tool} modifies or overwrites existing state/files"
        );
    }
    assert_eq!(
        by_name["pcb_set_layers"]["annotations"]["destructiveHint"],
        json!(true)
    );
    let set_layers_desc = by_name["pcb_set_layers"]["description"]
        .as_str()
        .expect("pcb_set_layers description");
    assert!(
        set_layers_desc.contains("non-copper") && set_layers_desc.contains("permanently deletes"),
        "pcb_set_layers description should warn about deleting items on disabled non-copper layers: {set_layers_desc}"
    );
    let non_copper_desc =
        by_name["pcb_set_layers"]["inputSchema"]["properties"]["non_copper_layers"]["description"]
            .as_str()
            .expect("non_copper_layers description");
    assert!(
        non_copper_desc.contains("replaces") && non_copper_desc.contains("permanently"),
        "non_copper_layers schema should warn about full replacement and deletion: {non_copper_desc}"
    );
    assert_eq!(
        by_name["sch_place_symbols"]["annotations"]["readOnlyHint"],
        json!(false)
    );
    assert_eq!(
        by_name["sch_add_texts"]["annotations"]["readOnlyHint"],
        json!(false)
    );
    assert_eq!(
        by_name["pcb_add_texts"]["annotations"]["readOnlyHint"],
        json!(false)
    );
    assert_eq!(
        by_name["pcb_place_footprints"]["annotations"]["readOnlyHint"],
        json!(false)
    );
    assert_eq!(
        by_name["pcb_add_keepout"]["annotations"]["readOnlyHint"],
        json!(false)
    );
    assert_eq!(
        by_name["pcb_add_keepout"]["annotations"]["destructiveHint"],
        json!(false)
    );
    assert_eq!(
        by_name["pcb_set_design_rules"]["annotations"]["readOnlyHint"],
        json!(false)
    );

    // Default mode permits write validation rather than rejecting at the write
    // gate (e.g. creating a document over an existing file hits overwrite
    // protection rather than "writes disabled").
    let existing = dir.path().join("existing.kicad_sch");
    std::fs::write(&existing, "(kicad_sch)").expect("write fixture");
    let overwrite_err = client
        .call_tool(
            "open_document",
            json!({ "path": "existing.kicad_sch", "create": true }),
        )
        .await;
    assert_eq!(overwrite_err["result"]["isError"], json!(true));
    assert!(
        overwrite_err["result"]["content"][0]["text"]
            .as_str()
            .expect("error text")
            .contains("overwrite")
    );

    // Out-of-range library_search limit and invalid pagination/nickname flags
    // fail closed before touching KiCad.
    let bad_limit = client
        .call_tool("library_search", json!({ "limit": 0 }))
        .await;
    assert_eq!(bad_limit["result"]["isError"], json!(true));
    assert!(
        bad_limit["result"]["content"][0]["text"]
            .as_str()
            .expect("error text")
            .contains("1..=2000")
    );
    let bad_offset = client
        .call_tool("library_search", json!({ "queries": ["R"], "offset": 5 }))
        .await;
    assert_eq!(bad_offset["result"]["isError"], json!(true));
    assert!(
        bad_offset["result"]["content"][0]["text"]
            .as_str()
            .expect("error text")
            .contains("offset")
    );
    let bad_libs_only = client
        .call_tool(
            "library_search",
            json!({ "library": "Device", "libraries_only": true }),
        )
        .await;
    assert_eq!(bad_libs_only["result"]["isError"], json!(true));
    assert!(
        bad_libs_only["result"]["content"][0]["text"]
            .as_str()
            .expect("error text")
            .contains("libraries_only")
    );

    // sch_select_sheet requires a path/UUID string rather than an unvalidated
    // raw SheetPath object; verify rejection happens at deserialization rather
    // than failing later on the unknown document handle.
    let raw_sheet_obj = client
        .call_tool(
            "sch_select_sheet",
            json!({ "handle": "1", "sheet_path": { "path": ["bogus-uuid"] } }),
        )
        .await;
    let raw_sheet_err = raw_sheet_obj["error"]["message"]
        .as_str()
        .or_else(|| {
            (raw_sheet_obj["result"]["isError"] == json!(true))
                .then(|| raw_sheet_obj["result"]["content"][0]["text"].as_str())
                .flatten()
        })
        .unwrap_or("");
    assert!(
        raw_sheet_err.contains("invalid type") && raw_sheet_err.contains("expected a string"),
        "raw SheetPath object must fail deserialization as invalid type, got: {raw_sheet_obj}"
    );

    // Unknown parameter names fail closed at deserialization instead of being
    // silently ignored. Assert the error specifically names the unknown field
    // so read-only "writes disabled" errors cannot mask a missing
    // `deny_unknown_fields`.
    for (tool, bad_field, args) in [
        ("load_libraries", "kind", json!({ "kind": "symbol" })),
        (
            "pcb_add_tracks",
            "net_name",
            json!({
                "handle": "pcb1",
                "tracks": [{
                    "start_mm": { "x_mm": 0.0, "y_mm": 0.0 },
                    "end_mm": { "x_mm": 1.0, "y_mm": 0.0 },
                    "net_name": "GND",
                }],
            }),
        ),
        (
            "pcb_move_footprints",
            "ref_x_mm",
            json!({
                "handle": "pcb1",
                "moves": [{ "reference": "R1", "ref_x_mm": 10.0 }],
            }),
        ),
        (
            "pcb_add_zone",
            "inset_from_board_outline_mm",
            json!({
                "handle": "pcb1",
                "net": "GND",
                "inset_from_board_outline_mm": 0.5,
            }),
        ),
        (
            "pcb_audit_geometry",
            "keepout_areas",
            json!({ "handle": "pcb1", "keepout_areas": [] }),
        ),
        (
            "pcb_set_design_rules",
            "constraints",
            json!({
                "handle": "pcb1",
                "constraints": { "min_clearance_mm": 0.15 },
            }),
        ),
        (
            "update_items",
            "id",
            json!({
                "handle": "pcb1",
                "items": [{
                    "type": "kiapi.board.types.Track",
                    "data": {},
                    "id": "unexpected",
                }],
            }),
        ),
    ] {
        let reply = client.call_tool(tool, args).await;
        let err_msg = reply["error"]["message"]
            .as_str()
            .or_else(|| {
                (reply["result"]["isError"] == json!(true))
                    .then(|| reply["result"]["content"][0]["text"].as_str())
                    .flatten()
            })
            .unwrap_or("");
        assert!(
            err_msg.contains("unknown field") && err_msg.contains(bad_field),
            "unknown field `{bad_field}` on `{tool}` must fail deserialization, got: {reply}"
        );
    }

    // Verify intuitive schema properties.
    assert!(
        by_name["get_items"]["inputSchema"]["properties"]
            .get("ids")
            .is_some(),
        "get_items should expose ids filter"
    );
    assert!(
        by_name["pcb_set_layers"]["inputSchema"]["properties"]
            .get("copper_layers")
            .is_some(),
        "pcb_set_layers should expose copper_layers"
    );
    assert!(
        by_name["pcb_add_zone"]["inputSchema"]["properties"]
            .get("pad_connection")
            .is_some()
            && by_name["pcb_add_zone"]["inputSchema"]["properties"]
                .get("board_inset_mm")
                .is_none(),
        "pcb_add_zone should expose pad_connection without legacy board_inset_mm"
    );
    assert!(
        by_name["pcb_drc"]["inputSchema"]["properties"]
            .get("unconnected_only")
            .is_some()
            && by_name["pcb_drc"]["inputSchema"]["properties"]
                .get("net")
                .is_some(),
        "pcb_drc should expose unconnected_only and net filters"
    );
    assert!(
        by_name["pcb_add_diff_pair"]["inputSchema"]["properties"]
            .get("miter_mm")
            .is_some(),
        "pcb_add_diff_pair should expose miter_mm"
    );
    assert!(
        !by_name["pcb_move_footprints"]["inputSchema"]
            .to_string()
            .contains("ref_angle_deg"),
        "pcb_move_footprints must not expose KiCad-11-ignored ref_angle_deg"
    );
    assert!(
        by_name["pcb_place_footprints"]["inputSchema"]
            .to_string()
            .contains("not_in_schematic")
            && by_name["pcb_place_footprints"]["inputSchema"]
                .to_string()
                .contains("\"value\""),
        "pcb_place_footprints should expose value and footprint attributes"
    );
    assert!(
        by_name["pcb_move_footprints"]["inputSchema"]
            .to_string()
            .contains("not_in_schematic"),
        "pcb_move_footprints should expose footprint attributes"
    );
    assert!(
        by_name["sch_export"]["inputSchema"]
            .to_string()
            .contains("\"bom\"")
            && by_name["sch_export"]["inputSchema"]["properties"]
                .get("exclude_dnp")
                .is_some()
            && by_name["sch_export"]["inputSchema"]["properties"]
                .get("group_symbols")
                .is_some(),
        "sch_export should expose bom format and BOM options"
    );
    assert!(
        by_name["sch_export"]["description"]
            .as_str()
            .expect("sch_export description")
            .contains("project directory")
            && by_name["pcb_export"]["description"]
                .as_str()
                .expect("pcb_export description")
                .contains("project directory"),
        "export tool descriptions should clarify project-relative output paths"
    );
    let pcb_export_schema = by_name["pcb_export"]["inputSchema"].to_string();
    assert!(
        pcb_export_schema.contains("\"top_only\"") && pcb_export_schema.contains("\"bottom_only\""),
        "pcb_export should expose single-side copper presets top_only and bottom_only"
    );
    let lib_search_props = &by_name["library_search"]["inputSchema"]["properties"];
    assert!(lib_search_props.get("exact").is_some());
    assert!(lib_search_props.get("libraries_only").is_some());
    assert!(lib_search_props.get("offset").is_some());
    assert_eq!(lib_search_props["limit"]["default"], json!(25));
    let sch_netlist_props = &by_name["sch_netlist"]["inputSchema"]["properties"];
    assert_eq!(sch_netlist_props["verbose"]["default"], json!(false));
    let audit = &by_name["pcb_audit_geometry"]["inputSchema"]["properties"];
    assert!(audit.get("check_rule_areas").is_none());
    assert!(audit.get("keepout_areas").is_none());
    for audit_prop in [
        "require_routing",
        "min_miter_length_mm",
        "check_octilinear",
        "forbid_t_junctions",
        "check_center_alignment",
        "check_redundant_tracks",
        "keepouts",
        "auto_mounting_hole_radius_mm",
        "forbid_trace_layers",
        "reference_plane_checks",
        "silkscreen",
    ] {
        assert!(
            audit.get(audit_prop).is_some(),
            "pcb_audit_geometry should expose `{audit_prop}`"
        );
    }
    assert!(
        by_name["pcb_set_design_rules"]["inputSchema"]["properties"]
            .get("net_class_assignments")
            .is_some()
            && by_name["pcb_set_design_rules"]["inputSchema"]["properties"]
                .get("net_class_patterns")
                .is_some(),
        "pcb_set_design_rules should expose net_class_assignments and net_class_patterns"
    );
    let definitions = &by_name["pcb_set_design_rules"]["inputSchema"]["$defs"];
    let assignment = &definitions["NetClassAssignmentSpec"];
    assert_eq!(assignment["properties"]["mode"]["default"], "persistent");
    assert_eq!(assignment["additionalProperties"], false);
    assert!(
        definitions["AssignmentMode"]["oneOf"]
            .as_array()
            .expect("assignment mode choices")
            .iter()
            .any(|mode| mode["const"] == "direct"),
        "per-net assignments must support explicit direct mode"
    );

    client.close().await;

    // 2. --read-only refuses mutating operations fail-closed.
    let mut ro_client = StdioMcpClient::spawn(dir.path(), &["--read-only"]).await;
    ro_client.initialize().await;
    let denied_create = ro_client
        .call_tool(
            "open_document",
            json!({ "path": "denied.kicad_sch", "create": true }),
        )
        .await;
    assert_eq!(denied_create["result"]["isError"], json!(true));
    assert!(
        denied_create["result"]["content"][0]["text"]
            .as_str()
            .expect("error text")
            .contains("writes disabled")
    );
    ro_client.close().await;

    // 3. Combining --read-only and --allow-raw fails CLI startup.
    let conflict = Command::new(env!("CARGO_BIN_EXE_kicad-mcp"))
        .args(["--read-only", "--allow-raw"])
        .current_dir(dir.path())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .await
        .expect("run kicad-mcp with conflicting flags");
    assert!(
        !conflict.success(),
        "--read-only and --allow-raw must fail closed"
    );

    // 4. Enabling --allow-raw registers raw_ipc, api_messages, and api_schema.
    let mut raw_client = StdioMcpClient::spawn(dir.path(), &["--allow-raw"]).await;
    raw_client.initialize().await;

    let raw_list = raw_client.send_request("tools/list", json!({})).await;
    let raw_tools = raw_list["result"]["tools"].as_array().expect("tools array");
    assert_eq!(
        raw_tools.len(),
        48,
        "expected 48 MCP tools with --allow-raw"
    );

    let raw_by_name: std::collections::HashMap<&str, &Value> = raw_tools
        .iter()
        .map(|t| (t["name"].as_str().expect("tool name"), t))
        .collect();
    assert_eq!(
        raw_by_name["raw_ipc"]["annotations"]["destructiveHint"],
        json!(true)
    );

    // Schema and catalog discovery work without KiCad running.
    let all_types_reply = raw_client.call_tool("api_messages", json!({})).await;
    assert_eq!(
        all_types_reply["result"]["content"]
            .as_array()
            .expect("content blocks")
            .len(),
        1,
        "array tool results should emit a single JSON text fallback block"
    );
    let all_types = tool_payload(&all_types_reply);
    assert_eq!(all_types.as_array().expect("types array").len(), 469);

    let no_match = raw_client
        .call_tool("api_messages", json!({ "query": "__no_such_message__" }))
        .await;
    assert_eq!(no_match["result"]["content"][0]["text"], json!("[]"));
    assert_eq!(tool_payload(&no_match), json!([]));

    let commands = tool_payload(
        &raw_client
            .call_tool("api_messages", json!({ "commands_only": true }))
            .await,
    );
    assert_eq!(commands.as_array().expect("commands array").len(), 136);

    let schema = tool_payload(
        &raw_client
            .call_tool(
                "api_schema",
                json!({ "message_type": "kiapi.schematic.commands.PlaceSymbolFromLibrary" }),
            )
            .await,
    );
    assert_eq!(
        schema["response_type"],
        "kiapi.common.commands.PlaceFromLibraryResponse"
    );

    let invalid = raw_client
        .call_tool("api_schema", json!({ "message_type": "os.system" }))
        .await;
    assert_eq!(invalid["result"]["isError"], json!(true));

    let empty = tool_payload(
        &raw_client
            .call_tool("api_messages", json!({ "query": "google.protobuf.Empty" }))
            .await,
    );
    assert_eq!(empty, json!(["google.protobuf.Empty"]));

    raw_client.close().await;
}

#[tokio::test]
async fn boolean_env_vars_accept_numeric_values_and_false_does_not_conflict() {
    let dir = tempfile::tempdir().expect("tempdir");

    // 1. KICAD_MCP_READ_ONLY=1 enables read-only mode.
    let mut ro_env =
        StdioMcpClient::spawn_with_env(dir.path(), &[], &[("KICAD_MCP_READ_ONLY", "1")]).await;
    ro_env.initialize().await;
    let denied = ro_env
        .call_tool(
            "open_document",
            json!({ "path": "denied.kicad_sch", "create": true }),
        )
        .await;
    assert_eq!(denied["result"]["isError"], json!(true));
    assert!(
        denied["result"]["content"][0]["text"]
            .as_str()
            .expect("error text")
            .contains("writes disabled")
    );
    ro_env.close().await;

    // 2. KICAD_MCP_READ_ONLY=false / 0 does not conflict with --allow-raw.
    for falsy in ["false", "0"] {
        let mut raw_env = StdioMcpClient::spawn_with_env(
            dir.path(),
            &["--allow-raw"],
            &[("KICAD_MCP_READ_ONLY", falsy)],
        )
        .await;
        raw_env.initialize().await;
        let list = raw_env.send_request("tools/list", json!({})).await;
        let tools = list["result"]["tools"].as_array().expect("tools array");
        assert_eq!(
            tools.len(),
            48,
            "KICAD_MCP_READ_ONLY={falsy} with --allow-raw should register 48 tools"
        );
        raw_env.close().await;
    }

    // 3. KICAD_MCP_HEADLESS=1 starts cleanly; KICAD_MCP_HEADLESS=false / 0 does
    //    not conflict with --socket.
    let mut headless_env =
        StdioMcpClient::spawn_with_env(dir.path(), &[], &[("KICAD_MCP_HEADLESS", "1")]).await;
    headless_env.initialize().await;
    headless_env.close().await;

    for falsy in ["false", "0"] {
        let mut socket_env = StdioMcpClient::spawn_with_env(
            dir.path(),
            &["--socket", "ipc:///tmp/kicad/api.sock"],
            &[("KICAD_MCP_HEADLESS", falsy)],
        )
        .await;
        socket_env.initialize().await;
        socket_env.close().await;
    }

    // 4. Active env conflicts and invalid boolean env values still fail closed.
    for (args, env_pair) in [
        (&["--allow-raw"][..], ("KICAD_MCP_READ_ONLY", "1")),
        (&["--allow-raw"][..], ("KICAD_MCP_READ_ONLY", "true")),
        (
            &["--socket", "ipc:///tmp/kicad/api.sock"][..],
            ("KICAD_MCP_HEADLESS", "1"),
        ),
        (&[][..], ("KICAD_MCP_READ_ONLY", "invalid")),
        (&[][..], ("KICAD_MCP_HEADLESS", "invalid")),
    ] {
        let status = Command::new(env!("CARGO_BIN_EXE_kicad-mcp"))
            .args(args)
            .current_dir(dir.path())
            .env_remove("KICAD_MCP_HEADLESS")
            .env_remove("KICAD_MCP_READ_ONLY")
            .env(env_pair.0, env_pair.1)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .await
            .expect("spawn kicad-mcp for fail-closed env check");
        assert!(
            !status.success(),
            "expected failure for args={args:?} env={env_pair:?}"
        );
    }
}
