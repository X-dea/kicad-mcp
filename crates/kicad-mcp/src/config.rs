//! CLI and environment configuration for [`crate::Session`].

use std::path::PathBuf;

use clap::{Parser, builder::BoolishValueParser};

/// Command-line and environment configuration for the `kicad-mcp` stdio server.
#[derive(Debug, Clone, Parser)]
#[command(
    name = "kicad-mcp",
    version,
    about = "Local stdio MCP server for KiCad (IPC API, ERC/DRC, and DFM geometry auditing)"
)]
pub struct Config {
    /// Force launching a private headless `kicad-cli api-server` subprocess
    /// instead of probing for a running KiCad GUI first.
    #[arg(long, env = "KICAD_MCP_HEADLESS", value_parser = BoolishValueParser::new())]
    pub headless: bool,

    /// Explicit `kicad-cli` executable path used when launching headless
    /// sessions (either with `--headless` or on automatic fallback).
    #[arg(long, env = "KICAD_MCP_CLI")]
    pub kicad_cli: Option<PathBuf>,

    /// Explicit KiCad GUI IPC socket URL or path. Forces attach mode without
    /// falling back to headless. Setting `KICAD_API_SOCKET` also forces attach
    /// mode; otherwise `kicad-mcp` attaches to the default GUI socket when
    /// available and falls back to headless mode.
    #[arg(long)]
    pub socket: Option<String>,

    /// Disable creating, modifying, deleting, saving, and exporting files or
    /// design items. Writes are enabled by default.
    #[arg(long, env = "KICAD_MCP_READ_ONLY", value_parser = BoolishValueParser::new())]
    pub read_only: bool,

    /// Enable verified `raw_ipc` commands across the entire KiCad session.
    /// Cannot be combined with `--read-only`.
    #[arg(long)]
    pub allow_raw: bool,

    /// Send, receive, and headless startup timeout in milliseconds.
    #[arg(
        long,
        default_value_t = 10_000,
        value_parser = clap::value_parser!(u64).range(1..=2_147_483_647)
    )]
    pub timeout_ms: u64,

    /// Diagnostic log filter written strictly to stderr (overridden by
    /// `RUST_LOG`).
    #[arg(long, env = "KICAD_MCP_LOG", default_value = "info")]
    pub log_level: String,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            headless: false,
            kicad_cli: None,
            socket: None,
            read_only: false,
            allow_raw: false,
            timeout_ms: 10_000,
            log_level: "info".to_owned(),
        }
    }
}
