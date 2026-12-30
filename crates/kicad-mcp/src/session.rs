//! Stateful KiCad session managing connection lifecycle, document handles,
//! fail-closed write/raw gates, item updates, library readiness, and IPC
//! export job execution.

use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::{Context, Result, bail, ensure};
use kicad_ipc_client::{Client, Error as ClientError};
use kicad_ipc_proto as proto;
use proto::kiapi::common::{
    ApiStatusCode,
    types::{
        DocumentSpecifier, DocumentType, KiCadVersion, RuleSeverity, document_specifier::Identifier,
    },
};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};
use tracing::info;

use crate::{Config, document_path::resolve_path};

mod items;
mod jobs;
mod library;

pub(crate) use items::{ItemUpdate, items_json};
pub(crate) use jobs::{
    ExportOutputs, ExportTargetKind, ensure_job_succeeded, validate_export_target,
};
pub(crate) use library::{LibrarySearchRequest, parse_library_id};

/// KiCad document kind for `open_document`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub(crate) enum DocumentKind {
    /// Schematic document (`.kicad_sch`).
    Schematic,
    /// PCB layout document (`.kicad_pcb`).
    Pcb,
}

impl DocumentKind {
    fn from_extension(ext: &str) -> Option<Self> {
        if ext.eq_ignore_ascii_case("kicad_sch") {
            Some(Self::Schematic)
        } else if ext.eq_ignore_ascii_case("kicad_pcb") {
            Some(Self::Pcb)
        } else {
            None
        }
    }

    const fn as_doc_type_and_ext(self) -> (DocumentType, &'static str) {
        match self {
            Self::Schematic => (DocumentType::DoctypeSchematic, "kicad_sch"),
            Self::Pcb => (DocumentType::DoctypePcb, "kicad_pcb"),
        }
    }
}

/// Stateful KiCad session backing [`crate::KicadMcpServer`].
///
/// Every IPC call is serialized by the server's mutex around [`Session`].
/// Connection to KiCad is lazy so discovery tools (`api_messages`,
/// `api_schema`) work without a running KiCad process.
pub struct Session {
    config: Config,
    client: Option<Client>,
    libraries_loaded: bool,
    documents: BTreeMap<String, DocumentSpecifier>,
    next_handle: usize,
}

impl Session {
    /// Reports whether headless libraries are loaded in this session, or
    /// `None` in attach mode where the GUI manages libraries independently.
    pub(crate) fn libraries_loaded(&self) -> Option<bool> {
        self.config.headless.then_some(self.libraries_loaded)
    }

    /// Constructs a new session from validated [`Config`].
    pub fn new(config: Config) -> Result<Self> {
        ensure!(
            (1..=i32::MAX as u64).contains(&config.timeout_ms),
            "timeout_ms must be within 1..={}",
            i32::MAX
        );
        ensure!(
            !(config.headless && config.socket.is_some()),
            "headless mode cannot be combined with an explicit socket"
        );
        ensure!(
            !config.allow_raw || config.allow_writes,
            "allow_raw requires allow_writes"
        );
        Ok(Self {
            config,
            client: None,
            libraries_loaded: false,
            documents: BTreeMap::new(),
            next_handle: 1,
        })
    }

    /// Returns the active server configuration.
    pub fn config(&self) -> &Config {
        &self.config
    }

    /// Connects to KiCad lazily (launching a private headless server or
    /// attaching to an existing GUI socket) and verifies a supported KiCad
    /// version.
    pub(crate) fn client(&mut self) -> Result<&mut Client> {
        if let Some(detail) = self.client.as_mut().and_then(Client::headless_exit_status) {
            let had_docs = !self.documents.is_empty();
            self.reset_headless_session();
            if had_docs {
                bail!(
                    "headless kicad-cli api-server stopped ({detail}); open document handles were cleared — call open_document to start a new session"
                );
            }
        }
        if let Some(client) = self.client.as_mut() {
            return Ok(client);
        }
        let timeout = Duration::from_millis(self.config.timeout_ms);
        let name = format!("kicad-mcp-{}", std::process::id());
        let mut client = if self.config.headless {
            Client::launch(self.config.kicad_cli.as_deref(), &name, timeout)?
        } else {
            Client::attach(self.config.socket.as_deref(), &name, timeout)?
        };
        let version = client.version()?;
        ensure_supported_version(&version)?;
        info!(
            version = %version.full_version,
            headless = self.config.headless,
            "connected to KiCad IPC server"
        );
        Ok(self.client.insert(client))
    }

    /// Resets cached headless client state and invalidates open handles when
    /// a private `kicad-cli api-server` crashes or becomes unreachable so the
    /// next call can launch a fresh server instead of failing permanently.
    pub(crate) fn recover_headless_after_error(&mut self, result: Result<Value>) -> Result<Value> {
        let Err(err) = result else {
            return result;
        };
        if !self.config.headless || (self.client.is_none() && self.documents.is_empty()) {
            return Err(err);
        }
        let exited = self.client.as_mut().and_then(Client::headless_exit_status);
        let connect_lost = matches!(
            err.downcast_ref::<ClientError>(),
            Some(ClientError::Connect(_))
        );
        if exited.is_none() && !connect_lost {
            return Err(err);
        }
        let had_docs = !self.documents.is_empty();
        self.reset_headless_session();
        let detail = exited
            .map(|status| format!(" ({status})"))
            .unwrap_or_default();
        let guidance = if had_docs {
            "open document handles were cleared — call open_document to resume in a fresh session"
        } else {
            "the headless session was reset — retry the command to start a fresh server"
        };
        Err(err).context(format!(
            "headless kicad-cli api-server was lost{detail}; {guidance}"
        ))
    }

    fn reset_headless_session(&mut self) {
        self.client = None;
        self.documents.clear();
        self.libraries_loaded = false;
    }

    /// Connects, pings KiCad, enforces a supported KiCad version, and reports
    /// version, protocol commit, permissions, and active document count.
    pub(crate) fn status(&mut self) -> Result<Value> {
        let version = {
            let client = self.client()?;
            client.ping()?;
            client.version()?
        };
        let open_handles = self.documents.len();
        Ok(json!({
            "server_version": format!(
                "{}.{}.{} ({})",
                version.major, version.minor, version.patch, version.full_version
            ),
            "proto_commit": proto::PROTO_COMMIT,
            "mode": if self.config.headless { "headless" } else { "attach" },
            "writes_enabled": self.config.allow_writes,
            "raw_enabled": self.config.allow_raw,
            "open_handles": open_handles,
            "libraries_loaded": self.libraries_loaded(),
        }))
    }

    /// Invokes a verified catalogued IPC command using strict protobuf JSON.
    /// Requires both `--allow-writes` and `--allow-raw`.
    pub(crate) fn raw_ipc(
        &mut self,
        request_type: &str,
        payload: Value,
        response_type: &str,
    ) -> Result<Value> {
        self.raw_gate()?;
        let command = proto::decode_command_request(request_type, payload, response_type)?;
        let reply = self.client()?.request_dynamic(&command)?;
        Ok(proto::encode_dynamic_json(&reply)?)
    }

    /// Opens an existing schematic/PCB document or creates a new one in memory.
    ///
    /// Infers `kind` from the `.kicad_sch` or `.kicad_pcb` extension when
    /// omitted. Creation requires `--allow-writes` and refuses to overwrite an
    /// existing file on disk.
    pub(crate) fn open_document(
        &mut self,
        path: &str,
        kind: Option<DocumentKind>,
        create: bool,
    ) -> Result<Value> {
        if create {
            self.write_gate()?;
        }
        let resolved = resolve_path(path, None)?;
        let ext = resolved.extension().and_then(|e| e.to_str()).unwrap_or("");
        let resolved_kind = match kind {
            Some(explicit) => explicit,
            None => DocumentKind::from_extension(ext).with_context(|| {
                format!(
                    "cannot infer document kind from `{}`; expected `.kicad_sch` or `.kicad_pcb`",
                    resolved.display()
                )
            })?,
        };
        let (doc_type, expected_ext) = resolved_kind.as_doc_type_and_ext();
        ensure!(
            ext.eq_ignore_ascii_case(expected_ext),
            "expected a `.{expected_ext}` file, got `{}`",
            resolved.display()
        );
        let filename = resolved
            .to_str()
            .context("KiCad requires a valid UTF-8 file path")?;

        let was_empty = self.documents.is_empty();
        let mut doc = if create {
            ensure!(
                !resolved.try_exists()?,
                "refusing to overwrite existing file `{filename}`"
            );
            let client = self.client()?;
            if let Some(parent) = resolved.parent() {
                fs::create_dir_all(parent)?;
            }
            client.create_document(filename, doc_type)?
        } else {
            ensure!(resolved.is_file(), "file does not exist: `{filename}`");
            self.client()?.open_document(filename, doc_type)?
        };
        strip_sheet_path(&mut doc);
        if was_empty {
            // A newly opened project may declare project-local library tables.
            self.libraries_loaded = false;
        }
        self.remember(doc)
    }

    /// Lists open schematic and PCB documents and assigns stable handles.
    pub(crate) fn list_documents(&mut self) -> Result<Value> {
        let mut results = Vec::new();
        for kind in [DocumentType::DoctypeSchematic, DocumentType::DoctypePcb] {
            let specs = match self.client()?.open_documents(kind) {
                Ok(docs) => docs,
                // In GUI attach mode, KiCad returns AS_UNHANDLED for editor
                // frames that are not currently open (e.g. PCB open without a
                // schematic frame).
                Err(ClientError::Api {
                    code: ApiStatusCode::AsUnhandled,
                    ..
                }) => continue,
                Err(err) => return Err(err.into()),
            };
            for mut doc in specs {
                strip_sheet_path(&mut doc);
                results.push(self.remember(doc)?);
            }
        }
        Ok(Value::Array(results))
    }

    /// Saves the document identified by `handle` to disk.
    pub(crate) fn save_document(&mut self, handle: &str) -> Result<Value> {
        self.write_gate()?;
        let doc = self.document(handle)?;
        self.client()?.save_document(&doc)?;
        Ok(json!({ "saved": true, "handle": handle }))
    }

    /// Reverts the document identified by `handle` to its last saved state on
    /// disk.
    pub(crate) fn revert_document(&mut self, handle: &str) -> Result<Value> {
        self.write_gate()?;
        let doc = self.document(handle)?;
        self.client()?.revert_document(&doc)?;
        Ok(json!({ "reverted": true, "handle": handle }))
    }

    /// Closes an open document and releases its session handle (plus any
    /// sheet-scoped handles for the same document) without shifting other
    /// active handles. Passing a sheet-view handle created by
    /// `sch_select_sheet` only releases that view handle and leaves the
    /// underlying schematic open. Closing a real document requires
    /// `--allow-writes` when attached to a GUI.
    pub(crate) fn close_document(&mut self, handle: &str) -> Result<Value> {
        let doc = self.document(handle)?;
        if is_sheet_view(&doc) {
            let parent_handle = self.root_handle_for(&doc);
            self.documents.remove(handle);
            let mut out = json!({
                "closed": true,
                "document_closed": false,
                "sheet_view_only": true,
                "handle": handle,
            });
            if let (Some(parent), Some(obj)) = (parent_handle, out.as_object_mut()) {
                obj.insert("parent_handle".into(), Value::String(parent));
            }
            return Ok(out);
        }
        if !self.config.headless {
            self.write_gate()?;
        }
        let mut root_doc = doc;
        strip_sheet_path(&mut root_doc);
        self.client()?.close_document(&root_doc)?;
        let closed_key = normalize_document_key(&root_doc);
        let mut released_sheet_handles = Vec::new();
        self.documents.retain(|existing_handle, existing| {
            let mut normalized = normalize_document_key(existing);
            strip_sheet_path(&mut normalized);
            let same_doc = normalized == closed_key;
            if same_doc && existing_handle != handle {
                released_sheet_handles.push(existing_handle.clone());
            }
            !same_doc
        });
        if self.documents.is_empty() {
            self.libraries_loaded = false;
        }
        let mut out = json!({
            "closed": true,
            "document_closed": true,
            "handle": handle,
        });
        if !released_sheet_handles.is_empty()
            && let Some(obj) = out.as_object_mut()
        {
            obj.insert(
                "released_sheet_handles".into(),
                json!(released_sheet_handles),
            );
        }
        Ok(out)
    }

    /// Finds the active root (unscoped) handle sharing the underlying document
    /// with `doc`, if one is registered.
    pub(crate) fn root_handle_for(&self, doc: &DocumentSpecifier) -> Option<String> {
        let mut root = doc.clone();
        strip_sheet_path(&mut root);
        let root_key = normalize_document_key(&root);
        self.documents
            .iter()
            .find(|(_, spec)| normalize_document_key(spec) == root_key)
            .map(|(h, _)| h.clone())
    }

    /// Enforces `--allow-writes` (fail-closed).
    pub(crate) fn write_gate(&self) -> Result<()> {
        ensure!(
            self.config.allow_writes,
            "writes disabled: restart kicad-mcp with --allow-writes for trusted agents"
        );
        Ok(())
    }

    /// Enforces `--allow-raw` (which requires `--allow-writes`, enforced by
    /// [`Session::new`]).
    pub(crate) fn raw_gate(&self) -> Result<()> {
        ensure!(
            self.config.allow_raw,
            "raw IPC disabled: restart kicad-mcp with both --allow-writes and --allow-raw"
        );
        Ok(())
    }

    /// Looks up an active [`DocumentSpecifier`] by its string handle.
    pub(crate) fn document(&self, handle: &str) -> Result<DocumentSpecifier> {
        self.documents.get(handle).cloned().with_context(|| {
            format!(
                "unknown document handle `{handle}`; call open_document or list_documents first"
            )
        })
    }

    /// Looks up a document handle and verifies its [`DocumentType`].
    pub(crate) fn require_document(
        &self,
        handle: &str,
        kind: DocumentType,
    ) -> Result<DocumentSpecifier> {
        let doc = self.document(handle)?;
        ensure!(
            doc.r#type() == kind,
            "expected a {} handle, got {}",
            kind.as_str_name(),
            doc.r#type().as_str_name()
        );
        Ok(doc)
    }

    /// Registers `doc` (deduplicating canonical project paths) and returns its
    /// stable session handle + protobuf JSON metadata.
    pub(crate) fn remember(&mut self, doc: DocumentSpecifier) -> Result<Value> {
        let encoded = proto::encode_typed_json(&doc)?;
        let key = normalize_document_key(&doc);
        let handle = match self
            .documents
            .iter()
            .find(|(_, spec)| normalize_document_key(spec) == key)
        {
            Some((existing, _)) => existing.clone(),
            None => {
                let handle = self.next_handle.to_string();
                self.next_handle = self.next_handle.saturating_add(1);
                self.documents.insert(handle.clone(), doc);
                handle
            }
        };
        Ok(json!({ "handle": handle, "document": encoded }))
    }

    /// Resolves a path relative to the document's project directory, falling
    /// back to the server's working directory when the project has no path.
    pub(crate) fn resolve_doc_path(&self, doc: &DocumentSpecifier, raw: &str) -> Result<PathBuf> {
        resolve_path(raw, doc_project_dir(doc).as_deref())
    }

    /// Queries whether `doc` has unsaved modifications, returning `Ok(None)`
    /// when KiCad reports `DMS_UNKNOWN`.
    pub(crate) fn document_modified_state(
        &mut self,
        doc: &DocumentSpecifier,
    ) -> Result<Option<bool>> {
        Ok(self.client()?.is_document_modified(doc)?)
    }

    /// Computes the on-disk `.kicad_sch` or `.kicad_pcb` file path for `doc`.
    pub(crate) fn doc_file_path(&self, doc: &DocumentSpecifier) -> Result<PathBuf> {
        let base =
            doc_project_dir(doc).context("document has no associated project directory on disk")?;
        let project_name = doc
            .project
            .as_ref()
            .map(|p| p.name.as_str())
            .filter(|n| !n.is_empty())
            .context("document has no project name")?;
        match doc.r#type() {
            DocumentType::DoctypeSchematic => Ok(base.join(format!("{project_name}.kicad_sch"))),
            DocumentType::DoctypePcb => {
                let filename = match &doc.identifier {
                    Some(Identifier::BoardFilename(name)) if !name.is_empty() => name.clone(),
                    _ => format!("{project_name}.kicad_pcb"),
                };
                Ok(base.join(filename))
            }
            other => bail!(
                "unsupported document type for file path: {}",
                other.as_str_name()
            ),
        }
    }
}

fn doc_project_dir(doc: &DocumentSpecifier) -> Option<PathBuf> {
    let raw = doc.project.as_ref()?.path.as_str();
    if raw.is_empty() {
        return None;
    }
    let path = Path::new(raw);
    dunce::canonicalize(path)
        .ok()
        .or_else(|| Some(path.to_owned()))
}

fn is_sheet_view(doc: &DocumentSpecifier) -> bool {
    doc.r#type() == DocumentType::DoctypeSchematic
        && matches!(doc.identifier, Some(Identifier::SheetPath(_)))
}

fn strip_sheet_path(doc: &mut DocumentSpecifier) {
    if is_sheet_view(doc) {
        doc.identifier = None;
    }
}

fn normalize_document_key(doc: &DocumentSpecifier) -> DocumentSpecifier {
    let mut key = doc.clone();
    if let Some(project) = key.project.as_mut()
        && !project.path.is_empty()
        && let Ok(canonical) = dunce::canonicalize(&project.path)
    {
        project.path = canonical.to_string_lossy().into_owned();
    }
    if matches!(&key.identifier, Some(Identifier::BoardFilename(name)) if name.is_empty()) {
        key.identifier = None;
    }
    key
}

fn ensure_supported_version(version: &KiCadVersion) -> Result<()> {
    ensure!(
        version.major >= 11,
        "KiCad {} is unsupported. Use KiCad 11+ (including 11.0 release candidates).",
        version.full_version
    );
    Ok(())
}

pub(crate) fn rule_severity_str(severity: RuleSeverity) -> &'static str {
    match severity {
        RuleSeverity::RsError => "error",
        RuleSeverity::RsWarning => "warning",
        RuleSeverity::RsExclusion => "exclusion",
        RuleSeverity::RsIgnore => "ignore",
        RuleSeverity::RsInfo => "info",
        RuleSeverity::RsAction => "action",
        RuleSeverity::RsDebug => "debug",
        RuleSeverity::RsUnknown | RuleSeverity::RsUndefined => "unknown",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_new_rejects_invalid_config_combinations() {
        assert!(
            Session::new(Config {
                timeout_ms: 0,
                ..Default::default()
            })
            .is_err()
        );
        assert!(
            Session::new(Config {
                timeout_ms: i32::MAX as u64 + 1,
                ..Default::default()
            })
            .is_err()
        );
        assert!(
            Session::new(Config {
                headless: true,
                socket: Some("ipc:///tmp/kicad/api.sock".into()),
                ..Default::default()
            })
            .is_err()
        );
        assert!(
            Session::new(Config {
                allow_raw: true,
                allow_writes: false,
                ..Default::default()
            })
            .is_err()
        );
    }

    #[test]
    fn supported_version_requires_kicad_11_including_rc() {
        let rc = KiCadVersion {
            major: 11,
            minor: 0,
            patch: 0,
            full_version: "11.0.0-rc1".into(),
        };
        assert!(ensure_supported_version(&rc).is_ok());

        let stable = KiCadVersion {
            major: 11,
            minor: 0,
            patch: 0,
            full_version: "11.0.0".into(),
        };
        assert!(ensure_supported_version(&stable).is_ok());

        for unsupported in [
            KiCadVersion {
                major: 10,
                minor: 99,
                patch: 0,
                full_version: "10.99.0".into(),
            },
            KiCadVersion {
                major: 10,
                minor: 0,
                patch: 0,
                full_version: "10.0.0".into(),
            },
        ] {
            let err = ensure_supported_version(&unsupported)
                .expect_err("pre-11 KiCad versions must be rejected");
            assert!(err.to_string().contains("KiCad 11+"), "got: {err}");
        }
    }

    #[test]
    fn write_and_raw_gates_fail_closed_by_default() {
        let mut session = Session::new(Config::default()).expect("create session");

        assert!(session.write_gate().is_err());
        assert!(session.raw_gate().is_err());
        assert!(
            session
                .open_document("new.kicad_sch", Some(DocumentKind::Schematic), true)
                .is_err()
        );
        assert!(session.revert_document("1").is_err());
        assert!(
            session
                .raw_ipc(
                    "kiapi.common.commands.Ping",
                    json!({}),
                    "google.protobuf.Empty"
                )
                .is_err()
        );
    }

    #[test]
    fn open_document_rejects_bad_kind_extension_missing_and_overwrite() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut session = Session::new(Config {
            allow_writes: true,
            ..Default::default()
        })
        .expect("create session");

        assert!(session.open_document("x.txt", None, false).is_err());
        assert!(
            session
                .open_document("x.kicad_pcb", Some(DocumentKind::Schematic), false)
                .is_err()
        );
        let missing = dir.path().join("missing.kicad_sch");
        let err = session
            .open_document(missing.to_str().expect("UTF-8 path"), None, false)
            .unwrap_err();
        assert!(err.to_string().contains("file does not exist"));

        let existing = dir.path().join("existing.kicad_sch");
        fs::write(&existing, "(kicad_sch)").expect("write fixture");
        let err = session
            .open_document(
                existing.to_str().expect("UTF-8 path"),
                Some(DocumentKind::Schematic),
                true,
            )
            .unwrap_err();
        assert!(err.to_string().contains("overwrite"));

        let ghost_parent = dir
            .path()
            .join("ghost")
            .join("..")
            .join("existing.kicad_sch");
        let ghost_err = session
            .open_document(
                ghost_parent.to_str().expect("UTF-8 path"),
                Some(DocumentKind::Schematic),
                true,
            )
            .unwrap_err();
        assert!(ghost_err.to_string().contains("overwrite"));
        assert!(
            !dir.path().join("ghost").exists(),
            "rejected create via non-existent parent must not create stray directory"
        );
        assert_eq!(
            fs::read_to_string(&existing).expect("read fixture"),
            "(kicad_sch)"
        );
    }

    #[test]
    fn remember_deduplicates_handles_across_canonical_paths() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut session = Session::new(Config::default()).expect("create session");
        let base = dir.path().to_string_lossy().into_owned();

        let doc_a = DocumentSpecifier {
            r#type: DocumentType::DoctypePcb as i32,
            identifier: Some(Identifier::BoardFilename("main.kicad_pcb".into())),
            project: Some(proto::kiapi::common::types::ProjectSpecifier {
                name: "demo".into(),
                path: base.clone(),
            }),
        };
        let doc_b = DocumentSpecifier {
            r#type: DocumentType::DoctypePcb as i32,
            identifier: Some(Identifier::BoardFilename("main.kicad_pcb".into())),
            project: Some(proto::kiapi::common::types::ProjectSpecifier {
                name: "demo".into(),
                path: format!("{base}/"),
            }),
        };

        let h1 = session.remember(doc_a).expect("remember a")["handle"]
            .as_str()
            .expect("handle string")
            .to_owned();
        let h2 = session.remember(doc_b).expect("remember b")["handle"]
            .as_str()
            .expect("handle string")
            .to_owned();
        assert_eq!(h1, h2);
    }

    #[test]
    fn handle_lookup_rejects_non_canonical_and_closed_handles_without_shifting_others() {
        let mut session = Session::new(Config::default()).expect("create session");
        let sch = DocumentSpecifier {
            r#type: DocumentType::DoctypeSchematic as i32,
            ..Default::default()
        };
        let pcb = DocumentSpecifier {
            r#type: DocumentType::DoctypePcb as i32,
            ..Default::default()
        };
        let h1 = session.remember(sch).expect("remember sch")["handle"]
            .as_str()
            .expect("h1")
            .to_owned();
        let h2 = session.remember(pcb).expect("remember pcb")["handle"]
            .as_str()
            .expect("h2")
            .to_owned();
        assert_eq!(h1, "1");
        assert_eq!(h2, "2");

        // Non-canonical numeric spellings and out-of-range handles fail closed.
        for invalid in ["0", "01", "+1", " 1", "3", ""] {
            assert!(
                session.document(invalid).is_err(),
                "handle `{invalid}` should be rejected"
            );
        }

        // Removing handle "1" (as close_document does) leaves handle "2"
        // intact.
        session.documents.remove("1");
        assert!(session.document("1").is_err());
        assert_eq!(
            session
                .document("2")
                .expect("handle 2 stays valid")
                .r#type(),
            DocumentType::DoctypePcb
        );
    }

    #[test]
    fn headless_connect_error_clears_stale_handles_while_api_and_attach_errors_preserve_them() {
        let doc = DocumentSpecifier {
            r#type: DocumentType::DoctypePcb as i32,
            ..Default::default()
        };

        // Headless mode resets handles and library state on Connect failure.
        let mut headless = Session::new(Config {
            headless: true,
            ..Default::default()
        })
        .expect("headless session");
        headless.remember(doc.clone()).expect("remember doc");
        headless.libraries_loaded = true;

        // Application-level API errors keep handles intact.
        let api_err = headless
            .recover_headless_after_error(Err(ClientError::Api {
                code: ApiStatusCode::AsBusy,
                message: "busy".into(),
            }
            .into()))
            .expect_err("API error propagated");
        assert!(api_err.to_string().contains("busy"));
        assert!(headless.document("1").is_ok());
        assert!(headless.libraries_loaded);

        // Transport Connect error in headless mode invalidates handles and
        // surfaces recovery guidance.
        let dir = tempfile::tempdir().expect("tempdir");
        let missing_sock = format!("ipc://{}", dir.path().join("dead.sock").display());
        let connect_err = || {
            let err = Client::connect(&missing_sock, "test", "", Duration::from_millis(50))
                .expect_err("nonexistent endpoint must fail with Connect");
            assert!(matches!(err, ClientError::Connect(_)));
            err
        };
        let lost_err = headless
            .recover_headless_after_error(Err(connect_err().into()))
            .expect_err("connect loss propagated");
        assert!(lost_err.to_string().contains("open_document"));
        assert!(headless.document("1").is_err());
        assert!(!headless.libraries_loaded);

        // Wrapped Connect errors (e.g. from multi-step writes adding context)
        // still trigger headless session recovery.
        headless.remember(doc.clone()).expect("remember doc again");
        let wrapped_err = anyhow::Error::from(connect_err()).context("zone created, refill failed");
        let recovered = headless
            .recover_headless_after_error(Err(wrapped_err))
            .expect_err("wrapped connect loss propagated");
        assert!(recovered.to_string().contains("open_document"));
        assert!(headless.document("2").is_err());

        // An uninitialized headless session with no open documents does not
        // misreport cleared handles on Connect errors.
        let uninit_err = headless
            .recover_headless_after_error(Err(connect_err().into()))
            .expect_err("connect error propagated");
        assert!(!uninit_err.to_string().contains("open_document"));

        // Attach mode never drops handles automatically on Connect errors.
        let mut attach = Session::new(Config::default()).expect("attach session");
        attach.remember(doc).expect("remember doc");
        let _ = attach
            .recover_headless_after_error(Err(connect_err().into()))
            .expect_err("attach connect error");
        assert!(attach.document("1").is_ok());
    }

    #[test]
    fn libraries_loaded_reports_none_in_attach_mode_and_state_in_headless_mode() {
        let mut attach = Session::new(Config::default()).expect("attach session");
        assert_eq!(attach.libraries_loaded(), None);
        attach.libraries_loaded = true;
        assert_eq!(attach.libraries_loaded(), None);

        let mut headless = Session::new(Config {
            headless: true,
            ..Default::default()
        })
        .expect("headless session");
        assert_eq!(headless.libraries_loaded(), Some(false));
        headless.libraries_loaded = true;
        assert_eq!(headless.libraries_loaded(), Some(true));
    }

    #[test]
    fn close_document_on_sheet_view_releases_only_the_view_and_keeps_parent_open() {
        let mut session = Session::new(Config::default()).expect("read-only attach session");
        let project = proto::kiapi::common::types::ProjectSpecifier {
            name: "demo".into(),
            path: "/tmp/demo".into(),
        };
        let root_doc = DocumentSpecifier {
            r#type: DocumentType::DoctypeSchematic as i32,
            identifier: None,
            project: Some(project.clone()),
        };
        let sheet_doc = DocumentSpecifier {
            r#type: DocumentType::DoctypeSchematic as i32,
            identifier: Some(Identifier::SheetPath(
                proto::kiapi::common::types::SheetPath {
                    path: vec![proto::kiapi::common::types::Kiid {
                        value: "root-uuid".into(),
                    }],
                    path_human_readable: "/".into(),
                },
            )),
            project: Some(project),
        };

        let root_h = session.remember(root_doc).expect("remember root")["handle"]
            .as_str()
            .expect("root handle")
            .to_owned();
        let sheet_h = session.remember(sheet_doc).expect("remember sheet")["handle"]
            .as_str()
            .expect("sheet handle")
            .to_owned();
        assert_eq!(root_h, "1");
        assert_eq!(sheet_h, "2");

        let closed = session
            .close_document(&sheet_h)
            .expect("closing sheet view must not require KiCad IPC or --allow-writes");
        assert_eq!(
            closed,
            json!({
                "closed": true,
                "document_closed": false,
                "sheet_view_only": true,
                "handle": "2",
                "parent_handle": "1",
            })
        );
        assert!(session.document(&sheet_h).is_err());
        assert!(session.document(&root_h).is_ok());

        // Closing the root handle in read-only attach mode still fails closed
        // on the write gate.
        assert!(session.close_document(&root_h).is_err());
        assert!(session.document(&root_h).is_ok());
    }
}
