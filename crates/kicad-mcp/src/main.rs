//! CLI entrypoint for the `kicad-mcp` stdio MCP server.
//!
//! Initializes structured diagnostics on `stderr` only (never `stdout`, which
//! carries MCP JSON-RPC frames), constructs the stateful
//! [`kicad_mcp::Session`], and serves [`kicad_mcp::KicadMcpServer`] until EOF.

use std::{env, io};

use anyhow::{Context, Result};
use clap::Parser;
use kicad_mcp::{Config, KicadMcpServer, Session};
use rmcp::ServiceExt;
use tracing_subscriber::EnvFilter;

#[tokio::main]
async fn main() -> Result<()> {
    let config = Config::parse();
    init_tracing(&config.log_level)?;

    let session = Session::new(config)?;
    let service = KicadMcpServer::new(session)
        .serve(rmcp::transport::stdio())
        .await?;
    service.waiting().await?;
    Ok(())
}

fn init_tracing(default_filter: &str) -> Result<()> {
    let env_filter = match env::var("RUST_LOG") {
        Ok(val) => Some(val),
        Err(env::VarError::NotPresent) => None,
        Err(err) => return Err(err).context("RUST_LOG is not valid UTF-8"),
    };
    let filter = build_env_filter(env_filter.as_deref(), default_filter)?;
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(io::stderr)
        .with_ansi(false)
        .with_target(true)
        .try_init();
    Ok(())
}

fn build_env_filter(rust_log: Option<&str>, default_filter: &str) -> Result<EnvFilter> {
    match rust_log {
        Some(raw) if !raw.is_empty() => {
            EnvFilter::try_new(raw).with_context(|| format!("invalid RUST_LOG filter `{raw}`"))
        }
        _ => EnvFilter::try_new(default_filter)
            .with_context(|| format!("invalid --log-level filter `{default_filter}`")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn env_filter_accepts_valid_directives_and_rejects_invalid_log_levels() {
        assert!(build_env_filter(None, "info").is_ok());
        assert!(build_env_filter(Some("debug,kicad_mcp=trace"), "info").is_ok());
        assert!(build_env_filter(Some(""), "warn").is_ok());

        let bad_flag = build_env_filter(None, "kicad_mcp=[unclosed")
            .expect_err("invalid --log-level must fail closed");
        assert!(bad_flag.to_string().contains("--log-level"));

        let bad_env = build_env_filter(Some("kicad_mcp=[unclosed"), "info")
            .expect_err("invalid RUST_LOG must fail closed");
        assert!(bad_env.to_string().contains("RUST_LOG"));
    }
}
