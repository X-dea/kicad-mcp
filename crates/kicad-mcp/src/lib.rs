//! Local stdio Model Context Protocol (MCP) server for KiCad.
//!
//! This crate bridges AI agents and MCP clients to KiCad via:
//!
//! - The official KiCad IPC API (`kicad-ipc-client` + `kicad-ipc-proto`) for
//!   live schematic and PCB authoring, inspection, library search, in-memory
//!   ERC/DRC, and export jobs.
//! - Native Rust PCB geometry auditing for checks KiCad DRC does not perform
//!   (acute/right-angle trace bends and circular mounting-hole keepouts).
//!
//! This server operates strictly over local stdio: it does not listen on HTTP
//! or TCP sockets, defaults to read-only mode unless `--allow-writes` is
//! passed, and never automatically retries a failed or timed-out IPC mutation.

mod config;
mod coordinates;
mod document_path;
mod pcb;
mod schematic;
mod server;
mod session;

pub use config::Config;
pub(crate) use coordinates::{PointMm, rounded_mm};
pub use server::KicadMcpServer;
pub use session::Session;

pub(crate) fn default_true() -> bool {
    true
}

pub(crate) fn kiid_str(id: Option<&kicad_ipc_proto::kiapi::common::types::Kiid>) -> &str {
    id.map_or("", |k| k.value.as_str())
}
