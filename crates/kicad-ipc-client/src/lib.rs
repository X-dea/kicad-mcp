//! Native Rust client for the KiCad IPC API.
//!
//! This crate is the IPC client layer (L2): it owns the NNG `REQ0` transport,
//! private `kicad-cli api-server` subprocess lifecycle, typed editor/library/
//! schematic/board/job commands, and nanometre-exact geometry transforms. It
//! intentionally has no MCP, `rmcp`, `clap`, or async runtime dependencies so
//! it can be reused standalone by any Rust application.
//!
//! ```no_run
//! use std::time::Duration;
//!
//! use kicad_ipc_client::{Client, proto::kiapi::common::types::DocumentType};
//!
//! # fn main() -> kicad_ipc_client::Result<()> {
//! let mut client = Client::attach(None, "board-inspector", Duration::from_secs(10))?;
//! for board in client.open_documents(DocumentType::DoctypePcb)? {
//!     println!("{} items", client.get_items(&board, &[])?.len());
//! }
//! # Ok(())
//! # }
//! ```

mod board;
mod client;
mod editor;
mod error;
pub mod geometry;
mod headless;
mod library;
mod schematic;
mod tasks;

pub use board::{
    BoardPlotConfig, BoardRenderConfig, DEFAULT_PCB_PLOT_LAYERS, DrcTaskOptions,
    PlaceFootprintOptions,
};
pub use client::Client;
pub use error::{Error, Result};
pub use headless::default_cli_path;
pub use kicad_ipc_proto as proto;
pub use schematic::{PlaceSymbolOptions, SchematicBomConfig};
