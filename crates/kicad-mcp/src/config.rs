//! CLI and environment configuration for [`crate::Session`].

use std::path::PathBuf;

use clap::Parser;

/// Command-line and environment configuration for the `kicad-mcp` stdio server.
#[derive(Debug, Clone, Parser)]
#[command(
    name = "kicad-mcp",
    version,
    about = "Local stdio MCP server for KiCad (IPC API, ERC/DRC, and DFM geometry auditing)"
)]
pub struct Config {
    /// Launch and own a private headless `kicad-cli api-server` subprocess.
    #[arg(long, env = "KICAD_MCP_HEADLESS", conflicts_with = "socket")]
    pub headless: bool,

    /// Explicit `kicad-cli` executable path (used with `--headless`).
    #[arg(long, env = "KICAD_MCP_CLI")]
    pub kicad_cli: Option<PathBuf>,

    /// Existing KiCad GUI IPC socket URL or path. Defaults to
    /// `KICAD_API_SOCKET` (read by `kicad-ipc-client`) or the platform default
    /// socket path when `--headless` is not set.
    #[arg(long)]
    pub socket: Option<String>,

    /// Permit creating, modifying, deleting, saving, and exporting files or
    /// design items. Defaults to read-only mode.
    #[arg(long)]
    pub allow_writes: bool,

    /// Enable verified `raw_ipc` commands across the entire KiCad session.
    /// Requires `--allow-writes`.
    #[arg(long, requires = "allow_writes")]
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
            allow_writes: false,
            allow_raw: false,
            timeout_ms: 10_000,
            log_level: "info".to_owned(),
        }
    }
}
