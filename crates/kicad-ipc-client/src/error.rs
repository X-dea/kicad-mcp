//! Error types returned by [`crate::Client`] and [`crate::geometry`].

use std::io;

use kicad_ipc_proto as proto;
use proto::kiapi::common::{
    ApiStatusCode,
    commands::{ItemDeletionStatus, ItemStatusCode, ItemUpdateResult},
    tasks::TaskState,
    types::{ItemRequestStatus, library_command_status},
};
use thiserror::Error;

/// Errors produced when connecting to KiCad, exchanging IPC envelopes,
/// validating KiCad command responses, or transforming board/schematic
/// geometry.
///
/// Transport and response decoding failures deliberately warn callers that a
/// write may already have taken effect on the KiCad side, because
/// [`crate::Client`] never performs automatic retries.
///
/// This error type excludes pure schema and protobuf JSON reflection failures
/// (returned as [`proto::Error`]) as well as best-effort cleanup warnings
/// logged when a dropped [`crate::Client`] terminates its private headless
/// server.
#[derive(Debug, Error)]
pub enum Error {
    /// Client configuration error (such as an out-of-range timeout or
    /// non-UTF-8 temporary socket path).
    #[error("{0}")]
    Configuration(String),

    /// Spawning or waiting for a private headless `kicad-cli api-server`
    /// process failed.
    #[error("starting headless KiCad: {0}")]
    Startup(#[from] io::Error),

    /// Caller supplied an invalid argument (e.g. non-finite coordinate, bad
    /// library identifier, or unsupported angle).
    #[error("{0}")]
    InvalidArgument(String),

    /// Establishing the NNG socket or dialing the IPC endpoint failed before
    /// any request was sent.
    #[error("KiCad connection failed: {0}")]
    Connect(nng::Error),

    /// Sending or receiving over NNG failed after submission began.
    #[error(
        "KiCad IPC transport failed: {0}. A write may have taken effect; inspect document state before retrying."
    )]
    Transport(nng::Error),

    /// KiCad returned a malformed envelope, missing payload, or unexpected
    /// `Any` type URL.
    #[error(
        "invalid KiCad response: {0}. If this was a write, inspect document state before retrying."
    )]
    Response(String),

    /// KiCad returned a non-OK [`ApiStatusCode`] in the response envelope.
    #[error("KiCad returned {code:?}: {message}")]
    Api {
        /// Status code reported by KiCad's API handler.
        code: ApiStatusCode,
        /// Diagnostic message returned by KiCad.
        message: String,
    },

    /// A library command returned a non-OK [`library_command_status::Code`].
    #[error("KiCad library command failed ({code:?}): {message}")]
    LibraryCommand {
        /// Library command status code reported by KiCad.
        code: library_command_status::Code,
        /// Diagnostic error detail if provided by KiCad.
        message: String,
    },

    /// An item-level command returned a non-OK [`ItemRequestStatus`].
    #[error("{operation} returned {status:?}")]
    ItemRequest {
        /// Name of the IPC operation that failed.
        operation: &'static str,
        /// Request-level status code returned by KiCad.
        status: ItemRequestStatus,
    },

    /// A per-item create, update, or flip operation returned a non-OK
    /// [`ItemStatusCode`].
    #[error("{operation} item #{index} failed ({code:?}): {message}")]
    ItemStatus {
        /// Name of the IPC operation that failed.
        operation: &'static str,
        /// Zero-based index of the failing item in the response batch.
        index: usize,
        /// Per-item status code reported by KiCad.
        code: ItemStatusCode,
        /// Diagnostic detail reported by KiCad.
        message: String,
    },

    /// A batch update returned incomplete or unsuccessful per-item results.
    /// KiCad can apply other entries. Inspect all affected items before
    /// retrying.
    #[error("UpdateItems returned an incomplete or failed batch ({expected} requested, {} reported). Inspect all affected items before retrying", results.len())]
    UpdateBatch {
        /// Request status. Even `IRS_OK` can accompany per-item failures.
        status: ItemRequestStatus,
        /// Number of items sent to KiCad.
        expected: usize,
        /// All returned statuses and payloads in reply order. Missing results
        /// leave the corresponding write outcomes unknown.
        results: Vec<ItemUpdateResult>,
    },

    /// Deleting a specific item returned a non-OK [`ItemDeletionStatus`].
    #[error("DeleteItems failed for item `{id}` with {status:?}")]
    ItemDeletion {
        /// UUID of the item that failed to delete, or `"<unknown>"`.
        id: String,
        /// Per-item deletion status reported by KiCad.
        status: ItemDeletionStatus,
    },

    /// An asynchronous KiCad task reached a non-completed terminal state
    /// (`TsFailed`, `TsCancelled`, or `TsUnknown`).
    #[error("KiCad {operation} task ended in {state:?}: {message}")]
    Task {
        /// Human-readable name of the asynchronous task (e.g. `"PCB DRC"`).
        operation: String,
        /// Terminal state reported by KiCad.
        state: TaskState,
        /// Diagnostic detail reported by KiCad (or a default reason when
        /// empty).
        message: String,
    },

    /// A polling wait (such as library loading or zone refill) exceeded its
    /// deadline.
    #[error("{0}")]
    Timeout(String),
}

/// Convenience result alias for [`crate::Client`] operations.
pub type Result<T> = std::result::Result<T, Error>;
