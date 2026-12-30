//! Model Context Protocol (`rmcp`) server wiring exposing KiCad IPC
//! operations and native DFM geometry auditing.

use std::sync::{Arc, Mutex};

use anyhow::{Result, anyhow};
use kicad_ipc_proto as proto;
use rmcp::{
    ServerHandler,
    handler::server::{router::tool::ToolRouter, wrapper::Parameters},
    model::{CallToolResult, ContentBlock, Implementation, ServerCapabilities, ServerConfig},
    tool, tool_handler, tool_router,
};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::{
    Session,
    session::{DocumentKind, ItemUpdate, LibrarySearchRequest},
};

mod pcb;
mod schematic;

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct OpenDocumentParams {
    /// Path to `.kicad_sch` or `.kicad_pcb` (relative to server cwd).
    path: String,
    /// Document kind: `schematic` or `pcb` (inferred from extension if
    /// omitted).
    kind: Option<DocumentKind>,
    /// Create new document in memory (requires `--allow-writes`; never
    /// overwrites).
    #[serde(default)]
    create: bool,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct HandleParams {
    /// Active document handle.
    handle: String,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct GetItemsParams {
    /// Active document handle.
    handle: String,
    /// `KiCadObjectType` enum names to filter by (e.g.
    /// `["KOT_PCB_FOOTPRINT"]`).
    types: Option<Vec<String>>,
    /// Exact item UUIDs to fetch (cannot be combined with `types`).
    ids: Option<Vec<String>>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct UpdateItemsParams {
    /// Active document handle.
    handle: String,
    /// Items as `{"type": "...", "data": {...}}` from `get_items` with UUIDs
    /// preserved.
    items: Vec<ItemUpdate>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct DeleteItemsParams {
    /// Active document handle.
    handle: String,
    /// Item UUIDs to delete (fails if any UUID does not exist).
    ids: Vec<String>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct LoadLibrariesParams {
    /// Max wait in seconds (`[0.001, 300]`, default `60`).
    #[serde(default = "default_library_timeout_s")]
    timeout_s: f64,
    /// Include full per-library status array (default `false`).
    #[serde(default)]
    verbose: bool,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct ApiMessagesParams {
    /// Case-insensitive substring filter over protobuf names.
    #[serde(default)]
    query: String,
    /// Return only verified IPC command request types.
    #[serde(default)]
    commands_only: bool,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct ApiSchemaParams {
    /// Full protobuf message name (e.g.
    /// `kiapi.schematic.commands.PlaceSymbolFromLibrary`).
    message_type: String,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct RawIpcParams {
    /// Verified IPC request type from `api_messages(commands_only=true)`.
    request_type: String,
    /// Strict protobuf JSON payload (int64 as decimal strings; `Any` uses
    /// `@type`).
    payload: Map<String, Value>,
    /// Exact response type from `api_schema(request_type).response_type`.
    response_type: String,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct ReferenceFilterParams {
    /// Active document handle.
    handle: String,
    /// Component reference filter (e.g. `"U1"`, `"J1"`).
    reference: Option<String>,
}

/// MCP server exposing KiCad IPC and PCB geometry-audit tools over stdio.
pub struct KicadMcpServer {
    session: Arc<Mutex<Session>>,
    tool_router: ToolRouter<Self>,
}

impl KicadMcpServer {
    /// Wraps a [`Session`] in a thread-safe [`KicadMcpServer`].
    pub fn new(session: Session) -> Self {
        let raw_enabled = session.config().allow_raw;
        let mut tool_router = Self::session_tools();
        tool_router.merge(Self::schematic_tools());
        tool_router.merge(Self::pcb_tools());
        if raw_enabled {
            tool_router.merge(Self::raw_tools());
        }
        let tool_router = compact_tool_router(tool_router);
        Self {
            session: Arc::new(Mutex::new(session)),
            tool_router,
        }
    }

    async fn run(
        &self,
        call: impl FnOnce(&mut Session) -> Result<Value> + Send + 'static,
    ) -> CallToolResult {
        let session = Arc::clone(&self.session);
        let result = tokio::task::spawn_blocking(move || {
            let mut guard = session
                .lock()
                .map_err(|_| anyhow!("KiCad session mutex poisoned"))?;
            let res = call(&mut guard);
            guard.recover_headless_after_error(res)
        })
        .await
        .map_err(anyhow::Error::from)
        .and_then(|res| res);
        into_tool_result(result)
    }
}

#[tool_router(router = session_tools)]
impl KicadMcpServer {
    // ── Session & document lifecycle ─────────────────────────────────────────

    #[tool(
        description = "Connect to KiCad, ping it, and report server version, proto commit, permissions, and open document count.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn status(&self) -> CallToolResult {
        self.run(Session::status).await
    }

    #[tool(
        description = "Open an existing schematic/PCB or create a new one in memory and return its session handle. Creation requires --allow-writes and never overwrites existing files.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            open_world_hint = false
        )
    )]
    async fn open_document(&self, Parameters(p): Parameters<OpenDocumentParams>) -> CallToolResult {
        self.run(move |s| s.open_document(&p.path, p.kind, p.create))
            .await
    }

    #[tool(
        description = "List open schematic and PCB documents with their session handles.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn list_documents(&self) -> CallToolResult {
        self.run(Session::list_documents).await
    }

    #[tool(
        description = "Save a document to disk. Requires --allow-writes.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn save_document(&self, Parameters(p): Parameters<HandleParams>) -> CallToolResult {
        self.run(move |s| s.save_document(&p.handle)).await
    }

    #[tool(
        description = "Revert a document to its last saved state on disk, discarding unsaved edits. Requires --allow-writes.",
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            open_world_hint = false
        )
    )]
    async fn revert_document(&self, Parameters(p): Parameters<HandleParams>) -> CallToolResult {
        self.run(move |s| s.revert_document(&p.handle)).await
    }

    #[tool(
        description = "Close an open document and release its session handle (plus any sheet-view handles for that schematic). Passing a sheet-view handle from `sch_select_sheet` only releases that view and leaves the underlying schematic open. Required in headless mode before opening a different project; requires --allow-writes when attached to a GUI.",
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            open_world_hint = false
        )
    )]
    async fn close_document(&self, Parameters(p): Parameters<HandleParams>) -> CallToolResult {
        self.run(move |s| s.close_document(&p.handle)).await
    }

    #[tool(
        description = "Read schematic/PCB items as protobuf JSON ({type, data}). Filter by `types` (e.g. [\"KOT_PCB_FOOTPRINT\"]) or exact `ids` (UUIDs) to avoid huge zone-polygon dumps.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn get_items(&self, Parameters(p): Parameters<GetItemsParams>) -> CallToolResult {
        self.run(move |s| s.get_items(&p.handle, p.types.as_deref(), p.ids.as_deref()))
            .await
    }

    #[tool(
        description = "Update items by UUID. Edit PCB fields through their parent footprint. A failed batch can apply some edits. Read back every target before retrying. Requires --allow-writes.",
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            open_world_hint = false
        )
    )]
    async fn update_items(&self, Parameters(p): Parameters<UpdateItemsParams>) -> CallToolResult {
        self.run(move |s| s.update_items(&p.handle, p.items)).await
    }

    #[tool(
        description = "Delete explicitly listed item UUIDs after verifying all exist. Requires --allow-writes.",
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            open_world_hint = false
        )
    )]
    async fn delete_items(&self, Parameters(p): Parameters<DeleteItemsParams>) -> CallToolResult {
        self.run(move |s| s.delete_items(&p.handle, &p.ids)).await
    }

    // ── Libraries ────────────────────────────────────────────────────────────

    #[tool(
        description = "Headless mode: load all configured KiCad libraries and wait for completion. Returns loaded/failed counts (`verbose: true` includes per-library entries).",
        annotations(read_only_hint = true, idempotent_hint = true, open_world_hint = false)
    )]
    async fn load_libraries(
        &self,
        Parameters(p): Parameters<LoadLibrariesParams>,
    ) -> CallToolResult {
        self.run(move |s| s.load_libraries(p.timeout_s, p.verbose))
            .await
    }

    #[tool(
        description = "Search symbols, footprints or design blocks. Returns nickname:entry strings in items. Use exact: true to check known IDs (returns found/missing), libraries_only: true for a {nickname: count} map, or offset/limit for single queries and listings. Auto-loads headless libraries.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn library_search(
        &self,
        Parameters(p): Parameters<LibrarySearchRequest>,
    ) -> CallToolResult {
        self.run(move |s| s.library_search(p)).await
    }
}

#[tool_router(router = raw_tools)]
impl KicadMcpServer {
    // ── Raw protobuf escape hatch (registered only when --allow-writes
    // --allow-raw) ─

    #[tool(
        description = "Discover pinned KiCad protobuf message and verified IPC command names.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    fn api_messages(&self, Parameters(p): Parameters<ApiMessagesParams>) -> CallToolResult {
        let names = proto::list_messages(&p.query, p.commands_only)
            .into_iter()
            .map(Value::String)
            .collect();
        into_tool_result(Ok(Value::Array(names)))
    }

    #[tool(
        description = "Inspect a KiCad protobuf type's exact fields, enums, oneofs, and verified response_type.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    fn api_schema(&self, Parameters(p): Parameters<ApiSchemaParams>) -> CallToolResult {
        into_tool_result(proto::describe_schema(&p.message_type).map_err(anyhow::Error::from))
    }

    #[tool(
        description = "Invoke any verified IPC command using strict protobuf JSON (int64 as decimal strings). Requires --allow-writes and --allow-raw.",
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            open_world_hint = false
        )
    )]
    async fn raw_ipc(&self, Parameters(p): Parameters<RawIpcParams>) -> CallToolResult {
        self.run(move |s| s.raw_ipc(&p.request_type, Value::Object(p.payload), &p.response_type))
            .await
    }
}

#[tool_handler(router = self.tool_router)]
impl ServerHandler for KicadMcpServer {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new(
                env!("CARGO_PKG_NAME"),
                env!("CARGO_PKG_VERSION"),
            ))
            .with_instructions(
                "Local KiCad MCP server. Start with `status`, then `open_document` or \
                 `list_documents`. Coordinates are millimetres in KiCad's Y-down frame \
                 (+X right, +Y down); positive `angle_deg` rotates counter-clockwise on screen \
                 (+90° maps Right → Up). Prefer batched tools (`library_search` with `queries`, \
                 `sch_place_symbols`, `sch_add_wires` polylines, \
                 `pcb_update_from_sch`, `pcb_place_footprints`, `pcb_move_footprints`, \
                 `pcb_add_tracks` polylines with `miter_mm`, `pcb_add_texts`, `pcb_drc` \
                 (`unconnected_only: true` while routing), `pcb_export` \
                 `render_top`/`render_bottom`/`png`) and filtered `get_items`. \
                 Never blindly retry a failed or timed-out write without inspecting document state.",
            )
    }
}

fn compact_tool_router<S: Send + Sync + 'static>(router: ToolRouter<S>) -> ToolRouter<S> {
    let mut compacted = ToolRouter::new();
    for mut route in router {
        let mut schema = (*route.attr.input_schema).clone();
        strip_schema_boilerplate(&mut schema);
        route.attr.input_schema = Arc::new(schema);
        compacted.add_route(route);
    }
    compacted
}

fn strip_schema_boilerplate(map: &mut Map<String, Value>) {
    map.remove("$schema");
    if map.get("format").and_then(Value::as_str) == Some("double") {
        map.remove("format");
    }
    for value in map.values_mut() {
        strip_value_boilerplate(value);
    }
}

fn strip_value_boilerplate(value: &mut Value) {
    match value {
        Value::Object(obj) => strip_schema_boilerplate(obj),
        Value::Array(arr) => {
            for item in arr {
                strip_value_boilerplate(item);
            }
        }
        _ => {}
    }
}

fn into_tool_result(result: Result<Value>) -> CallToolResult {
    match result {
        Ok(value) => CallToolResult::success(vec![ContentBlock::text(value.to_string())]),
        Err(error) => {
            let message = format!("{error:#}");
            if let Some(kicad_ipc_client::Error::UpdateBatch {
                status,
                expected,
                results,
            }) = error.downcast_ref()
            {
                let outcomes = results
                    .iter()
                    .enumerate()
                    .map(|(index, result)| {
                        let mut entry = Map::new();
                        entry.insert("reply_index".into(), json!(index));
                        entry.insert(
                            "status".into(),
                            json!(
                                result
                                    .status
                                    .as_ref()
                                    .map_or("ISC_UNKNOWN", |s| s.code().as_str_name())
                            ),
                        );
                        if let Some(msg) = result
                            .status
                            .as_ref()
                            .map(|s| s.error_message.as_str())
                            .filter(|s| !s.is_empty())
                        {
                            entry.insert("message".into(), json!(msg));
                        }
                        if let Some(id) = result
                            .item
                            .as_ref()
                            .and_then(|i| proto::decode_any_uuid(i).ok().flatten())
                        {
                            entry.insert("id".into(), json!(id));
                        }
                        entry.insert("payload_returned".into(), json!(result.item.is_some()));
                        Value::Object(entry)
                    })
                    .collect::<Vec<_>>();
                let detail = json!({
                    "error": message,
                    "status": status.as_str_name(),
                    "requested": expected,
                    "missing_results": expected.saturating_sub(results.len()),
                    "results": outcomes,
                });
                return CallToolResult::error(vec![ContentBlock::text(detail.to_string())]);
            }
            CallToolResult::error(vec![ContentBlock::text(message)])
        }
    }
}

fn default_library_timeout_s() -> f64 {
    60.0
}

#[cfg(test)]
mod tests {
    use proto::kiapi::common::{
        commands::{ItemStatus, ItemStatusCode, ItemUpdateResult},
        types::ItemRequestStatus,
    };

    use super::*;

    #[test]
    fn batch_errors_report_all_available_statuses_and_missing_replies() {
        let outcome = |code: ItemStatusCode, msg: &str| ItemUpdateResult {
            status: Some(ItemStatus {
                code: code.into(),
                error_message: msg.into(),
            }),
            ..Default::default()
        };
        let error = kicad_ipc_client::Error::UpdateBatch {
            status: ItemRequestStatus::IrsOk,
            expected: 4,
            results: vec![
                outcome(ItemStatusCode::IscInvalidType, "unsupported item"),
                outcome(ItemStatusCode::IscOk, ""),
                ItemUpdateResult::default(),
            ],
        };
        let response = into_tool_result(Err(error.into()));
        assert_eq!(response.is_error, Some(true));
        assert!(response.structured_content.is_none());
        let text = response
            .content
            .first()
            .and_then(|block| block.as_text())
            .expect("batch error text");
        let detail: Value = serde_json::from_str(&text.text).expect("JSON batch detail");
        assert_eq!(detail["status"], "IRS_OK");
        assert_eq!(detail["missing_results"], 1);
        assert_eq!(detail["results"][0]["status"], "ISC_INVALID_TYPE");
        assert_eq!(detail["results"][0]["message"], "unsupported item");
        assert!(detail["results"][0].get("id").is_none());
        assert_eq!(detail["results"][1]["status"], "ISC_OK");
        assert!(detail["results"][1].get("message").is_none());
        assert_eq!(detail["results"][1]["payload_returned"], false);
        assert_eq!(detail["results"][2]["status"], "ISC_UNKNOWN");
    }
}
