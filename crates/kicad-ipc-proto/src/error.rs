//! Error types returned by [`crate`] reflection and protobuf JSON codecs.

use thiserror::Error;

/// Errors produced when inspecting, validating, or converting KiCad protobuf
/// messages against the pinned schema.
///
/// This error type covers pure protocol and schema validation failures only. It
/// excludes IPC transport, subprocess lifecycle, and KiCad runtime API status
/// failures (owned by `kicad-ipc-client`). Loading the compile-time embedded
/// descriptor set and command catalog is verified by unit tests and is not
/// represented as a runtime error variant.
#[derive(Debug, Error)]
pub enum Error {
    /// The requested message type is not present in the pinned KiCad schema.
    #[error("unknown protobuf type: {name}")]
    UnknownMessage {
        /// Unrecognized protobuf full message name.
        name: String,
    },

    /// The requested message is not in the verified request-to-response command
    /// catalog and therefore cannot be dispatched dynamically.
    #[error("request type `{request}` is not in the verified command catalog")]
    UnverifiedCommand {
        /// Request type name absent from `command_mappings.json`.
        request: String,
    },

    /// The caller specified a response type that does not match the catalog
    /// entry for the request.
    #[error("wrong response type for `{request}`: expected `{expected}`, got `{actual}`")]
    ResponseTypeMismatch {
        /// Request type name being dispatched.
        request: String,
        /// Catalogued expected response type name.
        expected: String,
        /// Mismatched response type supplied by caller.
        actual: String,
    },

    /// A protobuf `Any` type URL did not contain a valid `prefix/full.name`
    /// suffix.
    #[error("invalid protobuf Any type URL: `{type_url}`")]
    InvalidTypeUrl {
        /// Malformed `Any.type_url` value.
        type_url: String,
    },

    /// Strict protobuf JSON parsing or serialization failed.
    #[error("protobuf JSON error: {0}")]
    Json(#[from] serde_json::Error),

    /// Binary protobuf decoding failed.
    #[error("protobuf decode error: {0}")]
    Decode(#[from] prost::DecodeError),

    /// Transcoding between a generated `prost::Message` and a `DynamicMessage`
    /// failed.
    #[error("protobuf transcode error: {0}")]
    Transcode(String),
}

/// Convenience result alias for protocol reflection and conversion operations.
pub type Result<T> = std::result::Result<T, Error>;
