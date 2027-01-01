//! Opt-in, self-contained live end-to-end integration test against a real
//! `kicad-cli` process over real MCP stdio.
//!
//! Marked `#[ignore]` so CI environments without KiCad installed stay green.
//! Creates a fresh project inside a temporary directory and requires no
//! external repository fixtures. Run locally with:
//!
//! ```bash
//! KICAD_MCP_TEST_CLI=/path/to/kicad-cli \
//!   cargo test -p kicad-mcp --test live_kicad -- --ignored --nocapture
//! ```

#![allow(
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic,
    clippy::unwrap_used,
    reason = "live integration tests may panic on assertion or setup failures"
)]

mod board_layout;
mod divider;
mod embedded_zone;
mod field_updates;
mod hierarchical_summary;
mod keepouts_bom_and_audits;
mod mirrored_pins;
mod pcb_rules_and_zones;

use std::{
    env, panic,
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};

use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    process::{ChildStdin, ChildStdout, Command},
    sync::Mutex,
    time::timeout,
};

// Each real server loads its own copy of the KiCad libraries.
static LIVE_SESSION: Mutex<()> = Mutex::const_new(());

fn kicad_cli() -> PathBuf {
    if let Ok(path) = env::var("KICAD_MCP_TEST_CLI") {
        return PathBuf::from(path);
    }
    kicad_ipc_client::default_cli_path()
}

struct LiveMcpClient {
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    next_id: u64,
}

impl LiveMcpClient {
    async fn run<F>(
        working_dir: &Path,
        args: &[String],
        scenario: impl FnOnce(Self) -> F + Send + 'static,
    ) where
        F: Future<Output = ()> + Send + 'static,
    {
        let _session = LIVE_SESSION.lock().await;
        let mut child = Command::new(env!("CARGO_BIN_EXE_kicad-mcp"))
            .args(args)
            .current_dir(working_dir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .kill_on_drop(true)
            .spawn()
            .expect("spawn kicad-mcp binary");
        let stdin = child.stdin.take().expect("child stdin");
        let stdout = BufReader::new(child.stdout.take().expect("child stdout"));
        let mut client = Self {
            stdin,
            stdout,
            next_id: 1,
        };
        // The scenario owns the pipes. A failed assertion closes stdin and
        // lets the server clean up KiCad before the harness reports the panic.
        let outcome = tokio::spawn(async move {
            client.initialize().await;
            scenario(client).await;
        })
        .await;
        let exit = timeout(Duration::from_secs(10), child.wait()).await;
        if exit.is_err() {
            child.kill().await.expect("terminate unresponsive test MCP");
        }
        if let Err(err) = outcome {
            panic::resume_unwind(err.into_panic());
        }
        let status = exit
            .expect("MCP timed out after stdin closed")
            .expect("wait for MCP");
        assert!(status.success(), "MCP exited with {status}");
    }

    async fn initialize(&mut self) {
        self.send_request(
            "initialize",
            json!({
                "protocolVersion": "2025-03-26",
                "capabilities": {},
                "clientInfo": { "name": "kicad-mcp-live-test", "version": "0.1.0" },
            }),
        )
        .await;
        self.send_notification("notifications/initialized", json!({}))
            .await;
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
            .expect("write JSON-RPC frame");
        self.stdin.flush().await.expect("flush stdin");

        loop {
            let mut buf = String::new();
            let read = timeout(Duration::from_secs(120), self.stdout.read_line(&mut buf))
                .await
                .expect("timed out waiting for live KiCad MCP response")
                .expect("read stdout line");
            assert!(read > 0, "kicad-mcp closed stdout unexpectedly");
            let value: Value = serde_json::from_str(buf.trim()).expect("valid JSON-RPC response");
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

    async fn call_ok(&mut self, name: &str, arguments: Value) -> Value {
        let reply = self
            .send_request(
                "tools/call",
                json!({ "name": name, "arguments": arguments }),
            )
            .await;
        let result = &reply["result"];
        assert_ne!(
            result["isError"],
            json!(true),
            "tool `{name}` failed: {reply}"
        );
        let text = result["content"][0]["text"]
            .as_str()
            .expect("text content block");
        serde_json::from_str(text).expect("JSON tool payload")
    }

    async fn call_err(&mut self, name: &str, arguments: Value) -> String {
        let reply = self
            .send_request(
                "tools/call",
                json!({ "name": name, "arguments": arguments }),
            )
            .await;
        let result = &reply["result"];
        assert_eq!(
            result["isError"],
            json!(true),
            "expected tool `{name}` to fail, got: {reply}"
        );
        result["content"][0]["text"]
            .as_str()
            .expect("error text content block")
            .to_owned()
    }
}

/// Converts whole-number JSON floats (e.g. `1.0`, `90.0`) into integers to
/// match JavaScript/TypeScript MCP hosts (`JSON.parse` / `JSON.stringify`).
fn normalize_js_numbers(value: &mut Value) {
    match value {
        Value::Number(num) => {
            if let Some(f) = num.as_f64()
                && f.is_finite()
                && f.fract() == 0.0
                && (i64::MIN as f64..=i64::MAX as f64).contains(&f)
            {
                *value = json!(f as i64);
            }
        }
        Value::Array(items) => {
            for item in items {
                normalize_js_numbers(item);
            }
        }
        Value::Object(map) => {
            for entry in map.values_mut() {
                normalize_js_numbers(entry);
            }
        }
        _ => {}
    }
}

#[tokio::test]
#[ignore = "requires local KiCad 11+ installation"]
async fn zero_arg_auto_mode_connects_to_gui_or_falls_back_to_headless() {
    let dir = tempfile::tempdir().expect("tempdir");
    let args: Vec<String> = match env::var("KICAD_MCP_TEST_CLI") {
        Ok(cli) => vec!["--kicad-cli".into(), cli],
        Err(_) => Vec::new(),
    };
    LiveMcpClient::run(dir.path(), &args, |mut client| async move {
        let status = client.call_ok("status", json!({})).await;
        assert_eq!(status["connection_policy"], "auto");
        assert_eq!(status["writes_enabled"], json!(true));
        assert_eq!(status["raw_enabled"], json!(false));
        match status["mode"].as_str() {
            Some("attach") => {
                assert!(status.get("fallback_reason").is_none());
                assert_eq!(status["libraries_loaded"], Value::Null);
            }
            Some("headless") => {
                assert!(
                    status["fallback_reason"]
                        .as_str()
                        .is_some_and(|r| !r.is_empty()),
                    "auto fallback must report fallback_reason: {status}"
                );
                assert_eq!(status["libraries_loaded"], json!(false));
            }
            other => panic!("unexpected status mode `{other:?}`: {status}"),
        }
    })
    .await;
}
