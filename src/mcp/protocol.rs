//! Shared MCP client protocol layer for P1–P3.
//!
//! This module defines the wire contract used by the stdio and Streamable HTTP
//! transports ([`Transport`]), the JSON-RPC 2.0 envelope rules, the modern
//! (`2026-07-28`) and legacy (`2025-11-25`) lifecycle negotiation and fallback
//! policy, `tools/list` pagination and budgets, JSON Schema subset validation,
//! result normalization, deterministic provider aliases and known-secret
//! scrubbing.
//!
//! Transports only move bytes and enforce their own I/O, framing and security
//! rules. Lifecycle, negotiation, validation, budgets and normalization live
//! here.

mod alias;
mod jsonrpc;
mod lifecycle;
mod schema;
mod scrub;
mod tools;

#[cfg(test)]
mod tests;

pub use alias::{is_valid_alias, readable_alias, servers_overlap, tool_alias};
pub use jsonrpc::{
    RequestId, RpcError, RpcMessage, RpcNotification, RpcPayload, RpcRequest, RpcResponse,
    encode_notification, encode_request, is_recognized_modern_error, parse_message_str,
};
pub use lifecycle::{McpSession, SessionConfig};
pub use schema::validate_arguments;
pub use scrub::{Redactor, sanitize_line};
pub use tools::{ToolCatalog, ToolDef, ToolFilter};

use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::time::Instant;

/// Modern MCP protocol revision: per-request `_meta` metadata, no handshake.
pub const MODERN_VERSION: &str = "2026-07-28";
/// Legacy MCP protocol revision: `initialize` handshake with session state.
pub const LEGACY_VERSION: &str = "2025-11-25";
/// Client identity reported to servers.
pub const CLIENT_NAME: &str = "nexi";
/// Client version reported to servers.
pub const CLIENT_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Maximum decoded size of a single JSON-RPC frame (1 MiB).
pub const MAX_FRAME_BYTES: usize = 1024 * 1024;
/// Maximum aggregate bytes accepted for one operation, including SSE (4 MiB).
pub const MAX_OPERATION_BYTES: usize = 4 * 1024 * 1024;
/// Maximum JSON nesting depth for peer and outbound payloads.
pub const MAX_JSON_DEPTH: usize = 32;
/// Maximum pages followed during one `tools/list` enumeration.
pub const MAX_PAGES: usize = 64;
/// Maximum tools discovered from one server, before filtering.
pub const MAX_DISCOVERED_TOOLS: usize = 2048;
/// Maximum MCP tools retained in the catalog from one server.
pub const MAX_ADVERTISED_TOOLS: usize = 2048;
/// Maximum serialized size of a single tool descriptor (64 KiB).
pub const MAX_DESCRIPTOR_BYTES: usize = 64 * 1024;
/// Maximum serialized size of tool arguments (64 KiB).
pub const MAX_ARGUMENTS_BYTES: usize = 64 * 1024;
/// Maximum text returned from a single tool call (64 KiB).
pub const MAX_TOOL_TEXT_BYTES: usize = 64 * 1024;
/// Upper bound for the bounded stdio discovery probe (5 seconds).
pub const PROBE_MAX_MS: u64 = 5000;

/// Shared error type for the MCP client stack.
///
/// Every message is safe to display: transports, protocol and manager lever
/// this type to carry sanitized single-line English reasons without raw peer
/// snippets or secrets.
#[derive(Clone, Debug, PartialEq)]
pub enum McpError {
    /// Invalid local configuration or invalid call parameters.
    Config(String),
    /// Missing, blank or invalid referenced credential.
    Credential(String),
    /// Server requires authentication (HTTP 401).
    AuthRequired,
    /// Server refused access (HTTP 403).
    InsufficientPermission,
    /// Request refused by local URL, redirect or address policy.
    Refused(String),
    /// TLS certificate or handshake failure.
    Tls(String),
    /// Transport failure where the request was provably not sent.
    Transport(String),
    /// The request may have reached the peer; the outcome is unknown.
    UnknownOutcome(String),
    /// No response arrived before the absolute deadline.
    Timeout,
    /// Peer violated the JSON-RPC or MCP profile.
    ProtocolViolation(String),
    /// Server requested an interaction the client does not support.
    UnsupportedInteraction(String),
    /// No mutually supported protocol version.
    UnsupportedVersion(String),
    /// An operation exceeded a protocol budget.
    Budget(String),
    /// Server or transport is not available (closed, untrusted, no tools).
    Unavailable(String),
    /// Locally rejected tool arguments.
    InvalidArguments(String),
    /// Server returned a malformed or unusable tool result.
    InvalidResult(String),
    /// Fresh discovery no longer matches a previously frozen descriptor.
    Stale(String),
    /// Operation denied locally.
    Denied(String),
    /// Locally cancelled operation.
    Cancelled,
    /// JSON-RPC error response from the peer.
    Rpc(RpcError),
    /// A transport reported that the peer is not a modern server and the
    /// protocol layer may try exactly one legacy handshake when policy allows.
    LegacyEligible(String),
}

impl McpError {
    /// Short English label used in logs and UI health reasons.
    pub fn kind_label(&self) -> &'static str {
        match self {
            Self::Config(_) => "configuration",
            Self::Credential(_) => "credential",
            Self::AuthRequired => "authentication required",
            Self::InsufficientPermission => "insufficient permission",
            Self::Refused(_) => "refused",
            Self::Tls(_) => "tls",
            Self::Transport(_) => "transport",
            Self::UnknownOutcome(_) => "unknown outcome",
            Self::Timeout => "timeout",
            Self::ProtocolViolation(_) => "protocol violation",
            Self::UnsupportedInteraction(_) => "unsupported interaction",
            Self::UnsupportedVersion(_) => "unsupported version",
            Self::Budget(_) => "budget exceeded",
            Self::Unavailable(_) => "unavailable",
            Self::InvalidArguments(_) => "invalid arguments",
            Self::InvalidResult(_) => "invalid result",
            Self::Stale(_) => "stale",
            Self::Denied(_) => "denied",
            Self::Cancelled => "cancelled",
            Self::Rpc(_) => "rpc error",
            Self::LegacyEligible(_) => "legacy candidate",
        }
    }

    /// Returns the human-readable detail message when this variant carries one.
    pub fn detail(&self) -> String {
        match self {
            Self::Config(m)
            | Self::Credential(m)
            | Self::Refused(m)
            | Self::Tls(m)
            | Self::Transport(m)
            | Self::UnknownOutcome(m)
            | Self::ProtocolViolation(m)
            | Self::UnsupportedInteraction(m)
            | Self::UnsupportedVersion(m)
            | Self::Budget(m)
            | Self::Unavailable(m)
            | Self::InvalidArguments(m)
            | Self::InvalidResult(m)
            | Self::Stale(m)
            | Self::Denied(m)
            | Self::LegacyEligible(m) => m.clone(),
            Self::AuthRequired => "authentication required".into(),
            Self::InsufficientPermission => "insufficient permission".into(),
            Self::Timeout => "timed out".into(),
            Self::Cancelled => "cancelled".into(),
            Self::Rpc(err) => format!("JSON-RPC error {}: {}", err.code, err.message),
        }
    }
}

impl fmt::Display for McpError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.detail())
    }
}

impl std::error::Error for McpError {}

/// Configured protocol preference from `mcp.toml`.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum ProtocolPreference {
    /// Probe modern first, fall back to one legacy handshake when allowed.
    #[default]
    Auto,
    /// Require `2026-07-28`; never downgrade.
    Modern,
    /// Require `2025-11-25`; never probe modern.
    Legacy,
}

impl ProtocolPreference {
    /// Parses `"auto"`, `"2026-07-28"` or `"2025-11-25"`.
    pub fn parse(text: &str) -> Result<Self, McpError> {
        match text {
            "auto" => Ok(Self::Auto),
            MODERN_VERSION => Ok(Self::Modern),
            LEGACY_VERSION => Ok(Self::Legacy),
            _ => Err(McpError::Config(
                "protocol must be auto, 2026-07-28 or 2025-11-25".into(),
            )),
        }
    }

    /// Pinned mode, or `None` for [`ProtocolPreference::Auto`].
    pub const fn pinned(self) -> Option<ProtocolMode> {
        match self {
            Self::Auto => None,
            Self::Modern => Some(ProtocolMode::Modern),
            Self::Legacy => Some(ProtocolMode::Legacy),
        }
    }
}

/// Negotiated protocol era for a session.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ProtocolMode {
    /// Modern per-request metadata (`2026-07-28`).
    Modern,
    /// Legacy initialize handshake (`2025-11-25`).
    Legacy,
}

impl ProtocolMode {
    /// Protocol revision string sent on the wire.
    pub const fn version(self) -> &'static str {
        match self {
            Self::Modern => MODERN_VERSION,
            Self::Legacy => LEGACY_VERSION,
        }
    }
}

/// Transport family, used for transport-specific fallback rules.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TransportKind {
    /// Newline-delimited JSON over child stdio pipes.
    Stdio,
    /// Streamable HTTP POST with JSON or SSE responses.
    Http,
}

/// Object-safe boxed future type used by the transport trait.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Metadata the transport needs to route one request.
#[derive(Clone, Debug)]
pub struct RouteMeta {
    /// Negotiated era for this request.
    pub mode: ProtocolMode,
    /// Prepared `Mcp-Name` header value (already sentinel-encoded), when the
    /// method carries a target name and the transport is HTTP.
    pub mcp_name_header: Option<String>,
    /// Prepared `Mcp-Param-*` headers from `x-mcp-header` annotations. Names
    /// are full header names and values are already sentinel-encoded.
    pub param_headers: Vec<(String, String)>,
}

impl RouteMeta {
    /// Route metadata with no headers for `mode`.
    pub fn plain(mode: ProtocolMode) -> Self {
        Self {
            mode,
            mcp_name_header: None,
            param_headers: Vec::new(),
        }
    }
}

/// One JSON-RPC request handed to a transport.
#[derive(Clone, Debug)]
pub struct WireRequest {
    /// Unique request identifier; transports must echo it verbatim.
    pub id: RequestId,
    /// JSON-RPC method name.
    pub method: String,
    /// Complete params object (including modern `_meta` when applicable).
    pub params: Option<serde_json::Value>,
    /// Routing metadata for the transport.
    pub route: RouteMeta,
    /// Absolute deadline for the whole request/response exchange.
    pub deadline: Instant,
}

/// One JSON-RPC notification handed to a transport.
#[derive(Clone, Debug)]
pub struct WireNotification {
    /// Notification payload.
    pub notification: RpcNotification,
    /// Negotiated era (used by legacy HTTP for session/version headers).
    pub mode: ProtocolMode,
    /// Absolute deadline for delivering the notification.
    pub deadline: Instant,
}

/// Raw transport contract implemented by stdio and Streamable HTTP.
///
/// Transports own I/O, framing, byte budgets, deadlines, credential use and
/// secret scrubbing. They never implement version negotiation, `tools/list`
/// validation or tool result normalization.
pub trait Transport: Send + Sync {
    /// Transport family used for fallback classification.
    fn kind(&self) -> TransportKind;

    /// Sends one request and resolves with the correlated JSON-RPC response.
    ///
    /// Late or unknown response IDs must be ignored. Malformed envelopes,
    /// mismatched IDs and peer-initiated requests fail closed.
    fn request(&self, request: WireRequest) -> BoxFuture<'_, Result<RpcResponse, McpError>>;

    /// Sends one notification and resolves once it has been written/accepted.
    fn notify(&self, notification: WireNotification) -> BoxFuture<'_, Result<(), McpError>>;

    /// Best-effort cancellation of an in-flight request ID.
    fn cancel(
        &self,
        id: RequestId,
        mode: ProtocolMode,
        reason: Option<String>,
    ) -> BoxFuture<'_, Result<(), McpError>>;

    /// Closes the transport, reaps owned children and deletes legacy sessions.
    fn close(&self) -> BoxFuture<'_, Result<(), McpError>>;

    /// Drains server-initiated notifications received since the last call.
    fn drain_notifications(&self) -> Vec<RpcNotification> {
        Vec::new()
    }
}
