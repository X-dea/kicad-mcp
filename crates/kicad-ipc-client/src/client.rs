//! Sequential NNG `REQ0` IPC client for KiCad.
//!
//! Each request is submitted at most once: `ResendTime` is disabled (`None`) so
//! NNG never silently replays a timed-out or interrupted mutation, and any
//! transport or protocol error immediately drops the active socket before
//! returning.

use std::{env, fmt, path::Path, time::Duration};

use kicad_ipc_proto as proto;
use nng::{
    Protocol, Socket,
    options::{Options, RecvMaxSize, RecvTimeout, SendTimeout, protocol::reqrep::ResendTime},
};
use prost::{Message, Name};
use prost_reflect::{DynamicMessage, ReflectMessage};
use prost_types::Any;
use proto::{
    VerifiedCommand,
    kiapi::common::{
        ApiRequest, ApiRequestHeader, ApiResponse, ApiStatusCode,
        commands::{self, GetVersionResponse},
        types::KiCadVersion,
    },
};
use tracing::{debug, trace, warn};

use crate::{Error, Result, headless::Headless};

/// One sequential NNG `REQ0` session against a running KiCad GUI editor or a
/// private `kicad-cli api-server` subprocess.
///
/// Requests are never automatically retried. If a private headless server was
/// spawned via [`Client::launch`], it is terminated when the [`Client`] is
/// dropped.
pub struct Client {
    endpoint: String,
    name: String,
    token: String,
    timeout: Duration,
    socket: Option<Socket>,
    server: Option<Headless>,
}

impl fmt::Debug for Client {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Client")
            .field("endpoint", &self.endpoint)
            .field("name", &self.name)
            .field("token", &"[REDACTED]")
            .field("timeout", &self.timeout)
            .field("connected", &self.socket.is_some())
            .field("headless", &self.server.is_some())
            .finish()
    }
}

impl Client {
    /// Attaches to an existing KiCad editor using `KICAD_API_SOCKET` and
    /// `KICAD_API_TOKEN`, with an optional explicit `endpoint` override.
    pub fn attach(endpoint: Option<&str>, name: &str, timeout: Duration) -> Result<Self> {
        let endpoint = endpoint
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .or_else(|| env::var("KICAD_API_SOCKET").ok().filter(|s| !s.is_empty()))
            .unwrap_or_else(default_socket_url);
        let token = env::var("KICAD_API_TOKEN").unwrap_or_default();
        Self::connect(&endpoint, name, &token, timeout)
    }

    /// Connects to a running KiCad editor or `api-server` at `endpoint` using
    /// an optional instance `token`.
    ///
    /// Bare filesystem paths without a `scheme://` prefix are automatically
    /// normalized to `ipc://<path>`.
    pub fn connect(endpoint: &str, name: &str, token: &str, timeout: Duration) -> Result<Self> {
        validate_timeout(timeout)?;
        let endpoint = if endpoint.contains("://") {
            endpoint.to_owned()
        } else {
            format!("ipc://{endpoint}")
        };
        debug!(endpoint = %endpoint, client_name = %name, timeout_ms = timeout.as_millis(), "dialing KiCad IPC endpoint");
        let socket = dial(&endpoint, timeout)?;
        Ok(Self {
            endpoint,
            name: name.to_owned(),
            token: token.to_owned(),
            timeout,
            socket: Some(socket),
            server: None,
        })
    }

    /// Starts a private `kicad-cli api-server` subprocess and waits until it
    /// responds to `Ping`. The subprocess and its temporary socket directory
    /// are cleaned up automatically when the returned [`Client`] is dropped.
    /// On Windows the operating system also terminates the private server
    /// if the process owning the client exits abruptly.
    pub fn launch(cli: Option<&Path>, name: &str, timeout: Duration) -> Result<Self> {
        validate_timeout(timeout)?;
        let server = Headless::start(cli)?;
        server.connect(name, timeout)
    }

    /// Returns the currently configured send/receive timeout.
    pub fn timeout(&self) -> Duration {
        self.timeout
    }

    /// Reports whether this client owns a private headless
    /// `kicad-cli api-server` subprocess.
    pub fn is_headless(&self) -> bool {
        self.server.is_some()
    }

    /// Checks whether a private headless `kicad-cli api-server` owned by this
    /// client has already exited, returning a diagnostic description if so.
    ///
    /// Always returns `None` for clients attached to an external KiCad editor.
    pub fn headless_exit_status(&mut self) -> Option<String> {
        self.server.as_mut().and_then(Headless::exited_status)
    }

    /// Runs `operation` with a temporary send/receive timeout, always restoring
    /// the previous timeout before returning (even on error).
    pub fn with_timeout<T>(
        &mut self,
        timeout: Duration,
        operation: impl FnOnce(&mut Self) -> Result<T>,
    ) -> Result<T> {
        validate_timeout(timeout)?;
        let previous = self.timeout;
        self.apply_timeout(timeout)?;
        let result = operation(self);
        if let Err(restore_err) = self.apply_timeout(previous) {
            warn!(error = %restore_err, "failed to restore previous KiCad IPC socket timeout");
            self.timeout = previous;
        }
        result
    }

    /// Sends a strongly typed generated protobuf command and decodes the
    /// expected response message, verifying its `Any` type URL.
    pub fn request<Q, R>(&mut self, request: &Q) -> Result<R>
    where
        Q: Message + Name,
        R: Message + Name + Default,
    {
        let payload = Any {
            type_url: Q::type_url(),
            value: request.encode_to_vec(),
        };
        let expected = R::full_name();
        self.exchange(payload, &expected, |bytes| R::decode(bytes))
    }

    /// Sends a catalog-verified [`VerifiedCommand`] and decodes the response
    /// using its verified response descriptor, checking the returned `Any` type
    /// URL.
    ///
    /// Unverified request types and mismatched response types cannot be
    /// dispatched because [`VerifiedCommand`] validates them against
    /// [`proto::command_mappings`] before construction.
    pub fn request_dynamic(&mut self, command: &VerifiedCommand) -> Result<DynamicMessage> {
        let request = command.request();
        let response_descriptor = command.response_descriptor().clone();
        let payload = Any {
            type_url: format!("type.googleapis.com/{}", request.descriptor().full_name()),
            value: request.encode_to_vec(),
        };
        let expected = response_descriptor.full_name().to_owned();
        self.exchange(payload, &expected, |bytes| {
            DynamicMessage::decode(response_descriptor, bytes)
        })
    }

    /// Pings KiCad to verify the IPC connection is responsive.
    pub fn ping(&mut self) -> Result<()> {
        self.request(&commands::Ping {})
    }

    /// Queries the connected KiCad instance's version.
    pub fn version(&mut self) -> Result<KiCadVersion> {
        let reply: GetVersionResponse = self.request(&commands::GetVersion {})?;
        reply
            .version
            .ok_or_else(|| Error::Response("missing KiCad version in GetVersionResponse".into()))
    }

    pub(crate) fn with_server(mut self, server: Headless, timeout: Duration) -> Result<Self> {
        self.apply_timeout(timeout)?;
        self.server = Some(server);
        Ok(self)
    }

    fn apply_timeout(&mut self, timeout: Duration) -> Result<()> {
        if let Some(socket) = self.socket.as_ref()
            && let Err(err) = set_socket_timeouts(socket, timeout)
        {
            self.socket = None;
            return Err(Error::Connect(err));
        }
        self.timeout = timeout;
        Ok(())
    }

    fn exchange<T>(
        &mut self,
        message: Any,
        expected: &str,
        decode: impl FnOnce(&[u8]) -> std::result::Result<T, prost::DecodeError>,
    ) -> Result<T> {
        let socket = match self.socket.take() {
            Some(socket) => socket,
            None => dial(&self.endpoint, self.timeout)?,
        };
        // Ownership of `socket` stays local across send/recv/decode: any
        // transport or framing failure drops the socket and cancels REQ0 state.
        trace!(request_type = %message.type_url, expected_response = %expected, "sending KiCad IPC request");
        let request = ApiRequest {
            header: Some(ApiRequestHeader {
                client_name: self.name.clone(),
                kicad_token: self.token.clone(),
            }),
            message: Some(message),
        };
        socket
            .send(request.encode_to_vec().as_slice())
            .map_err(|(_, err)| Error::Transport(err))?;
        let frame = socket.recv().map_err(Error::Transport)?;
        let reply = ApiResponse::decode(frame.as_slice())
            .map_err(|err| Error::Response(err.to_string()))?;
        let status = reply
            .status
            .ok_or_else(|| Error::Response("missing status in ApiResponse".into()))?;
        if status.status() != ApiStatusCode::AsOk {
            // Framing succeeded and REQ0 is back in idle state; keep the socket
            // alive across application-level API status errors (such as
            // AS_BUSY).
            self.socket = Some(socket);
            return Err(Error::Api {
                code: status.status(),
                message: status.error_message,
            });
        }
        let result = reply
            .message
            .ok_or_else(|| Error::Response("missing Any payload in ApiResponse".into()))?;
        let actual_name = proto::parse_any_type_name(&result.type_url).ok();
        if actual_name != Some(expected) {
            return Err(Error::Response(format!(
                "expected `{expected}`, received `{}`",
                result.type_url
            )));
        }
        let decoded = decode(&result.value).map_err(|err| Error::Response(err.to_string()))?;
        self.socket = Some(socket);
        if self.token.is_empty()
            && let Some(header) = reply.header
            && !header.kicad_token.is_empty()
        {
            self.token = header.kicad_token;
        }
        Ok(decoded)
    }
}

fn default_socket_url() -> String {
    #[cfg(windows)]
    {
        format!(
            "ipc://{}",
            env::temp_dir().join("kicad").join("api.sock").display()
        )
    }
    #[cfg(not(windows))]
    {
        if let Some(home) = env::var_os("HOME") {
            let flatpak =
                Path::new(&home).join(".var/app/org.kicad.KiCad/cache/tmp/kicad/api.sock");
            if flatpak.exists() {
                return format!("ipc://{}", flatpak.display());
            }
        }
        "ipc:///tmp/kicad/api.sock".to_owned()
    }
}

fn validate_timeout(timeout: Duration) -> Result<()> {
    let millis = timeout.as_millis();
    if !(1..=i32::MAX as u128).contains(&millis) {
        return Err(Error::Configuration(format!(
            "IPC timeout must be within 1..={} ms",
            i32::MAX
        )));
    }
    Ok(())
}

fn dial(endpoint: &str, timeout: Duration) -> Result<Socket> {
    (|| {
        let socket = Socket::new(Protocol::Req0)?;
        socket.set_opt::<ResendTime>(None)?;
        set_socket_timeouts(&socket, timeout)?;
        // Filled PCB copper zones can produce multi-megabyte GetItems replies.
        socket.set_opt::<RecvMaxSize>(0)?;
        socket.dial(endpoint)?;
        Ok(socket)
    })()
    .map_err(Error::Connect)
}

fn set_socket_timeouts(socket: &Socket, timeout: Duration) -> nng::Result<()> {
    socket.set_opt::<SendTimeout>(Some(timeout))?;
    socket.set_opt::<RecvTimeout>(Some(timeout))
}
