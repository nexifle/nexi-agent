//! Streamable HTTP MCP transport (PROTOCOL.md P1/P2).
//!
//! Owns HTTP mechanics only: destination and resolved-address policy, TLS,
//! bearer credentials at use, request routing headers, JSON and incremental
//! SSE response framing, byte budgets, absolute deadlines, cancellation,
//! legacy session propagation and secret scrubbing. Version negotiation,
//! lifecycle, result types, tool schemas and normalization live in
//! [`crate::mcp::protocol`].
//!
//! No request is ever retried or redirected, no server-provided link is
//! fetched, and the bearer token is only sent to the configured endpoint.

use crate::mcp::protocol::{
    BoxFuture, MAX_FRAME_BYTES, MAX_OPERATION_BYTES, McpError, ProtocolMode, Redactor, RequestId,
    RouteMeta, RpcError, RpcMessage, RpcNotification, RpcPayload, RpcRequest, RpcResponse,
    Transport, TransportKind, WireNotification, WireRequest, encode_notification, encode_request,
    is_recognized_modern_error, parse_message_str, sanitize_line,
};
use crate::mcp::store::{Auth, Endpoint, Http, Scheme};
use bytes::Bytes;
use reqwest::{
    Client, Response, Url,
    header::{ACCEPT, CONTENT_TYPE, HeaderMap, HeaderName, HeaderValue},
    redirect::Policy,
};
use serde_json::Value;
use std::{
    collections::{BTreeSet, HashMap, VecDeque},
    fmt,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::sync::Notify;

/// Upper bound for server-assigned legacy session identifiers.
const MAX_SESSION_ID_BYTES: usize = 8192;
/// Upper bound for route header names and values we are willing to emit.
const MAX_ROUTE_HEADER_BYTES: usize = 8192;
/// Best-effort cancellation notification budget.
const CANCEL_BUDGET: Duration = Duration::from_millis(500);
/// Best-effort legacy session DELETE budget.
const CLOSE_BUDGET: Duration = Duration::from_secs(2);
/// Bounds for server notifications buffered from SSE response streams.
const MAX_QUEUED_NOTIFICATIONS: usize = 64;
const MAX_QUEUED_NOTIFICATION_BYTES: usize = 256 * 1024;

const ACCEPT_VALUE: &str = "application/json, text/event-stream";
const CONTENT_TYPE_JSON: &str = "application/json";
const CONTENT_TYPE_SSE: &str = "text/event-stream";

/// Upper bound for best-effort credential refresh/invalidation after HTTP 401.
const AUTH_INVALIDATION_BUDGET: Duration = Duration::from_secs(20);
const DEFAULT_AUTH_HEADER: &str = "Authorization";
const DEFAULT_AUTH_PREFIX: &str = "Bearer ";
/// Bounds for caller-supplied headers on constrained side-channel requests.
const MAX_GUARDED_HEADERS: usize = 32;
const MAX_GUARDED_HEADER_BYTES: usize = 16 * 1024;
/// Upper bound for a side-channel request URL.
const MAX_GUARDED_URL_BYTES: usize = 8192;

/// Credential provider resolved at use for every HTTP request.
///
/// Resolutions happen inside the request deadline and returned values are only
/// used for the request that asked for them. Errors are safe display messages
/// that never contain a credential value.
pub(crate) trait TokenSource: Send + Sync {
    /// Resolve the bearer credential for the next request.
    ///
    /// `Ok(None)` means the endpoint is configured for anonymous access. Any
    /// error fails closed: the transport never falls back to anonymous.
    fn resolve(&self) -> Result<Option<String>, String>;

    /// Invalidate or rotate `failed_token` after the server answered 401.
    ///
    /// Returning `Ok(Some(fresh))` lets the transport retry the rejected
    /// request once with `fresh` while keeping the session alive.
    fn unauthorized(&self, failed_token: &str) -> Result<Option<String>, String>;

    /// Resolve extra HTTP headers (literal, `@stored`, or env-backed) for the
    /// next request. Values are marked sensitive and added to the redactor.
    fn extra_headers(&self) -> Result<Vec<(String, String)>, String> {
        Ok(Vec::new())
    }

    /// Monotonic credential revision when the provider tracks one.
    #[allow(dead_code)] // optional provider metadata; the transport never gates on it
    fn revision(&self) -> Result<u64, String> {
        Ok(0)
    }
}

/// Streamable HTTP transport configuration handed to [`spawn`].
///
/// `token` is a resolved credential value and `source` re-resolves credentials
/// at use; neither is ever printed, logged or stored in configuration. `Debug`
/// redacts both.
#[derive(Clone)]
pub(crate) struct HttpConfig {
    /// Configured server name (diagnostics only; never sent on the wire).
    pub server: String,
    /// Exact validated original URL (no userinfo, query or fragment).
    pub url: String,
    /// Parsed endpoint; must match `url`.
    pub endpoint: Endpoint,
    /// Resolved auth credential value, or `None` for anonymous access.
    pub token: Option<String>,
    /// Per-request credential provider; when set it supersedes `token`.
    pub source: Option<Arc<dyn TokenSource>>,
    /// HTTP header carrying `token` (default `"Authorization"`).
    pub auth_header: String,
    /// Prefix prepended to `token` inside `auth_header` (default `"Bearer "`).
    pub auth_prefix: String,
    /// Static extra headers sent on every request (values redacted in `Debug`).
    pub headers: Vec<(String, String)>,
}

impl fmt::Debug for HttpConfig {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("HttpConfig")
            .field("server", &self.server)
            .field("url", &self.url)
            .field("endpoint", &self.endpoint)
            .field("auth", &self.token.is_some())
            .field("source", &self.source.is_some())
            .field("auth_header", &self.auth_header)
            .field("headers", &self.headers.len())
            .finish()
    }
}

impl HttpConfig {
    /// Validate `url` and an optional resolved bearer token.
    pub(crate) fn new(
        server: impl Into<String>,
        url: impl Into<String>,
        token: Option<String>,
    ) -> Result<Self, McpError> {
        let url = url.into();
        let endpoint =
            Endpoint::parse(&url).map_err(|error| McpError::Config(error.to_string()))?;
        Self::from_parts(server.into(), url, endpoint, token, None)
    }

    /// Validate `url` and install a per-request credential provider.
    ///
    /// Provider failures surface at request time and fail closed.
    pub(crate) fn with_source(
        server: impl Into<String>,
        url: impl Into<String>,
        source: Arc<dyn TokenSource>,
    ) -> Result<Self, McpError> {
        let url = url.into();
        let endpoint =
            Endpoint::parse(&url).map_err(|error| McpError::Config(error.to_string()))?;
        Self::from_parts(server.into(), url, endpoint, None, Some(source))
    }

    /// Validate a pre-parsed endpoint against the exact original URL.
    pub(crate) fn from_parts(
        server: String,
        url: String,
        endpoint: Endpoint,
        token: Option<String>,
        source: Option<Arc<dyn TokenSource>>,
    ) -> Result<Self, McpError> {
        let parsed = Endpoint::parse(&url).map_err(|error| McpError::Config(error.to_string()))?;
        if parsed != endpoint {
            return Err(McpError::Config(
                "MCP HTTP endpoint does not match its URL".into(),
            ));
        }
        if endpoint.scheme == Scheme::Http && !endpoint.loopback {
            return Err(McpError::Refused(
                "plain HTTP is allowed only on explicit numeric loopback".into(),
            ));
        }
        if let Some(value) = &token {
            validate_bearer_value(value)?;
        }
        Ok(Self {
            server,
            url,
            endpoint,
            token,
            source,
            auth_header: DEFAULT_AUTH_HEADER.to_owned(),
            auth_prefix: DEFAULT_AUTH_PREFIX.to_owned(),
            headers: Vec::new(),
        })
    }

    /// Override the auth header name and value prefix (for example `X-API-Key`, `""`).
    pub(crate) fn with_auth_header(
        mut self,
        header: impl Into<String>,
        prefix: impl Into<String>,
    ) -> Self {
        self.auth_header = header.into();
        self.auth_prefix = prefix.into();
        self
    }

    /// Attach static extra HTTP headers sent on every request.
    pub(crate) fn with_headers(mut self, headers: Vec<(String, String)>) -> Self {
        self.headers = headers;
        self
    }
}

/// Bearer values must be nonblank visible ASCII without whitespace.
fn validate_bearer_value(value: &str) -> Result<(), McpError> {
    if value.is_empty()
        || value.len() > MAX_SESSION_ID_BYTES
        || !value.bytes().all(|byte| (0x21..=0x7e).contains(&byte))
    {
        return Err(McpError::Credential(
            "bearer credential is blank or not header-safe".into(),
        ));
    }
    Ok(())
}

fn is_reserved_header_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.starts_with("mcp-")
        || matches!(
            lower.as_str(),
            "host"
                | "content-length"
                | "transfer-encoding"
                | "connection"
                | "accept"
                | "content-type"
                | "te"
                | "trailer"
                | "upgrade"
                | "keep-alive"
                | "proxy-connection"
                | "proxy-authorization"
        )
}

fn parse_custom_header_name(name: &str) -> Result<HeaderName, McpError> {
    if name.is_empty()
        || name.len() > 128
        || !name.bytes().all(is_tchar)
        || is_reserved_header_name(name)
    {
        return Err(McpError::Config("MCP HTTP header name is invalid".into()));
    }
    HeaderName::from_bytes(name.as_bytes())
        .map_err(|_| McpError::Config("MCP HTTP header name is invalid".into()))
}

fn validate_auth_prefix(prefix: &str) -> Result<(), McpError> {
    if prefix.len() > 64 || !prefix.bytes().all(|byte| (0x20..=0x7e).contains(&byte)) {
        return Err(McpError::Config("MCP HTTP auth prefix is invalid".into()));
    }
    Ok(())
}

fn validate_auth_value(value: &str, prefix: &str) -> Result<(), McpError> {
    if prefix == DEFAULT_AUTH_PREFIX {
        return validate_bearer_value(value);
    }
    if !valid_header_value(value, false) {
        return Err(McpError::Credential(
            "credential is blank or not header-safe".into(),
        ));
    }
    Ok(())
}

fn build_extra_header(
    name: &str,
    value: &str,
) -> Result<(HeaderName, HeaderValue, String), McpError> {
    let header_name = parse_custom_header_name(name)?;
    if !valid_header_value(value, false) {
        return Err(McpError::Credential(
            "HTTP header value is blank or not header-safe".into(),
        ));
    }
    let mut header_value = HeaderValue::from_str(value)
        .map_err(|_| McpError::Credential("HTTP header value is not header-safe".into()))?;
    header_value.set_sensitive(true);
    Ok((header_name, header_value, value.to_owned()))
}

/// Safe single-line destination for display: canonical URL plus auth kind and
/// reference (and custom header/prefix when non-default), never a secret value.
pub(crate) fn destination(url: &str, auth: &Auth) -> Result<String, McpError> {
    let endpoint = Endpoint::parse(url).map_err(|error| McpError::Config(error.to_string()))?;
    validate_auth_reference(auth)?;
    if endpoint.scheme == Scheme::Http && !endpoint.loopback {
        return Err(McpError::Config(
            "plain HTTP is allowed only on explicit numeric loopback".into(),
        ));
    }
    let mut auth_text = match auth {
        Auth::None => "anonymous".to_owned(),
        Auth::BearerEnv { source, .. } => format!("bearer_env {source}"),
        Auth::Stored { .. } => "stored credential".to_owned(),
        Auth::OAuth { client_id, .. } => match client_id {
            Some(client_id) => format!("oauth credential (client_id {client_id})"),
            None => "oauth credential".to_owned(),
        },
    };
    if let Some((header, prefix)) = auth.effective_header()
        && (!header.eq_ignore_ascii_case(DEFAULT_AUTH_HEADER) || prefix != DEFAULT_AUTH_PREFIX)
    {
        if prefix.is_empty() {
            auth_text.push_str(&format!(", header {header}"));
        } else {
            let shown = prefix.trim_end();
            if shown.is_empty() {
                auth_text.push_str(&format!(", header {header}"));
            } else {
                auth_text.push_str(&format!(", header {header}, prefix {shown}"));
            }
        }
    }
    Ok(format!("{url} ({auth_text})"))
}

/// Safe single-line destination for an HTTP entry, including extra header count
/// when configured (never header values).
pub(crate) fn destination_http(http: &Http) -> Result<String, McpError> {
    let base = destination(&http.url, &http.auth)?;
    let count = http.headers.len().saturating_add(http.header_env.len());
    if count == 0 {
        return Ok(base);
    }
    let noun = if count == 1 { "header" } else { "headers" };
    if let Some(prefix) = base.strip_suffix(')') {
        Ok(format!("{prefix}, {count} extra {noun})"))
    } else {
        Ok(format!("{base} ({count} extra {noun})"))
    }
}

/// Safe reason why the configured credential cannot be resolved right now, or
/// `None` when it resolves. Never names a credential value.
///
/// Test-only summary of the reference rules: `http::spawn` validates the
/// reference at use and manager health gates through `store::health`.
#[cfg(test)]
pub(crate) fn credential_problem(auth: &Auth) -> Option<String> {
    if let Err(error) = validate_auth_reference(auth) {
        return Some(error.detail());
    }
    match auth.resolve(|name| std::env::var(name).ok()) {
        Ok(_) => None,
        Err(problem) => Some(problem.to_string()),
    }
}

/// Literal secret values currently referenced by `auth`, for redaction.
/// Lookup failures and unusable values are skipped.
#[allow(dead_code)] // helper for callers that only hold the credential reference
pub(crate) fn secrets(auth: &Auth) -> Vec<String> {
    match auth.resolve(|name| std::env::var(name).ok()) {
        Ok(Some(secret)) => vec![secret.expose().to_owned()],
        _ => Vec::new(),
    }
}

fn validate_auth_reference(auth: &Auth) -> Result<(), McpError> {
    if let Some(source) = auth.source() {
        crate::mcp::store::validate_env_name(source)
            .map_err(|error| McpError::Config(error.to_string()))?;
    }
    Ok(())
}

/// Build the Streamable HTTP transport. Performs local validation only; DNS
/// resolution and the HTTP client are created lazily on first use.
pub(crate) fn spawn(config: HttpConfig) -> Result<Arc<dyn Transport>, McpError> {
    let parsed =
        Endpoint::parse(&config.url).map_err(|error| McpError::Config(error.to_string()))?;
    if parsed != config.endpoint {
        return Err(McpError::Config(
            "MCP HTTP endpoint does not match its URL".into(),
        ));
    }
    if config.endpoint.scheme == Scheme::Http && !config.endpoint.loopback {
        return Err(McpError::Refused(
            "plain HTTP is allowed only on explicit numeric loopback".into(),
        ));
    }
    let auth_header = parse_custom_header_name(&config.auth_header)?;
    validate_auth_prefix(&config.auth_prefix)?;
    if let Some(value) = &config.token {
        validate_auth_value(value, &config.auth_prefix)?;
    }
    let mut seen: BTreeSet<String> = BTreeSet::new();
    let has_auth = config.token.is_some() || config.source.is_some();
    let mut headers = Vec::with_capacity(config.headers.len());
    for (name, value) in &config.headers {
        let built = build_extra_header(name, value)?;
        if has_auth && built.0 == auth_header {
            return Err(McpError::Config(
                "extra HTTP header conflicts with the auth header".into(),
            ));
        }
        if !seen.insert(built.0.as_str().to_owned()) {
            return Err(McpError::Config("duplicate MCP HTTP header name".into()));
        }
        headers.push(built);
    }
    let base_url = Url::parse(&config.endpoint.url())
        .map_err(|_| McpError::Config("invalid MCP server URL".into()))?;
    let token = config.token.map(Token);
    let transport = HttpTransport {
        inner: Arc::new(Inner {
            endpoint: config.endpoint,
            base_url,
            token,
            source: config.source,
            auth_header,
            auth_prefix: config.auth_prefix,
            headers,
            client: tokio::sync::Mutex::new(None),
            session: Mutex::new(LegacySession::default()),
            closed: AtomicBool::new(false),
            cancelled: Mutex::new(BTreeSet::new()),
            in_flight: Arc::new(Mutex::new(HashMap::new())),
            notifications: Mutex::new(NotificationQueue::new()),
            known_secrets: Mutex::new(Vec::new()),
        }),
    };
    Ok(Arc::new(transport))
}

/// Owned bearer token whose `Debug` output never reveals the value.
#[derive(Clone, PartialEq, Eq)]
struct Token(String);

impl Token {
    fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for Token {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("<redacted>")
    }
}

/// Rejects non-public resolved addresses, except explicit numeric loopback.
fn validate_resolved_addresses(
    endpoint: &Endpoint,
    addresses: &[SocketAddr],
) -> Result<(), McpError> {
    if addresses.is_empty() {
        return Err(McpError::Transport(
            "MCP server host did not resolve to any address".into(),
        ));
    }
    for address in addresses {
        let allowed = if endpoint.loopback {
            is_loopback_ip(address.ip())
        } else {
            is_public_ip(address.ip())
        };
        if !allowed {
            return Err(McpError::Refused(
                "MCP server host resolves to a non-public address".into(),
            ));
        }
    }
    Ok(())
}

fn is_loopback_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_loopback(),
        IpAddr::V6(v6) => v6 == Ipv6Addr::LOCALHOST,
    }
}

fn is_public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_public_ipv4(v4),
        IpAddr::V6(v6) => {
            if let Some(mapped) = v6.to_ipv4_mapped() {
                return is_public_ipv4(mapped);
            }
            is_public_ipv6(v6)
        }
    }
}

fn is_public_ipv4(ip: Ipv4Addr) -> bool {
    let [a, b, c, _] = ip.octets();
    !(a == 0
        || a == 10
        || (a == 100 && (64..=127).contains(&b))
        || a == 127
        || (a == 169 && b == 254)
        || (a == 172 && (16..=31).contains(&b))
        || (a == 192 && b == 0 && c == 0)
        || (a == 192 && b == 0 && c == 2)
        || (a == 192 && b == 88 && c == 99)
        || (a == 192 && b == 168)
        || (a == 198 && (b == 18 || b == 19))
        || (a == 198 && b == 51 && c == 100)
        || (a == 203 && b == 0 && c == 113)
        || a >= 224)
}

fn is_public_ipv6(ip: Ipv6Addr) -> bool {
    if ip.is_unspecified() || ip.is_loopback() || ip.is_multicast() {
        return false;
    }
    let segments = ip.segments();
    // Only global unicast (2000::/3) is eligible; this excludes ULA,
    // link-local, site-local, NAT64 and deprecated compatible addresses.
    if (segments[0] & 0xe000) != 0x2000 {
        return false;
    }
    // Documentation, benchmarking, Teredo, 6to4 and ORCHID ranges.
    if segments[0] == 0x2001 && segments[1] == 0x0db8 {
        return false;
    }
    if segments[0] == 0x2001 && segments[1] == 0x0002 && segments[2] == 0 {
        return false;
    }
    if segments[0] == 0x2001 && segments[1] == 0 {
        return false;
    }
    if segments[0] == 0x2002 {
        return false;
    }
    if segments[0] == 0x2001 && (segments[1] & 0xfff0) == 0x0010 {
        return false;
    }
    if segments[0] == 0x2001 && (segments[1] & 0xfff0) == 0x0020 {
        return false;
    }
    if segments[0] == 0x3fff && segments[1] <= 0x0fff {
        return false;
    }
    true
}

fn host_is_ip(endpoint: &Endpoint) -> bool {
    endpoint.host.parse::<IpAddr>().is_ok()
}

/// Cancellation sources shared by transport requests and side-channel calls.
#[derive(Clone, Copy)]
enum Cancel<'a> {
    None,
    InFlight(&'a InFlight),
    Flag(&'a AtomicBool),
}

impl<'a> From<Option<&'a InFlight>> for Cancel<'a> {
    fn from(entry: Option<&'a InFlight>) -> Self {
        match entry {
            Some(entry) => Self::InFlight(entry),
            None => Self::None,
        }
    }
}

impl Cancel<'_> {
    fn is_cancelled(self) -> bool {
        match self {
            Self::None => false,
            Self::InFlight(entry) => entry.cancelled.load(Ordering::Acquire),
            Self::Flag(flag) => flag.load(Ordering::Acquire),
        }
    }
}

async fn resolve_endpoint(
    endpoint: &Endpoint,
    deadline: Instant,
    cancel: Cancel<'_>,
) -> Result<Vec<SocketAddr>, McpError> {
    if let Ok(ip) = endpoint.host.parse::<IpAddr>() {
        let address = SocketAddr::new(ip, endpoint.port);
        validate_resolved_addresses(endpoint, &[address])?;
        return Ok(vec![address]);
    }
    let lookup = tokio::net::lookup_host((endpoint.host.as_str(), endpoint.port));
    let addresses: Vec<SocketAddr> = tokio::select! {
        biased;
        () = cancelled_signal(cancel) => return Err(McpError::Cancelled),
        () = sleep_until(deadline) => return Err(McpError::Timeout),
        result = lookup => {
            result
                .map_err(|_| {
                    McpError::Transport("failed to resolve MCP server host".into())
                })?
                .collect()
        }
    };
    validate_resolved_addresses(endpoint, &addresses)?;
    Ok(addresses)
}

async fn cancelled_signal(cancel: Cancel<'_>) {
    match cancel {
        Cancel::None => std::future::pending().await,
        Cancel::InFlight(entry) => entry.cancelled().await,
        Cancel::Flag(flag) => {
            while !flag.load(Ordering::Acquire) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }
    }
}

/// Build the constrained HTTP client for one validated endpoint.
///
async fn pinned_client(
    endpoint: &Endpoint,
    deadline: Instant,
    cancel: Cancel<'_>,
) -> Result<Client, McpError> {
    let addresses = resolve_endpoint(endpoint, deadline, cancel).await?;
    let mut builder = Client::builder()
        .redirect(Policy::none())
        .no_proxy()
        .use_rustls_tls()
        .https_only(matches!(endpoint.scheme, Scheme::Https));
    if !host_is_ip(endpoint) {
        builder = builder.resolve_to_addrs(&endpoint.host, &addresses);
    }
    builder
        .build()
        .map_err(|_| McpError::Config("failed to build the MCP HTTP client".into()))
}

async fn sleep_until(deadline: Instant) {
    tokio::time::sleep_until(tokio::time::Instant::from_std(deadline)).await;
}

/// Allowed bytes in an HTTP field value (RFC 9110): visible ASCII, space, tab.
fn valid_header_value(value: &str, allow_empty: bool) -> bool {
    if value.is_empty() {
        return allow_empty;
    }
    value.len() <= MAX_ROUTE_HEADER_BYTES
        && value
            .bytes()
            .all(|byte| byte == b' ' || byte == b'\t' || (0x21..=0x7e).contains(&byte))
        && !value.starts_with(' ')
        && !value.starts_with('\t')
        && !value.ends_with(' ')
        && !value.ends_with('\t')
}

fn is_tchar(byte: u8) -> bool {
    byte.is_ascii_alphanumeric()
        || matches!(
            byte,
            b'!' | b'#'
                | b'$'
                | b'%'
                | b'&'
                | b'\''
                | b'*'
                | b'+'
                | b'-'
                | b'.'
                | b'^'
                | b'_'
                | b'`'
                | b'|'
                | b'~'
        )
}

fn valid_param_header_name(name: &str) -> bool {
    if name.len() <= 10 || name.len() > MAX_ROUTE_HEADER_BYTES {
        return false;
    }
    name.as_bytes()[..10].eq_ignore_ascii_case(b"mcp-param-") && name.bytes().all(is_tchar)
}

fn header_value(text: &str, allow_empty: bool) -> Result<HeaderValue, McpError> {
    if !valid_header_value(text, allow_empty) {
        return Err(McpError::ProtocolViolation(
            "route header value is not header-safe".into(),
        ));
    }
    HeaderValue::from_str(text)
        .map_err(|_| McpError::ProtocolViolation("route header value is not header-safe".into()))
}

/// Validates prepared modern route headers before any network request so a
/// malformed schema annotation can never inject arbitrary HTTP headers.
fn validate_modern_route(
    method: &str,
    route: &RouteMeta,
) -> Result<Vec<(HeaderName, HeaderValue)>, McpError> {
    if !valid_header_value(method, false) {
        return Err(McpError::ProtocolViolation(
            "request method is not header-safe".into(),
        ));
    }
    let mut headers = Vec::new();
    let mut seen: BTreeSet<String> = BTreeSet::new();
    if let Some(name) = &route.mcp_name_header {
        if !valid_header_value(name, false) {
            return Err(McpError::ProtocolViolation(
                "Mcp-Name header value is not header-safe".into(),
            ));
        }
        headers.push((
            HeaderName::from_static("mcp-name"),
            header_value(name, false)?,
        ));
        seen.insert("mcp-name".to_owned());
    }
    for (name, value) in &route.param_headers {
        if !valid_param_header_name(name) {
            return Err(McpError::ProtocolViolation(
                "Mcp-Param header name is invalid".into(),
            ));
        }
        if !valid_header_value(value, true) {
            return Err(McpError::ProtocolViolation(
                "Mcp-Param header value is not header-safe".into(),
            ));
        }
        let lower = name.to_ascii_lowercase();
        if !seen.insert(lower) {
            return Err(McpError::ProtocolViolation(
                "duplicate Mcp-Param header name".into(),
            ));
        }
        let header_name = HeaderName::from_bytes(name.as_bytes())
            .map_err(|_| McpError::ProtocolViolation("Mcp-Param header name is invalid".into()))?;
        headers.push((header_name, header_value(value, true)?));
    }
    Ok(headers)
}

/// One decoded SSE event payload.
struct SseEvent {
    data: Vec<u8>,
    /// True when the event was terminated by a blank line, false when flushed
    /// at EOF (a potentially truncated frame).
    complete: bool,
}

/// Incremental Server-Sent Events parser for one HTTP response body.
///
/// Handles comments, `data` field accumulation, multiline data joined with
/// newlines, LF/CRLF/CR line endings, chunk-split UTF-8 sequences and an
/// optional leading UTF-8 BOM. Never interprets peer text as instructions.
struct SseParser {
    started: bool,
    prefix: Vec<u8>,
    line: Vec<u8>,
    data: Vec<u8>,
    has_data: bool,
    skip_lf: bool,
}

impl SseParser {
    fn new() -> Self {
        Self {
            started: false,
            prefix: Vec::new(),
            line: Vec::new(),
            data: Vec::new(),
            has_data: false,
            skip_lf: false,
        }
    }

    fn push(&mut self, bytes: &[u8], events: &mut Vec<SseEvent>) -> Result<(), McpError> {
        if !self.started {
            self.prefix.extend_from_slice(bytes);
            if self.prefix.len() < 3 && b"\xef\xbb\xbf".starts_with(&self.prefix) {
                return Ok(());
            }
            self.started = true;
            let prefix = std::mem::take(&mut self.prefix);
            let body = if prefix.starts_with(b"\xef\xbb\xbf") {
                &prefix[3..]
            } else {
                &prefix[..]
            };
            return self.push_started(body, events);
        }
        self.push_started(bytes, events)
    }

    fn push_started(
        &mut self,
        mut bytes: &[u8],
        events: &mut Vec<SseEvent>,
    ) -> Result<(), McpError> {
        while !bytes.is_empty() {
            let byte = bytes[0];
            bytes = &bytes[1..];
            if self.skip_lf {
                self.skip_lf = false;
                if byte == b'\n' {
                    continue;
                }
            }
            if byte == b'\n' || byte == b'\r' {
                if byte == b'\r' {
                    self.skip_lf = true;
                }
                self.end_line(events)?;
                continue;
            }
            if self.line.len() > MAX_OPERATION_BYTES {
                return Err(McpError::Budget(format!(
                    "SSE line exceeds the {MAX_OPERATION_BYTES} byte budget"
                )));
            }
            self.line.push(byte);
        }
        Ok(())
    }

    fn finish(&mut self, events: &mut Vec<SseEvent>) -> Result<(), McpError> {
        if !self.started {
            self.started = true;
            let prefix = std::mem::take(&mut self.prefix);
            let body = if prefix.starts_with(b"\xef\xbb\xbf") {
                &prefix[3..]
            } else {
                &prefix[..]
            };
            let body = body.to_vec();
            self.push_started(&body, events)?;
        }
        if !self.line.is_empty() {
            self.end_line(events)?;
        }
        if self.has_data {
            events.push(SseEvent {
                data: std::mem::take(&mut self.data),
                complete: false,
            });
            self.has_data = false;
        }
        Ok(())
    }

    fn end_line(&mut self, events: &mut Vec<SseEvent>) -> Result<(), McpError> {
        let line = std::mem::take(&mut self.line);
        if line.is_empty() {
            if self.has_data {
                events.push(SseEvent {
                    data: std::mem::take(&mut self.data),
                    complete: true,
                });
                self.has_data = false;
            }
            return Ok(());
        }
        let text = std::str::from_utf8(&line).map_err(|_| {
            McpError::ProtocolViolation("SSE event stream is not valid UTF-8".into())
        })?;
        if text.starts_with(':') {
            return Ok(());
        }
        let (field, value) = match text.find(':') {
            Some(index) => {
                let value = &text[index + 1..];
                let value = value.strip_prefix(' ').unwrap_or(value);
                (&text[..index], value)
            }
            None => (text, ""),
        };
        if field == "data" {
            let extra = value.len() + usize::from(self.has_data);
            if self.data.len().saturating_add(extra) > MAX_FRAME_BYTES {
                return Err(McpError::Budget(format!(
                    "SSE frame exceeds the {MAX_FRAME_BYTES} byte limit"
                )));
            }
            if self.has_data {
                self.data.push(b'\n');
            }
            self.data.extend_from_slice(value.as_bytes());
            self.has_data = true;
        }
        // `event`, `id` and `retry` are ignored: this transport never resumes
        // streams, never sends Last-Event-ID and never follows server links.
        Ok(())
    }
}

/// One in-flight request slot; cancellation wakes any waiting exchange.
struct InFlight {
    cancelled: AtomicBool,
    notify: Notify,
}

impl InFlight {
    fn new() -> Self {
        Self {
            cancelled: AtomicBool::new(false),
            notify: Notify::new(),
        }
    }

    fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
        self.notify.notify_waiters();
    }

    async fn cancelled(&self) {
        if self.cancelled.load(Ordering::Acquire) {
            return;
        }
        let notified = self.notify.notified();
        if self.cancelled.load(Ordering::Acquire) {
            return;
        }
        notified.await;
    }
}

/// Removes an in-flight slot even when the request future is dropped.
struct InFlightGuard {
    map: Arc<Mutex<HashMap<RequestId, Arc<InFlight>>>>,
    id: RequestId,
    entry: Arc<InFlight>,
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        let mut map = self.map.lock().unwrap_or_else(|poison| poison.into_inner());
        if let Some(current) = map.get(&self.id)
            && Arc::ptr_eq(current, &self.entry)
        {
            map.remove(&self.id);
        }
    }
}

/// Bounded queue of server notifications received on SSE streams.
struct NotificationQueue {
    items: VecDeque<RpcNotification>,
    bytes: usize,
    overflowed: bool,
}

impl NotificationQueue {
    fn new() -> Self {
        Self {
            items: VecDeque::new(),
            bytes: 0,
            overflowed: false,
        }
    }

    fn push(&mut self, notification: RpcNotification) {
        let bytes = notification_bytes(&notification);
        if self.items.len() >= MAX_QUEUED_NOTIFICATIONS
            || self.bytes.saturating_add(bytes) > MAX_QUEUED_NOTIFICATION_BYTES
        {
            self.overflowed = true;
            return;
        }
        self.bytes += bytes;
        self.items.push_back(notification);
    }

    fn drain(&mut self) -> Vec<RpcNotification> {
        let mut drained: Vec<RpcNotification> = self.items.drain(..).collect();
        self.bytes = 0;
        if self.overflowed {
            self.overflowed = false;
            drained.push(RpcNotification {
                method: "notifications/tools/list_changed".to_owned(),
                params: None,
            });
        }
        drained
    }
}

fn notification_bytes(notification: &RpcNotification) -> usize {
    let params = notification
        .params
        .as_ref()
        .and_then(|params| serde_json::to_string(params).ok())
        .map_or(0, |encoded| encoded.len());
    notification.method.len() + params
}

/// Legacy HTTP session state captured from the `initialize` response.
#[derive(Default)]
struct LegacySession {
    id: Option<Token>,
    lost: bool,
}

struct Inner {
    endpoint: Endpoint,
    base_url: Url,
    token: Option<Token>,
    source: Option<Arc<dyn TokenSource>>,
    auth_header: HeaderName,
    auth_prefix: String,
    headers: Vec<(HeaderName, HeaderValue, String)>,
    client: tokio::sync::Mutex<Option<Client>>,
    session: Mutex<LegacySession>,
    closed: AtomicBool,
    cancelled: Mutex<BTreeSet<RequestId>>,
    in_flight: Arc<Mutex<HashMap<RequestId, Arc<InFlight>>>>,
    notifications: Mutex<NotificationQueue>,
    /// Bounded history of literal credential values observed by this transport,
    /// used so redaction covers the current, previous and rotated tokens.
    known_secrets: Mutex<Vec<String>>,
}

struct HttpTransport {
    inner: Arc<Inner>,
}

impl Inner {
    fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }

    fn is_cancelled(&self, id: RequestId) -> bool {
        self.cancelled
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .contains(&id)
    }

    fn mark_cancelled(&self, id: RequestId) {
        let mut set = self
            .cancelled
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        set.insert(id);
        if set.len() > 256 {
            let floor = id.saturating_sub(1024);
            set.retain(|candidate| *candidate >= floor);
        }
    }

    fn session_snapshot(
        &self,
        mode: ProtocolMode,
        method: &str,
    ) -> Result<Option<Token>, McpError> {
        if mode != ProtocolMode::Legacy || method == "initialize" {
            return Ok(None);
        }
        let session = self
            .session
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if session.lost {
            return Err(McpError::Unavailable(
                "legacy HTTP session was terminated by the server".into(),
            ));
        }
        Ok(session.id.clone())
    }

    fn retire_session(&self) {
        let mut session = self
            .session
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        session.id = None;
        session.lost = true;
    }

    fn store_initialize_session(&self, mode: ProtocolMode, method: &str, captured: Option<Token>) {
        if mode != ProtocolMode::Legacy || method != "initialize" {
            return;
        }
        let mut session = self
            .session
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        session.id = captured;
        session.lost = false;
    }

    fn begin_in_flight(&self, id: RequestId) -> Result<InFlightGuard, McpError> {
        let entry = Arc::new(InFlight::new());
        {
            let mut map = self
                .in_flight
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            if map.contains_key(&id) {
                return Err(McpError::Config(
                    "duplicate in-flight MCP request identifier".into(),
                ));
            }
            map.insert(id, entry.clone());
        }
        let guard = InFlightGuard {
            map: self.in_flight.clone(),
            id,
            entry,
        };
        if self.is_cancelled(id) {
            return Err(McpError::Cancelled);
        }
        Ok(guard)
    }

    fn signal_cancel(&self, id: RequestId) {
        let entry = self
            .in_flight
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .get(&id)
            .cloned();
        if let Some(entry) = entry {
            entry.cancel();
        }
    }

    fn cancel_all_in_flight(&self) {
        let entries: Vec<Arc<InFlight>> = self
            .in_flight
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .values()
            .cloned()
            .collect();
        for entry in entries {
            entry.cancel();
        }
    }

    fn build_redactor(
        &self,
        token: Option<&Token>,
        session: Option<&Token>,
        extra: &[(HeaderName, HeaderValue, String)],
    ) -> Redactor {
        let mut secrets: Vec<String> = Vec::new();
        if let Some(token) = &self.token {
            secrets.push(token.expose().to_owned());
        }
        for (_, _, raw) in &self.headers {
            secrets.push(raw.clone());
        }
        for (_, _, raw) in extra {
            secrets.push(raw.clone());
        }
        for known in self
            .known_secrets
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .iter()
        {
            secrets.push(known.clone());
        }
        if let Some(token) = token {
            secrets.push(token.expose().to_owned());
        }
        if let Some(session) = session {
            secrets.push(session.expose().to_owned());
        }
        Redactor::with_secrets(secrets)
    }

    fn remember_secret(&self, secret: &str) {
        if secret.is_empty() {
            return;
        }
        let mut known = self
            .known_secrets
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if known.iter().any(|value| value == secret) {
            return;
        }
        known.push(secret.to_owned());
        if known.len() > 64 {
            known.remove(0);
        }
    }

    fn safe_credential_message(&self, message: &str) -> String {
        let redactor = self.build_redactor(None, None, &[]);
        let scrubbed = redactor.scrub(message);
        let line = sanitize_line(&scrubbed, 240);
        if line.is_empty() {
            "credential is unavailable".into()
        } else {
            line
        }
    }

    /// Resolve the credential for one request at use, inside the request
    /// deadline. Provider errors fail closed and never leak a secret value.
    async fn resolve_token(
        &self,
        deadline: Instant,
        entry: Option<&InFlight>,
    ) -> Result<Option<Token>, McpError> {
        let Some(source) = &self.source else {
            return Ok(self.token.clone());
        };
        if Instant::now() >= deadline {
            return Err(McpError::Timeout);
        }
        let source = source.clone();
        let task = tokio::task::spawn_blocking(move || source.resolve());
        tokio::pin!(task);
        let outcome = tokio::select! {
            biased;
            () = cancelled_signal(entry.into()) => return Err(McpError::Cancelled),
            () = sleep_until(deadline) => return Err(McpError::Timeout),
            outcome = &mut task => outcome,
        };
        let value = match outcome {
            Ok(Ok(value)) => value,
            Ok(Err(message)) => {
                return Err(McpError::Credential(self.safe_credential_message(&message)));
            }
            Err(_) => {
                return Err(McpError::Credential("credential source failed".into()));
            }
        };
        let Some(value) = value else {
            return Ok(None);
        };
        validate_auth_value(&value, &self.auth_prefix)?;
        self.remember_secret(&value);
        Ok(Some(Token(value)))
    }

    /// Resolve dynamic extra headers from `TokenSource::extra_headers` at use.
    async fn resolve_extra_headers(
        &self,
        deadline: Instant,
        entry: Option<&InFlight>,
        has_token: bool,
    ) -> Result<Vec<(HeaderName, HeaderValue, String)>, McpError> {
        let Some(source) = &self.source else {
            return Ok(Vec::new());
        };
        if Instant::now() >= deadline {
            return Err(McpError::Timeout);
        }
        let source = source.clone();
        let task = tokio::task::spawn_blocking(move || source.extra_headers());
        tokio::pin!(task);
        let outcome = tokio::select! {
            biased;
            () = cancelled_signal(entry.into()) => return Err(McpError::Cancelled),
            () = sleep_until(deadline) => return Err(McpError::Timeout),
            outcome = &mut task => outcome,
        };
        let raw_headers = match outcome {
            Ok(Ok(list)) => list,
            Ok(Err(message)) => {
                return Err(McpError::Credential(self.safe_credential_message(&message)));
            }
            Err(_) => {
                return Err(McpError::Credential("credential source failed".into()));
            }
        };
        let mut seen: BTreeSet<String> = self
            .headers
            .iter()
            .map(|(name, _, _)| name.as_str().to_owned())
            .collect();
        let mut built_headers = Vec::with_capacity(raw_headers.len());
        for (name, value) in raw_headers {
            let built = build_extra_header(&name, &value)?;
            if has_token && built.0 == self.auth_header {
                return Err(McpError::Config(
                    "extra HTTP header conflicts with the auth header".into(),
                ));
            }
            if !seen.insert(built.0.as_str().to_owned()) {
                return Err(McpError::Config("duplicate MCP HTTP header name".into()));
            }
            self.remember_secret(&built.2);
            built_headers.push(built);
        }
        Ok(built_headers)
    }

    /// Tell the credential provider that `token` produced HTTP 401 and allow
    /// bounded refresh/rotation. Returns `Some(fresh)` when a usable replacement
    /// token was returned so the caller may retry the request once.
    async fn invalidate_credentials(
        &self,
        token: Option<&Token>,
        deadline: Instant,
        entry: Option<&InFlight>,
    ) -> Option<Token> {
        let source = self.source.as_ref()?;
        let failed = token?;
        let budget_deadline = Instant::now() + AUTH_INVALIDATION_BUDGET;
        let deadline = deadline.min(budget_deadline);
        if Instant::now() >= deadline {
            return None;
        }
        let source = source.clone();
        let failed = failed.expose().to_owned();
        let task = tokio::task::spawn_blocking(move || source.unauthorized(&failed));
        tokio::pin!(task);
        let outcome = tokio::select! {
            biased;
            () = cancelled_signal(entry.into()) => return None,
            () = sleep_until(deadline) => return None,
            outcome = &mut task => outcome,
        };
        if let Ok(Ok(Some(fresh))) = outcome
            && validate_auth_value(&fresh, &self.auth_prefix).is_ok()
        {
            self.remember_secret(&fresh);
            return Some(Token(fresh));
        }
        None
    }

    async fn invalidate_session(&self) {
        self.retire_session();
        *self.client.lock().await = None;
    }

    fn auth_header(&self, token: Option<&Token>) -> Result<Option<HeaderValue>, McpError> {
        let Some(token) = token else {
            return Ok(None);
        };
        let raw = format!("{}{}", self.auth_prefix, token.expose());
        let mut value = HeaderValue::from_str(&raw)
            .map_err(|_| McpError::Credential("credential is not header-safe".into()))?;
        value.set_sensitive(true);
        Ok(Some(value))
    }

    fn base_headers(
        &self,
        mode: ProtocolMode,
        method: &str,
        route: &RouteMeta,
        session: Option<&Token>,
        token: Option<&Token>,
        extra: &[(HeaderName, HeaderValue, String)],
    ) -> Result<HeaderMap, McpError> {
        let mut headers = HeaderMap::new();
        let _ = headers.insert(ACCEPT, HeaderValue::from_static(ACCEPT_VALUE));
        let _ = headers.insert(CONTENT_TYPE, HeaderValue::from_static(CONTENT_TYPE_JSON));
        let _ = headers.insert(
            HeaderName::from_static("mcp-protocol-version"),
            HeaderValue::from_static(mode.version()),
        );
        match mode {
            ProtocolMode::Modern => {
                let route_headers = validate_modern_route(method, route)?;
                let _ = headers.insert(
                    HeaderName::from_static("mcp-method"),
                    header_value(method, false)?,
                );
                for (name, value) in route_headers {
                    let _ = headers.insert(name, value);
                }
            }
            ProtocolMode::Legacy => {
                if let Some(session) = session {
                    let _ = headers.insert(
                        HeaderName::from_static("mcp-session-id"),
                        header_value(session.expose(), false)?,
                    );
                }
            }
        }
        for (name, value, _) in &self.headers {
            let _ = headers.insert(name.clone(), value.clone());
        }
        for (name, value, _) in extra {
            let _ = headers.insert(name.clone(), value.clone());
        }
        if let Some(authorization) = self.auth_header(token)? {
            let _ = headers.insert(self.auth_header.clone(), authorization);
        }
        Ok(headers)
    }

    async fn client(
        &self,
        deadline: Instant,
        entry: Option<&InFlight>,
    ) -> Result<Client, McpError> {
        let acquire = self.client.lock();
        tokio::pin!(acquire);
        let mut guard = tokio::select! {
            biased;
            () = cancelled_signal(entry.into()) => return Err(McpError::Cancelled),
            () = sleep_until(deadline) => return Err(McpError::Timeout),
            guard = &mut acquire => guard,
        };
        if let Some(client) = guard.as_ref() {
            return Ok(client.clone());
        }
        let built = pinned_client(&self.endpoint, deadline, entry.into()).await?;
        *guard = Some(built.clone());
        Ok(built)
    }

    fn push_notification(&self, notification: RpcNotification) {
        self.notifications
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .push(notification);
    }

    fn drain_notifications(&self) -> Vec<RpcNotification> {
        self.notifications
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .drain()
    }
}

fn error_chain_lowercase(error: &(dyn std::error::Error + 'static)) -> String {
    let mut text = String::new();
    let mut current = Some(error);
    while let Some(error) = current {
        if !text.is_empty() {
            text.push(' ');
        }
        text.push_str(&error.to_string().to_ascii_lowercase());
        current = error.source();
    }
    text
}

fn classify_send_error(error: &reqwest::Error) -> McpError {
    if error.is_timeout() {
        return McpError::Timeout;
    }
    if error.is_builder() {
        return McpError::Config("MCP HTTP request could not be built".into());
    }
    if error.is_connect() {
        let text = error_chain_lowercase(error);
        let tls_markers = [
            "certificate",
            "tls",
            "handshake",
            "rustls",
            "alert",
            "corrupt message",
            "invalid peer",
            "unknown issuer",
        ];
        if tls_markers.iter().any(|marker| text.contains(marker)) {
            return McpError::Tls("TLS handshake with MCP server failed".into());
        }
        return McpError::Transport("failed to connect to MCP server".into());
    }
    let text = error_chain_lowercase(error);
    if text.contains("invalid http") || text.contains("invalid chunk") {
        return McpError::ProtocolViolation("MCP server returned a malformed HTTP response".into());
    }
    McpError::UnknownOutcome("MCP HTTP request failed before a response was received".into())
}

fn stream_error(error: &reqwest::Error) -> McpError {
    if error.is_timeout() {
        return McpError::Timeout;
    }
    let text = error_chain_lowercase(error);
    if text.contains("invalid http") || text.contains("invalid chunk") {
        return McpError::ProtocolViolation("MCP HTTP response was malformed".into());
    }
    McpError::UnknownOutcome("MCP HTTP response stream was interrupted".into())
}

async fn next_chunk(
    response: &mut Response,
    deadline: Instant,
    cancel: Cancel<'_>,
) -> Result<Option<Bytes>, McpError> {
    tokio::select! {
        biased;
        () = cancelled_signal(cancel) => Err(McpError::Cancelled),
        () = sleep_until(deadline) => Err(McpError::Timeout),
        result = response.chunk() => match result {
            Ok(chunk) => Ok(chunk),
            Err(error) => Err(stream_error(&error)),
        },
    }
}

async fn read_body(
    response: &mut Response,
    deadline: Instant,
    cancel: Cancel<'_>,
    frame_limit: usize,
    aggregate_limit: usize,
) -> Result<Vec<u8>, McpError> {
    if let Some(length) = response.content_length() {
        if length > aggregate_limit as u64 {
            return Err(McpError::Budget(format!(
                "MCP HTTP operation exceeded the {aggregate_limit} byte budget"
            )));
        }
        if length > frame_limit as u64 {
            return Err(McpError::Budget(format!(
                "HTTP response body exceeds the {frame_limit} byte limit"
            )));
        }
    }
    let mut body = Vec::new();
    let mut aggregate = 0usize;
    loop {
        let Some(chunk) = next_chunk(response, deadline, cancel).await? else {
            break;
        };
        aggregate = aggregate.saturating_add(chunk.len());
        if aggregate > aggregate_limit {
            return Err(McpError::Budget(format!(
                "MCP HTTP operation exceeded the {aggregate_limit} byte budget"
            )));
        }
        if body.len().saturating_add(chunk.len()) > frame_limit {
            return Err(McpError::Budget(format!(
                "HTTP response body exceeds the {frame_limit} byte limit"
            )));
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

fn map_wire_error(error: McpError) -> McpError {
    match error {
        McpError::Budget(reason) => McpError::Budget(reason),
        McpError::ProtocolViolation(reason) => McpError::ProtocolViolation(reason),
        other => McpError::ProtocolViolation(other.detail()),
    }
}

fn scrub_rpc_error(redactor: &Redactor, mut error: RpcError) -> RpcError {
    error.message = redactor.scrub(&error.message);
    if let Some(data) = &mut error.data {
        redactor.scrub_value(data);
    }
    error
}

fn scrub_payload(redactor: &Redactor, payload: RpcPayload) -> RpcPayload {
    match payload {
        RpcPayload::Result(mut result) => {
            redactor.scrub_value(&mut result);
            RpcPayload::Result(result)
        }
        RpcPayload::Error(error) => RpcPayload::Error(scrub_rpc_error(redactor, error)),
    }
}

fn scrub_response(redactor: &Redactor, response: RpcResponse) -> RpcResponse {
    RpcResponse {
        id: response.id,
        payload: scrub_payload(redactor, response.payload),
    }
}

fn scrub_notification(redactor: &Redactor, notification: RpcNotification) -> RpcNotification {
    RpcNotification {
        method: redactor.scrub(&notification.method),
        params: notification.params.map(|mut params| {
            redactor.scrub_value(&mut params);
            params
        }),
    }
}

/// Parses a JSON-RPC error object from an error response that may carry no id
/// (allowed for notifications and some HTTP error responses).
fn parse_lenient_rpc_error(body: &[u8], redactor: &Redactor) -> Option<RpcError> {
    let text = std::str::from_utf8(body).ok()?;
    let value: Value = serde_json::from_str(text).ok()?;
    let map = value.as_object()?;
    if map.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
        return None;
    }
    if map.contains_key("result") {
        return None;
    }
    let error = map.get("error")?.as_object()?;
    let code = error
        .get("code")
        .and_then(Value::as_i64)
        .and_then(|code| i32::try_from(code).ok())?;
    let message = error.get("message").and_then(Value::as_str)?.to_owned();
    let data = error.get("data").cloned();
    Some(scrub_rpc_error(
        redactor,
        RpcError {
            code,
            message,
            data,
        },
    ))
}

fn capture_session_header(headers: &HeaderMap) -> Result<Option<Token>, McpError> {
    let mut values = headers.get_all("mcp-session-id").iter();
    let Some(first) = values.next() else {
        return Ok(None);
    };
    if values.next().is_some() {
        return Err(McpError::ProtocolViolation(
            "server returned multiple Mcp-Session-Id headers".into(),
        ));
    }
    let text = first.to_str().map_err(|_| {
        McpError::ProtocolViolation("server returned an invalid Mcp-Session-Id header".into())
    })?;
    if text.is_empty()
        || text.len() > MAX_SESSION_ID_BYTES
        || !text.bytes().all(|byte| (0x21..=0x7e).contains(&byte))
    {
        return Err(McpError::ProtocolViolation(
            "server returned an invalid Mcp-Session-Id header".into(),
        ));
    }
    Ok(Some(Token(text.to_owned())))
}

enum ResponseKind {
    Json,
    Sse,
}

fn response_kind(headers: &HeaderMap) -> Result<ResponseKind, McpError> {
    let Some(value) = headers.get(CONTENT_TYPE) else {
        return Err(McpError::ProtocolViolation(
            "MCP HTTP response is missing a content type".into(),
        ));
    };
    let text = value.to_str().map_err(|_| {
        McpError::ProtocolViolation("MCP HTTP response has an invalid content type".into())
    })?;
    let media = text
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    if media == CONTENT_TYPE_JSON {
        Ok(ResponseKind::Json)
    } else if media == CONTENT_TYPE_SSE {
        Ok(ResponseKind::Sse)
    } else {
        Err(McpError::ProtocolViolation(
            "MCP HTTP response has an unsupported content type".into(),
        ))
    }
}

impl Inner {
    fn handle_sse_events(
        &self,
        events: &mut Vec<SseEvent>,
        expected_id: RequestId,
        redactor: &Redactor,
    ) -> Result<Option<RpcResponse>, McpError> {
        for event in events.drain(..) {
            if event.data.is_empty() {
                continue;
            }
            let text = match String::from_utf8(event.data) {
                Ok(text) => text,
                Err(_) => {
                    return Err(if event.complete {
                        McpError::ProtocolViolation("SSE event data is not valid UTF-8".into())
                    } else {
                        McpError::UnknownOutcome("MCP HTTP response stream ended mid-frame".into())
                    });
                }
            };
            match parse_message_str(&text) {
                Ok(RpcMessage::Notification(notification)) => {
                    self.push_notification(scrub_notification(redactor, notification));
                }
                Ok(RpcMessage::PeerRequest(_)) => {
                    return Err(McpError::ProtocolViolation(
                        "MCP server sent an unsupported request on the response stream".into(),
                    ));
                }
                Ok(RpcMessage::Response(response)) => {
                    if response.id != expected_id {
                        return Err(McpError::ProtocolViolation(
                            "MCP server returned a response with a mismatched request identifier"
                                .into(),
                        ));
                    }
                    return Ok(Some(scrub_response(redactor, response)));
                }
                Err(error) => {
                    if event.complete {
                        return Err(map_wire_error(error));
                    }
                    return Err(McpError::UnknownOutcome(
                        "MCP HTTP response stream ended mid-frame".into(),
                    ));
                }
            }
        }
        Ok(None)
    }

    async fn read_sse_response(
        &self,
        response: &mut Response,
        deadline: Instant,
        entry: &InFlight,
        expected_id: RequestId,
        redactor: &Redactor,
    ) -> Result<RpcResponse, McpError> {
        let mut parser = SseParser::new();
        let mut aggregate = 0usize;
        let mut events = Vec::new();
        loop {
            match next_chunk(response, deadline, Cancel::InFlight(entry)).await? {
                Some(bytes) => {
                    aggregate = aggregate.saturating_add(bytes.len());
                    if aggregate > MAX_OPERATION_BYTES {
                        return Err(McpError::Budget(format!(
                            "MCP HTTP operation exceeded the {MAX_OPERATION_BYTES} byte budget"
                        )));
                    }
                    events.clear();
                    parser.push(&bytes, &mut events)?;
                    if let Some(response) =
                        self.handle_sse_events(&mut events, expected_id, redactor)?
                    {
                        return Ok(response);
                    }
                }
                None => {
                    events.clear();
                    parser.finish(&mut events)?;
                    if let Some(response) =
                        self.handle_sse_events(&mut events, expected_id, redactor)?
                    {
                        return Ok(response);
                    }
                    return Err(McpError::UnknownOutcome(
                        "MCP HTTP response stream ended before a response was received".into(),
                    ));
                }
            }
        }
    }

    async fn read_json_response(
        &self,
        response: &mut Response,
        deadline: Instant,
        entry: &InFlight,
        expected_id: RequestId,
        redactor: &Redactor,
    ) -> Result<RpcResponse, McpError> {
        let body = read_body(
            response,
            deadline,
            Cancel::InFlight(entry),
            MAX_FRAME_BYTES,
            MAX_OPERATION_BYTES,
        )
        .await?;
        let text = std::str::from_utf8(&body).map_err(|_| {
            McpError::ProtocolViolation("MCP HTTP response is not valid UTF-8".into())
        })?;
        match parse_message_str(text).map_err(map_wire_error)? {
            RpcMessage::Response(response) => {
                if response.id != expected_id {
                    return Err(McpError::ProtocolViolation(
                        "MCP server returned a response with a mismatched request identifier"
                            .into(),
                    ));
                }
                Ok(scrub_response(redactor, response))
            }
            RpcMessage::Notification(_) => Err(McpError::ProtocolViolation(
                "MCP JSON response contained a notification instead of a response".into(),
            )),
            RpcMessage::PeerRequest(_) => Err(McpError::ProtocolViolation(
                "MCP server sent an unsupported request".into(),
            )),
        }
    }
}

impl Inner {
    async fn send(
        &self,
        deadline: Instant,
        entry: Option<&InFlight>,
        headers: HeaderMap,
        payload: String,
    ) -> Result<Response, McpError> {
        let client = self.client(deadline, entry).await?;
        let builder = client
            .post(self.base_url.clone())
            .headers(headers)
            .body(payload);
        let send = builder.send();
        tokio::pin!(send);
        match tokio::select! {
            biased;
            () = cancelled_signal(entry.into()) => return Err(McpError::Cancelled),
            () = sleep_until(deadline) => return Err(McpError::Timeout),
            result = &mut send => result,
        } {
            Ok(response) => Ok(response),
            Err(error) => Err(classify_send_error(&error)),
        }
    }

    async fn request(&self, wire: WireRequest) -> Result<RpcResponse, McpError> {
        if self.is_closed() {
            return Err(McpError::Unavailable("MCP HTTP transport is closed".into()));
        }
        if Instant::now() >= wire.deadline {
            return Err(McpError::Timeout);
        }
        if self.is_cancelled(wire.id) {
            return Err(McpError::Cancelled);
        }
        let WireRequest {
            id,
            method,
            params,
            route,
            deadline,
        } = wire;
        let mode = route.mode;
        let session = self.session_snapshot(mode, &method)?;
        let mut token = self.resolve_token(deadline, None).await?;
        let extra = self
            .resolve_extra_headers(deadline, None, token.is_some())
            .await?;
        let payload = encode_request(&RpcRequest {
            id,
            method: method.clone(),
            params,
        })?;
        let guard = self.begin_in_flight(id)?;
        let mut retried = false;
        let (mut response, redactor) = loop {
            if self.is_closed() {
                return Err(McpError::Unavailable("MCP HTTP transport is closed".into()));
            }
            let headers = self.base_headers(
                mode,
                &method,
                &route,
                session.as_ref(),
                token.as_ref(),
                &extra,
            )?;
            let redactor = self.build_redactor(token.as_ref(), session.as_ref(), &extra);
            let response = self
                .send(deadline, Some(&guard.entry), headers, payload.clone())
                .await?;
            if response.status() == reqwest::StatusCode::UNAUTHORIZED {
                if !retried
                    && let Some(fresh) = self
                        .invalidate_credentials(token.as_ref(), deadline, Some(&guard.entry))
                        .await
                {
                    token = Some(fresh);
                    retried = true;
                    continue;
                }
                self.invalidate_session().await;
                return Err(McpError::AuthRequired);
            }
            break (response, redactor);
        };
        let status = response.status();
        let code = status.as_u16();
        if status.is_redirection() {
            return Err(McpError::Refused("MCP server redirect was refused".into()));
        }
        if status == reqwest::StatusCode::FORBIDDEN {
            return Err(McpError::InsufficientPermission);
        }
        if status == reqwest::StatusCode::BAD_REQUEST
            || (mode == ProtocolMode::Modern
                && method == "server/discover"
                && matches!(code, 405 | 406 | 422))
        {
            let body = read_body(
                &mut response,
                deadline,
                Cancel::InFlight(&guard.entry),
                MAX_FRAME_BYTES,
                MAX_OPERATION_BYTES,
            )
            .await?;
            let parsed = std::str::from_utf8(&body)
                .ok()
                .and_then(|text| parse_message_str(text).ok())
                .and_then(|message| match message {
                    RpcMessage::Response(response) if response.id == id => Some(response),
                    _ => None,
                });
            if let Some(response) = parsed {
                let modern_error = matches!(
                    &response.payload,
                    RpcPayload::Error(error) if is_recognized_modern_error(error)
                );
                if modern_error || mode == ProtocolMode::Legacy {
                    return Ok(scrub_response(&redactor, response));
                }
            }
            return Err(McpError::LegacyEligible(format!(
                "server rejected the request with HTTP {code}"
            )));
        }
        if status == reqwest::StatusCode::NOT_FOUND
            && mode == ProtocolMode::Legacy
            && session.is_some()
        {
            self.retire_session();
            return Err(McpError::Unavailable(
                "legacy HTTP session was terminated by the server".into(),
            ));
        }
        if status.is_success() {
            if code == 202 || code == 204 || code == 205 {
                return Err(McpError::ProtocolViolation(
                    "MCP server returned no response for a request".into(),
                ));
            }
            let session_candidate = if mode == ProtocolMode::Legacy && method == "initialize" {
                Some(capture_session_header(response.headers())?)
            } else {
                None
            };
            let kind = response_kind(response.headers())?;
            let result = match kind {
                ResponseKind::Json => {
                    self.read_json_response(&mut response, deadline, &guard.entry, id, &redactor)
                        .await?
                }
                ResponseKind::Sse => {
                    self.read_sse_response(&mut response, deadline, &guard.entry, id, &redactor)
                        .await?
                }
            };
            if let Some(candidate) = session_candidate
                && matches!(result.payload, RpcPayload::Result(_))
            {
                self.store_initialize_session(mode, &method, candidate);
            }
            return Ok(result);
        }
        let body = read_body(
            &mut response,
            deadline,
            Cancel::InFlight(&guard.entry),
            MAX_FRAME_BYTES,
            MAX_OPERATION_BYTES,
        )
        .await?;
        let parsed = std::str::from_utf8(&body)
            .ok()
            .and_then(|text| parse_message_str(text).ok())
            .and_then(|message| match message {
                RpcMessage::Response(response) if response.id == id => Some(response),
                _ => None,
            });
        if let Some(response) = parsed {
            return Ok(scrub_response(&redactor, response));
        }
        Err(McpError::Unavailable(format!(
            "MCP server returned HTTP {code}"
        )))
    }

    async fn notify(&self, wire: WireNotification) -> Result<(), McpError> {
        if self.is_closed() {
            return Err(McpError::Unavailable("MCP HTTP transport is closed".into()));
        }
        if Instant::now() >= wire.deadline {
            return Err(McpError::Timeout);
        }
        let WireNotification {
            notification,
            mode,
            deadline,
        } = wire;
        let method = notification.method.clone();
        let session = self.session_snapshot(mode, &method)?;
        let mut token = self.resolve_token(deadline, None).await?;
        let extra = self
            .resolve_extra_headers(deadline, None, token.is_some())
            .await?;
        let payload = encode_notification(&notification)?;
        let entry = InFlight::new();
        let route = RouteMeta::plain(mode);
        let mut retried = false;
        let (mut response, redactor) = loop {
            if self.is_closed() {
                return Err(McpError::Unavailable("MCP HTTP transport is closed".into()));
            }
            let headers = self.base_headers(
                mode,
                &method,
                &route,
                session.as_ref(),
                token.as_ref(),
                &extra,
            )?;
            let redactor = self.build_redactor(token.as_ref(), session.as_ref(), &extra);
            let response = self
                .send(deadline, Some(&entry), headers, payload.clone())
                .await?;
            if response.status() == reqwest::StatusCode::UNAUTHORIZED {
                if !retried
                    && let Some(fresh) = self
                        .invalidate_credentials(token.as_ref(), deadline, Some(&entry))
                        .await
                {
                    token = Some(fresh);
                    retried = true;
                    continue;
                }
                self.invalidate_session().await;
                return Err(McpError::AuthRequired);
            }
            break (response, redactor);
        };
        let status = response.status();
        let code = status.as_u16();
        if status.is_redirection() {
            return Err(McpError::Refused("MCP server redirect was refused".into()));
        }
        if status == reqwest::StatusCode::FORBIDDEN {
            return Err(McpError::InsufficientPermission);
        }
        if status == reqwest::StatusCode::NOT_FOUND
            && mode == ProtocolMode::Legacy
            && session.is_some()
        {
            self.retire_session();
            return Err(McpError::Unavailable(
                "legacy HTTP session was terminated by the server".into(),
            ));
        }
        let body = read_body(
            &mut response,
            deadline,
            Cancel::InFlight(&entry),
            MAX_FRAME_BYTES,
            MAX_OPERATION_BYTES,
        )
        .await?;
        if status.is_success() {
            if !body.is_empty() {
                return Err(McpError::ProtocolViolation(
                    "MCP server returned a body for a notification".into(),
                ));
            }
            return Ok(());
        }
        if let Some(error) = parse_lenient_rpc_error(&body, &redactor) {
            return Err(McpError::Rpc(error));
        }
        Err(McpError::Unavailable(format!(
            "MCP server returned HTTP {code} for a notification"
        )))
    }

    async fn cancel(
        &self,
        id: RequestId,
        mode: ProtocolMode,
        reason: Option<String>,
    ) -> Result<(), McpError> {
        self.mark_cancelled(id);
        self.signal_cancel(id);
        if self.is_closed() || mode != ProtocolMode::Legacy {
            return Ok(());
        }
        let Ok(session) = self.session_snapshot(ProtocolMode::Legacy, "notifications/cancelled")
        else {
            return Ok(());
        };
        let mut params = serde_json::Map::new();
        params.insert("requestId".to_owned(), Value::from(id));
        if let Some(reason) = reason.filter(|reason| !reason.is_empty()) {
            params.insert("reason".to_owned(), Value::String(reason));
        }
        let notification = RpcNotification {
            method: "notifications/cancelled".to_owned(),
            params: Some(Value::Object(params)),
        };
        let Ok(payload) = encode_notification(&notification) else {
            return Ok(());
        };
        let route = RouteMeta::plain(ProtocolMode::Legacy);
        let deadline = Instant::now() + CANCEL_BUDGET;
        let entry = InFlight::new();
        let token = self
            .resolve_token(deadline, Some(&entry))
            .await
            .ok()
            .flatten();
        let extra = self
            .resolve_extra_headers(deadline, Some(&entry), token.is_some())
            .await
            .unwrap_or_default();
        let Ok(headers) = self.base_headers(
            ProtocolMode::Legacy,
            &notification.method,
            &route,
            session.as_ref(),
            token.as_ref(),
            &extra,
        ) else {
            return Ok(());
        };
        if let Ok(mut response) = self.send(deadline, Some(&entry), headers, payload).await {
            let _ =
                tokio::time::timeout_at(tokio::time::Instant::from_std(deadline), response.chunk())
                    .await;
        }
        Ok(())
    }

    async fn close(&self) -> Result<(), McpError> {
        if self.closed.swap(true, Ordering::AcqRel) {
            return Ok(());
        }
        self.cancel_all_in_flight();
        let deadline = Instant::now() + CLOSE_BUDGET;
        let tokio_deadline = tokio::time::Instant::from_std(deadline);
        let session = {
            let mut session = self
                .session
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            if session.lost {
                None
            } else {
                session.id.take()
            }
        };
        if let Some(session) = session {
            let route = RouteMeta::plain(ProtocolMode::Legacy);
            let token = self.resolve_token(deadline, None).await.ok().flatten();
            let extra = self
                .resolve_extra_headers(deadline, None, token.is_some())
                .await
                .unwrap_or_default();
            let headers = self
                .base_headers(
                    ProtocolMode::Legacy,
                    "DELETE",
                    &route,
                    Some(&session),
                    token.as_ref(),
                    &extra,
                )
                .ok();
            if let Some(headers) = headers {
                let client = match tokio::time::timeout_at(tokio_deadline, self.client.lock()).await
                {
                    Ok(guard) => guard.clone(),
                    Err(_) => None,
                };
                if let Some(client) = client {
                    let builder = client.delete(self.base_url.clone()).headers(headers);
                    let _ = tokio::time::timeout_at(tokio_deadline, builder.send()).await;
                }
            }
        }
        let _ = tokio::time::timeout_at(tokio_deadline, async {
            *self.client.lock().await = None;
        })
        .await;
        Ok(())
    }
}

impl Transport for HttpTransport {
    fn kind(&self) -> TransportKind {
        TransportKind::Http
    }

    fn request(&self, request: WireRequest) -> BoxFuture<'_, Result<RpcResponse, McpError>> {
        let inner = self.inner.clone();
        Box::pin(async move { inner.request(request).await })
    }

    fn notify(&self, notification: WireNotification) -> BoxFuture<'_, Result<(), McpError>> {
        let inner = self.inner.clone();
        Box::pin(async move { inner.notify(notification).await })
    }

    fn cancel(
        &self,
        id: RequestId,
        mode: ProtocolMode,
        reason: Option<String>,
    ) -> BoxFuture<'_, Result<(), McpError>> {
        let inner = self.inner.clone();
        Box::pin(async move { inner.cancel(id, mode, reason).await })
    }

    fn close(&self) -> BoxFuture<'_, Result<(), McpError>> {
        let inner = self.inner.clone();
        Box::pin(async move { inner.close().await })
    }

    fn drain_notifications(&self) -> Vec<RpcNotification> {
        self.inner.drain_notifications()
    }
}

/// Reply from one constrained side-channel HTTP exchange.
pub(crate) struct HttpReply {
    pub(crate) status: u16,
    pub(crate) headers: HeaderMap,
    pub(crate) body: Vec<u8>,
}

impl HttpReply {
    /// First value for `name` when it is valid UTF-8.
    #[allow(dead_code)] // convenience accessor beside the public fields
    pub(crate) fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(name).and_then(|value| value.to_str().ok())
    }
}

impl fmt::Debug for HttpReply {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("HttpReply")
            .field("status", &self.status)
            .field("headers", &self.headers.len())
            .field("body_bytes", &self.body.len())
            .finish()
    }
}

/// Cancellation handle for one asynchronous constrained HTTP exchange.
#[derive(Clone)]
#[allow(dead_code)] // async cancellation API for callers that keep a handle
pub(crate) struct CancelHandle {
    entry: Arc<InFlight>,
}

#[allow(dead_code)]
impl Default for CancelHandle {
    fn default() -> Self {
        Self::new()
    }
}

#[allow(dead_code)] // async cancellation API for callers that keep a handle
impl CancelHandle {
    pub(crate) fn new() -> Self {
        Self {
            entry: Arc::new(InFlight::new()),
        }
    }

    /// Requests cancellation; the exchange resolves with
    /// [`McpError::Cancelled`].
    pub(crate) fn cancel(&self) {
        self.entry.cancel();
    }
}

impl fmt::Debug for CancelHandle {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("CancelHandle(..)")
    }
}

struct GuardedInner {
    endpoint: Endpoint,
    url: Url,
    client: tokio::sync::Mutex<Option<Client>>,
}

/// Constrained HTTPS client for side-channel MCP HTTP traffic such as OAuth
/// metadata, registration, token and revocation requests.
///
/// It reuses the transport's destination policy: HTTPS is required (plain HTTP
/// is limited to explicit numeric loopback), userinfo and fragments are
/// rejected, redirects and proxies are disabled, every resolved address is
/// validated before the client pins it, deadlines are absolute and response
/// bodies are capped while streaming. Requests are never retried and every
/// error is a sanitized [`McpError`]. Query strings are preserved for
/// authorization-server metadata endpoints.
#[derive(Clone)]
pub(crate) struct GuardedHttp {
    inner: Arc<GuardedInner>,
}

impl fmt::Debug for GuardedHttp {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("GuardedHttp")
            .field("endpoint", &self.inner.endpoint)
            .finish()
    }
}

fn parse_guarded_url(input: &str) -> Result<(Endpoint, Url), McpError> {
    if input.is_empty() {
        return Err(McpError::Config("HTTP URL is empty".into()));
    }
    if input.len() > MAX_GUARDED_URL_BYTES {
        return Err(McpError::Config("HTTP URL is too long".into()));
    }
    if !input.bytes().all(|byte| (0x21..=0x7e).contains(&byte)) {
        return Err(McpError::Config(
            "HTTP URL contains whitespace, control or non-ASCII characters".into(),
        ));
    }
    if input.contains('\\') || input.contains('#') {
        return Err(McpError::Config(
            "HTTP URL must not contain backslash or fragment".into(),
        ));
    }
    let (base, query) = match input.split_once('?') {
        Some((base, query)) => (base, Some(query)),
        None => (input, None),
    };
    let endpoint = Endpoint::parse(base).map_err(|error| McpError::Config(error.to_string()))?;
    if endpoint.scheme == Scheme::Http && !endpoint.loopback {
        return Err(McpError::Refused(
            "plain HTTP is allowed only on explicit numeric loopback".into(),
        ));
    }
    let mut url = Url::parse(&endpoint.url())
        .map_err(|_| McpError::Config("HTTP URL could not be parsed".into()))?;
    if let Some(query) = query {
        if query.bytes().any(|byte| !(0x21..=0x7e).contains(&byte)) {
            return Err(McpError::Config(
                "HTTP URL query contains invalid characters".into(),
            ));
        }
        url.set_query(Some(query));
    }
    Ok((endpoint, url))
}

fn guarded_get_headers() -> HeaderMap {
    let mut headers = HeaderMap::new();
    let _ = headers.insert(ACCEPT, HeaderValue::from_static(CONTENT_TYPE_JSON));
    headers
}

fn guarded_post_headers(content_type: &str, extra: HeaderMap) -> Result<HeaderMap, McpError> {
    if !valid_header_value(content_type, false) {
        return Err(McpError::Config(
            "HTTP content type is not header-safe".into(),
        ));
    }
    let mut headers = GuardedHttp::base_post_headers(content_type)?;
    let mut total = content_type.len() + CONTENT_TYPE_JSON.len();
    let mut count = 2usize;
    for (name, value) in extra.iter() {
        if name == CONTENT_TYPE {
            return Err(McpError::Config(
                "HTTP content type must be supplied separately".into(),
            ));
        }
        if matches!(
            name.as_str(),
            "host"
                | "connection"
                | "content-length"
                | "transfer-encoding"
                | "upgrade"
                | "proxy-authorization"
                | "proxy-connection"
                | "te"
                | "trailer"
        ) {
            return Err(McpError::Config("HTTP header is not allowed".into()));
        }
        let text = value
            .to_str()
            .map_err(|_| McpError::Config("HTTP header value is not header-safe".into()))?;
        if !valid_header_value(text, true) {
            return Err(McpError::Config(
                "HTTP header value is not header-safe".into(),
            ));
        }
        count += 1;
        total = total
            .saturating_add(name.as_str().len())
            .saturating_add(text.len());
        if count > MAX_GUARDED_HEADERS || total > MAX_GUARDED_HEADER_BYTES {
            return Err(McpError::Config(
                "HTTP headers exceed the allowed bounds".into(),
            ));
        }
        let _ = headers.insert(name.clone(), value.clone());
    }
    Ok(headers)
}

impl GuardedHttp {
    fn base_post_headers(content_type: &str) -> Result<HeaderMap, McpError> {
        let mut headers = HeaderMap::new();
        let value = HeaderValue::from_str(content_type)
            .map_err(|_| McpError::Config("HTTP content type is not header-safe".into()))?;
        let _ = headers.insert(CONTENT_TYPE, value);
        let _ = headers.insert(ACCEPT, HeaderValue::from_static(CONTENT_TYPE_JSON));
        Ok(headers)
    }

    /// Validate one absolute URL for constrained side-channel use.
    pub(crate) fn new(url: &str) -> Result<Self, McpError> {
        let (endpoint, url) = parse_guarded_url(url)?;
        Ok(Self {
            inner: Arc::new(GuardedInner {
                endpoint,
                url,
                client: tokio::sync::Mutex::new(None),
            }),
        })
    }

    async fn client(&self, deadline: Instant, cancel: Cancel<'_>) -> Result<Client, McpError> {
        let acquire = self.inner.client.lock();
        tokio::pin!(acquire);
        let mut guard = tokio::select! {
            biased;
            () = cancelled_signal(cancel) => return Err(McpError::Cancelled),
            () = sleep_until(deadline) => return Err(McpError::Timeout),
            guard = &mut acquire => guard,
        };
        if let Some(client) = guard.as_ref() {
            return Ok(client.clone());
        }
        let built = pinned_client(&self.inner.endpoint, deadline, cancel).await?;
        *guard = Some(built.clone());
        Ok(built)
    }

    async fn exchange(
        &self,
        method: reqwest::Method,
        headers: HeaderMap,
        body: Option<Vec<u8>>,
        deadline: Instant,
        max_bytes: usize,
        cancel: Cancel<'_>,
    ) -> Result<HttpReply, McpError> {
        if cancel.is_cancelled() {
            return Err(McpError::Cancelled);
        }
        if Instant::now() >= deadline {
            return Err(McpError::Timeout);
        }
        let client = self.client(deadline, cancel).await?;
        let mut builder = client
            .request(method, self.inner.url.clone())
            .headers(headers);
        if let Some(body) = body {
            builder = builder.body(body);
        }
        let send = builder.send();
        tokio::pin!(send);
        let mut response = match tokio::select! {
            biased;
            () = cancelled_signal(cancel) => return Err(McpError::Cancelled),
            () = sleep_until(deadline) => return Err(McpError::Timeout),
            result = &mut send => result,
        } {
            Ok(response) => response,
            Err(error) => return Err(classify_send_error(&error)),
        };
        if response.status().is_redirection() {
            return Err(McpError::Refused("HTTP redirect was refused".into()));
        }
        let status = response.status().as_u16();
        let headers = response.headers().clone();
        let body = read_body(&mut response, deadline, cancel, max_bytes, max_bytes).await?;
        Ok(HttpReply {
            status,
            headers,
            body,
        })
    }

    /// GET one bounded response. Redirects are refused, the absolute
    /// `deadline` covers connect, headers and body, and `max_bytes` is enforced
    /// while streaming.
    #[allow(dead_code)] // async counterpart to blocking_get
    pub(crate) fn get(
        &self,
        deadline: Instant,
        max_bytes: usize,
        cancel: Option<&CancelHandle>,
    ) -> BoxFuture<'_, Result<HttpReply, McpError>> {
        let this = self.clone();
        let cancel = cancel.cloned();
        Box::pin(async move {
            let cancel = match &cancel {
                Some(handle) => Cancel::InFlight(handle.entry.as_ref()),
                None => Cancel::None,
            };
            this.exchange(
                reqwest::Method::GET,
                guarded_get_headers(),
                None,
                deadline,
                max_bytes,
                cancel,
            )
            .await
        })
    }

    /// POST `body` with `content_type` and caller-supplied safe headers. Same
    /// policy as [`GuardedHttp::get`].
    #[allow(dead_code)] // async counterpart to blocking_post
    pub(crate) fn post(
        &self,
        content_type: &str,
        body: Vec<u8>,
        headers: HeaderMap,
        deadline: Instant,
        max_bytes: usize,
        cancel: Option<&CancelHandle>,
    ) -> BoxFuture<'_, Result<HttpReply, McpError>> {
        let this = self.clone();
        let cancel = cancel.cloned();
        let content_type = content_type.to_owned();
        Box::pin(async move {
            let headers = guarded_post_headers(&content_type, headers)?;
            let cancel = match &cancel {
                Some(handle) => Cancel::InFlight(handle.entry.as_ref()),
                None => Cancel::None,
            };
            this.exchange(
                reqwest::Method::POST,
                headers,
                Some(body),
                deadline,
                max_bytes,
                cancel,
            )
            .await
        })
    }

    /// Blocking GET for synchronous callers (OAuth login and refresh).
    ///
    /// Safe to call from inside a Tokio runtime: the exchange runs on a scoped
    /// worker thread with its own runtime. The caller should still avoid
    /// blocking a render or single-worker executor thread.
    pub(crate) fn blocking_get(
        &self,
        deadline: Instant,
        max_bytes: usize,
        cancel: &AtomicBool,
    ) -> Result<HttpReply, McpError> {
        let this = self.clone();
        run_blocking(async move {
            this.exchange(
                reqwest::Method::GET,
                guarded_get_headers(),
                None,
                deadline,
                max_bytes,
                Cancel::Flag(cancel),
            )
            .await
        })
    }

    /// Blocking POST with the same policy as [`GuardedHttp::blocking_get`].
    pub(crate) fn blocking_post(
        &self,
        content_type: &str,
        body: Vec<u8>,
        headers: HeaderMap,
        deadline: Instant,
        max_bytes: usize,
        cancel: &AtomicBool,
    ) -> Result<HttpReply, McpError> {
        let headers = guarded_post_headers(content_type, headers)?;
        let this = self.clone();
        run_blocking(async move {
            this.exchange(
                reqwest::Method::POST,
                headers,
                Some(body),
                deadline,
                max_bytes,
                Cancel::Flag(cancel),
            )
            .await
        })
    }
}

fn run_blocking<F>(future: F) -> F::Output
where
    F: std::future::Future + Send,
    F::Output: Send,
{
    if tokio::runtime::Handle::try_current().is_ok() {
        std::thread::scope(|scope| {
            match scope
                .spawn(|| {
                    let runtime = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                        .expect("guarded HTTP worker runtime");
                    runtime.block_on(future)
                })
                .join()
            {
                Ok(output) => output,
                Err(_) => panic!("guarded HTTP worker thread panicked"),
            }
        })
    } else {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("guarded HTTP runtime");
        runtime.block_on(future)
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::mcp::protocol::{
        McpSession, ProtocolPreference, RouteMeta, RpcNotification, SessionConfig, ToolFilter,
    };
    use reqwest::header::AUTHORIZATION;
    use serde_json::json;
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::sync::atomic::AtomicUsize;
    use std::thread::{self, JoinHandle};

    #[derive(Clone, Debug)]
    struct Recorded {
        method: String,
        path: String,
        headers: Vec<(String, String)>,
        body: Vec<u8>,
    }

    impl Recorded {
        fn header(&self, name: &str) -> Option<&str> {
            self.headers
                .iter()
                .find(|(key, _)| key.eq_ignore_ascii_case(name))
                .map(|(_, value)| value.as_str())
        }

        fn header_values(&self, name: &str) -> Vec<&str> {
            self.headers
                .iter()
                .filter(|(key, _)| key.eq_ignore_ascii_case(name))
                .map(|(_, value)| value.as_str())
                .collect()
        }

        fn json(&self) -> Value {
            serde_json::from_slice(&self.body).expect("JSON request body")
        }
    }

    type Handler = dyn Fn(&Recorded, &mut TcpStream, &AtomicBool) + Send + Sync + 'static;

    struct Peer {
        addr: SocketAddr,
        log: Arc<Mutex<Vec<Recorded>>>,
        stop: Arc<AtomicBool>,
        accept: Option<JoinHandle<()>>,
        workers: Arc<Mutex<Vec<JoinHandle<()>>>>,
    }

    impl Peer {
        fn start(
            handler: impl Fn(&Recorded, &mut TcpStream, &AtomicBool) + Send + Sync + 'static,
        ) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").expect("bind peer");
            listener
                .set_nonblocking(true)
                .expect("nonblocking listener");
            let addr = listener.local_addr().expect("peer address");
            let log: Arc<Mutex<Vec<Recorded>>> = Arc::new(Mutex::new(Vec::new()));
            let stop = Arc::new(AtomicBool::new(false));
            let workers: Arc<Mutex<Vec<JoinHandle<()>>>> = Arc::new(Mutex::new(Vec::new()));
            let handler: Arc<Handler> = Arc::new(handler);
            let accept = {
                let log = log.clone();
                let stop = stop.clone();
                let workers = workers.clone();
                thread::spawn(move || {
                    while !stop.load(Ordering::Acquire) {
                        match listener.accept() {
                            Ok((mut stream, _)) => {
                                let log = log.clone();
                                let stop = stop.clone();
                                let handler = handler.clone();
                                let handle = thread::spawn(move || {
                                    let _ = stream.set_nonblocking(false);
                                    let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
                                    let _ = stream.set_write_timeout(Some(Duration::from_secs(3)));
                                    if let Some(recorded) = read_request(&mut stream) {
                                        log.lock()
                                            .unwrap_or_else(|poison| poison.into_inner())
                                            .push(recorded.clone());
                                        handler(&recorded, &mut stream, &stop);
                                    }
                                    let _ = stream.flush();
                                    let _ = stream.shutdown(std::net::Shutdown::Both);
                                });
                                workers
                                    .lock()
                                    .unwrap_or_else(|poison| poison.into_inner())
                                    .push(handle);
                            }
                            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                                thread::sleep(Duration::from_millis(2));
                            }
                            Err(_) => break,
                        }
                    }
                })
            };
            Self {
                addr,
                log,
                stop,
                accept: Some(accept),
                workers,
            }
        }

        fn url(&self, path: &str) -> String {
            format!("http://127.0.0.1:{}{path}", self.addr.port())
        }

        fn requests(&self) -> Vec<Recorded> {
            self.log
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .clone()
        }

        fn wait_requests(&self, count: usize, timeout: Duration) -> Vec<Recorded> {
            let start = Instant::now();
            loop {
                let requests = self.requests();
                if requests.len() >= count || start.elapsed() > timeout {
                    return requests;
                }
                thread::sleep(Duration::from_millis(5));
            }
        }
    }

    impl Drop for Peer {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Release);
            if let Some(handle) = self.accept.take() {
                let _ = handle.join();
            }
            let workers: Vec<JoinHandle<()>> = self
                .workers
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .drain(..)
                .collect();
            for handle in workers {
                let _ = handle.join();
            }
        }
    }

    fn find_subsequence(haystack: &[u8], needle: &[u8]) -> Option<usize> {
        haystack
            .windows(needle.len())
            .position(|window| window == needle)
    }

    fn read_request(stream: &mut TcpStream) -> Option<Recorded> {
        let mut buffer = Vec::new();
        let mut chunk = [0u8; 2048];
        let header_end;
        loop {
            let read = stream.read(&mut chunk).ok()?;
            if read == 0 {
                return None;
            }
            buffer.extend_from_slice(&chunk[..read]);
            if let Some(index) = find_subsequence(&buffer, b"\r\n\r\n") {
                header_end = index + 4;
                break;
            }
            if buffer.len() > 64 * 1024 {
                return None;
            }
        }
        let head = String::from_utf8_lossy(&buffer[..header_end]).to_string();
        let mut lines = head.split("\r\n");
        let request_line = lines.next()?;
        let mut parts = request_line.split_whitespace();
        let method = parts.next()?.to_owned();
        let path = parts.next()?.to_owned();
        let mut headers = Vec::new();
        let mut content_length = 0usize;
        for line in lines {
            if line.is_empty() {
                continue;
            }
            if let Some((name, value)) = line.split_once(':') {
                let value = value.trim();
                if name.eq_ignore_ascii_case("content-length") {
                    content_length = value.parse().unwrap_or(0);
                }
                headers.push((name.to_ascii_lowercase(), value.to_owned()));
            }
        }
        let mut body = buffer[header_end..].to_vec();
        while body.len() < content_length {
            let read = stream.read(&mut chunk).ok()?;
            if read == 0 {
                break;
            }
            body.extend_from_slice(&chunk[..read]);
        }
        body.truncate(content_length);
        Some(Recorded {
            method,
            path,
            headers,
            body,
        })
    }

    fn write_http(stream: &mut TcpStream, status: u16, headers: &[(&str, &str)], body: &[u8]) {
        let reason = match status {
            200 => "OK",
            202 => "Accepted",
            302 => "Found",
            400 => "Bad Request",
            401 => "Unauthorized",
            403 => "Forbidden",
            404 => "Not Found",
            405 => "Method Not Allowed",
            500 => "Internal Server Error",
            _ => "Status",
        };
        let mut head = format!(
            "HTTP/1.1 {status} {reason}\r\nContent-Length: {}\r\nConnection: close\r\n",
            body.len()
        );
        for (name, value) in headers {
            head.push_str(&format!("{name}: {value}\r\n"));
        }
        head.push_str("\r\n");
        let _ = stream.write_all(head.as_bytes());
        let _ = stream.write_all(body);
        let _ = stream.flush();
    }

    fn json_response(stream: &mut TcpStream, status: u16, value: &Value) {
        let body = serde_json::to_string(value).expect("serialize response");
        write_http(
            stream,
            status,
            &[("Content-Type", "application/json")],
            body.as_bytes(),
        );
    }

    fn sse_start(stream: &mut TcpStream, extra: &[(&str, &str)]) {
        let mut head = String::from(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n",
        );
        for (name, value) in extra {
            head.push_str(&format!("{name}: {value}\r\n"));
        }
        head.push_str("\r\n");
        let _ = stream.write_all(head.as_bytes());
        let _ = stream.flush();
    }

    fn request_id(recorded: &Recorded) -> u64 {
        recorded
            .json()
            .get("id")
            .and_then(Value::as_u64)
            .expect("numeric request id")
    }

    fn ok_result(stream: &mut TcpStream, recorded: &Recorded, result: Value) {
        json_response(
            stream,
            200,
            &json!({"jsonrpc": "2.0", "id": request_id(recorded), "result": result}),
        );
    }

    fn error_reply(
        stream: &mut TcpStream,
        status: u16,
        recorded: &Recorded,
        code: i32,
        message: &str,
    ) {
        json_response(
            stream,
            status,
            &json!({
                "jsonrpc": "2.0",
                "id": request_id(recorded),
                "error": {"code": code, "message": message}
            }),
        );
    }

    fn sleep_polling(duration: Duration, stop: &AtomicBool) {
        let start = Instant::now();
        while start.elapsed() < duration && !stop.load(Ordering::Acquire) {
            thread::sleep(Duration::from_millis(5));
        }
    }

    fn run<F: std::future::Future>(future: F) -> F::Output {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("test runtime")
            .block_on(future)
    }

    fn transport(url: &str, token: Option<&str>) -> Arc<dyn Transport> {
        let config = HttpConfig::new("test", url, token.map(str::to_owned)).expect("valid config");
        spawn(config).expect("transport")
    }

    /// Test-only constructor that installs a bearer token for an http loopback
    /// fixture, bypassing the configuration policy that restricts authenticated
    /// endpoints to HTTPS. Used to exercise the authenticated wire mechanics
    /// (Authorization header, scrubbing) against local scripted peers.
    fn transport_with_token(url: &str, token: &str) -> Arc<dyn Transport> {
        let endpoint = Endpoint::parse(url).expect("endpoint");
        let base_url = Url::parse(&endpoint.url()).expect("url");
        Arc::new(HttpTransport {
            inner: Arc::new(Inner {
                endpoint,
                base_url,
                token: Some(Token(token.to_owned())),
                source: None,
                auth_header: HeaderName::from_static("authorization"),
                auth_prefix: DEFAULT_AUTH_PREFIX.to_owned(),
                headers: Vec::new(),
                client: tokio::sync::Mutex::new(None),
                session: Mutex::new(LegacySession::default()),
                closed: AtomicBool::new(false),
                cancelled: Mutex::new(BTreeSet::new()),
                in_flight: Arc::new(Mutex::new(HashMap::new())),
                notifications: Mutex::new(NotificationQueue::new()),
                known_secrets: Mutex::new(Vec::new()),
            }),
        })
    }

    /// Test-only constructor that installs a per-request credential source for
    /// an http loopback fixture, bypassing the policy that authenticated
    /// endpoints use HTTPS.
    fn transport_with_source(url: &str, source: Arc<dyn TokenSource>) -> Arc<dyn Transport> {
        let endpoint = Endpoint::parse(url).expect("endpoint");
        let base_url = Url::parse(&endpoint.url()).expect("url");
        Arc::new(HttpTransport {
            inner: Arc::new(Inner {
                endpoint,
                base_url,
                token: None,
                source: Some(source),
                auth_header: HeaderName::from_static("authorization"),
                auth_prefix: DEFAULT_AUTH_PREFIX.to_owned(),
                headers: Vec::new(),
                client: tokio::sync::Mutex::new(None),
                session: Mutex::new(LegacySession::default()),
                closed: AtomicBool::new(false),
                cancelled: Mutex::new(BTreeSet::new()),
                in_flight: Arc::new(Mutex::new(HashMap::new())),
                notifications: Mutex::new(NotificationQueue::new()),
                known_secrets: Mutex::new(Vec::new()),
            }),
        })
    }

    #[allow(clippy::type_complexity)]
    struct ClosureSource {
        resolve: Box<dyn Fn() -> Result<Option<String>, String> + Send + Sync>,
        unauthorized: Box<dyn Fn(&str) -> Result<Option<String>, String> + Send + Sync>,
    }

    impl TokenSource for ClosureSource {
        fn resolve(&self) -> Result<Option<String>, String> {
            (self.resolve)()
        }

        fn unauthorized(&self, failed_token: &str) -> Result<Option<String>, String> {
            (self.unauthorized)(failed_token)
        }
    }

    fn source_from_closures(
        resolve: impl Fn() -> Result<Option<String>, String> + Send + Sync + 'static,
        unauthorized: impl Fn(&str) -> Result<Option<String>, String> + Send + Sync + 'static,
    ) -> Arc<dyn TokenSource> {
        Arc::new(ClosureSource {
            resolve: Box::new(resolve),
            unauthorized: Box::new(unauthorized),
        })
    }

    fn wire(
        id: u64,
        mode: ProtocolMode,
        method: &str,
        params: Option<Value>,
        millis: u64,
    ) -> WireRequest {
        WireRequest {
            id,
            method: method.to_owned(),
            params,
            route: RouteMeta::plain(mode),
            deadline: Instant::now() + Duration::from_millis(millis),
        }
    }

    fn modern_params() -> Value {
        json!({"name": "search", "arguments": {"query": "rust"}, "_meta": {"io.modelcontextprotocol/protocolVersion": "2026-07-28"}})
    }

    struct EnvGuard {
        name: String,
        previous: Option<String>,
    }

    impl EnvGuard {
        fn set(name: &str, value: &str) -> Self {
            let previous = std::env::var(name).ok();
            // SAFETY: tests use unique variable names and restore them on drop.
            unsafe { std::env::set_var(name, value) };
            Self {
                name: name.to_owned(),
                previous,
            }
        }
    }

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            // SAFETY: restores the previous value captured in `set`.
            unsafe {
                if let Some(previous) = &self.previous {
                    std::env::set_var(&self.name, previous);
                } else {
                    std::env::remove_var(&self.name);
                }
            }
        }
    }

    #[test]
    fn address_policy_rejects_non_public_and_mapped_ranges() {
        for public in [
            "93.184.216.34",
            "8.8.8.8",
            "2606:4700:4700::1111",
            "::ffff:8.8.8.8",
        ] {
            assert!(is_public_ip(public.parse().unwrap()), "{public}");
        }
        for private in [
            "0.0.0.0",
            "10.0.0.1",
            "100.64.0.1",
            "127.0.0.1",
            "169.254.1.1",
            "172.16.0.1",
            "172.31.255.255",
            "192.0.0.1",
            "192.0.2.1",
            "192.88.99.1",
            "192.168.1.1",
            "198.18.0.1",
            "198.51.100.1",
            "203.0.113.1",
            "224.0.0.1",
            "255.255.255.255",
            "::",
            "::1",
            "fc00::1",
            "fe80::1",
            "ff02::1",
            "2001:db8::1",
            "64:ff9b::8.8.8.8",
            "::ffff:10.0.0.1",
            "::ffff:127.0.0.1",
        ] {
            assert!(!is_public_ip(private.parse().unwrap()), "{private}");
        }
        let loopback = Endpoint::parse("http://127.0.0.1:8080/mcp").unwrap();
        assert!(loopback.loopback);
        assert!(
            validate_resolved_addresses(&loopback, &["127.0.0.1:8080".parse().unwrap()]).is_ok()
        );
        assert!(
            validate_resolved_addresses(&loopback, &["10.0.0.1:8080".parse().unwrap()]).is_err()
        );
        let remote = Endpoint::parse("https://example.org/mcp").unwrap();
        assert!(
            validate_resolved_addresses(&remote, &["93.184.216.34:443".parse().unwrap()]).is_ok()
        );
        assert!(matches!(
            validate_resolved_addresses(&remote, &["127.0.0.1:443".parse().unwrap()]),
            Err(McpError::Refused(_))
        ));
        assert!(matches!(
            validate_resolved_addresses(
                &remote,
                &[
                    "93.184.216.34:443".parse().unwrap(),
                    "10.0.0.2:443".parse().unwrap()
                ]
            ),
            Err(McpError::Refused(_))
        ));
        assert!(matches!(
            validate_resolved_addresses(&remote, &[]),
            Err(McpError::Transport(_))
        ));
        let ipv6 = Endpoint::parse("http://[::1]:9000/mcp").unwrap();
        assert!(ipv6.loopback);
    }

    #[test]
    fn config_helpers_never_expose_credentials() {
        let token_name = "NEXI_HTTP_CFG_TOKEN_T1";
        let _token = EnvGuard::set(token_name, "canary-bearer-value-123");
        let auth = Auth::new_bearer_env(token_name).unwrap();
        let text = destination("https://example.org/mcp", &auth).unwrap();
        assert_eq!(
            text,
            "https://example.org/mcp (bearer_env NEXI_HTTP_CFG_TOKEN_T1)"
        );
        assert!(!text.contains("canary-bearer-value-123"));
        assert!(credential_problem(&auth).is_none());
        assert_eq!(secrets(&auth), vec!["canary-bearer-value-123".to_owned()]);

        let missing = Auth::new_bearer_env("NEXI_HTTP_CFG_MISSING_T1").unwrap();
        assert!(
            credential_problem(&missing)
                .unwrap()
                .contains("missing credential")
        );
        assert!(secrets(&missing).is_empty());

        let blank_name = "NEXI_HTTP_CFG_BLANK_T1";
        let _blank = EnvGuard::set(blank_name, "   ");
        let blank = Auth::new_bearer_env(blank_name).unwrap();
        assert!(credential_problem(&blank).unwrap().contains("blank"));

        let invalid_name = "NEXI_HTTP_CFG_INVALID_T1";
        let _invalid = EnvGuard::set(invalid_name, "bad token with space");
        let invalid = Auth::new_bearer_env(invalid_name).unwrap();
        let problem = credential_problem(&invalid).unwrap();
        assert!(problem.contains("invalid credential"));
        assert!(!problem.contains("bad token"));
        assert!(secrets(&invalid).is_empty());

        // Plain HTTP loopback accepts authenticated configs; remote HTTP stays refused.
        assert_eq!(
            destination("http://127.0.0.1:9/mcp", &auth).unwrap(),
            "http://127.0.0.1:9/mcp (bearer_env NEXI_HTTP_CFG_TOKEN_T1)"
        );
        assert_eq!(
            destination("http://127.0.0.1:9/mcp", &Auth::None).unwrap(),
            "http://127.0.0.1:9/mcp (anonymous)"
        );
        assert!(HttpConfig::new("s", "http://127.0.0.1:9/mcp", Some("tok".into())).is_ok());
        assert!(matches!(
            HttpConfig::new("s", "http://example.org/mcp", None),
            Err(McpError::Config(_))
        ));
        assert!(matches!(
            HttpConfig::new("s", "https://example.org/mcp", Some("bad token".into())),
            Err(McpError::Credential(_))
        ));
        let parsed = Endpoint::parse("https://example.org/mcp").unwrap();
        let mut mismatch = parsed.clone();
        mismatch.path = "/other".to_owned();
        assert!(matches!(
            HttpConfig::from_parts(
                "s".to_owned(),
                "https://example.org/mcp".to_owned(),
                mismatch,
                None,
                None
            ),
            Err(McpError::Config(_))
        ));
    }

    #[test]
    fn sse_parser_handles_comments_multiline_split_utf8_and_crlf() {
        let mut parser = SseParser::new();
        let mut events = Vec::new();
        let bytes = b"\xef\xbb\xbf: keep-alive\r\n\r\ndata: \r\n\r\n";
        parser.push(&bytes[..4], &mut events).unwrap();
        parser.push(&bytes[4..], &mut events).unwrap();
        assert!(events.iter().all(|event| event.data.is_empty()));
        assert!(events.iter().all(|event| event.complete));
        events.clear();

        parser
            .push(b"event: message\ndata: {\"text\":\"", &mut events)
            .unwrap();
        let text = "世界".as_bytes();
        parser.push(&text[..1], &mut events).unwrap();
        parser.push(&text[1..], &mut events).unwrap();
        parser.push(b"\"}\ndata: tail\n\n", &mut events).unwrap();
        assert_eq!(events.len(), 1);
        assert!(events[0].complete);
        assert_eq!(
            String::from_utf8(events[0].data.clone()).unwrap(),
            "{\"text\":\"世界\"}\ntail"
        );
        events.clear();

        parser
            .push(b"data: {\"a\":1}\r\rdata: {\"b\":2}", &mut events)
            .unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(
            String::from_utf8(events[0].data.clone()).unwrap(),
            "{\"a\":1}"
        );
        events.clear();
        parser.finish(&mut events).unwrap();
        assert_eq!(events.len(), 1);
        assert!(!events[0].complete);
        assert_eq!(
            String::from_utf8(events[0].data.clone()).unwrap(),
            "{\"b\":2}"
        );

        let mut parser = SseParser::new();
        let mut events = Vec::new();
        let huge = format!("data: {}\n\n", "x".repeat(MAX_FRAME_BYTES + 1));
        assert!(matches!(
            parser.push(huge.as_bytes(), &mut events),
            Err(McpError::Budget(_))
        ));
        let mut parser = SseParser::new();
        assert!(matches!(
            parser.push(b"data: \xff\n\n", &mut events),
            Err(McpError::ProtocolViolation(_))
        ));
    }

    #[test]
    fn modern_request_headers_are_metadata_and_token_is_scrubbed() {
        let peer = Peer::start(|recorded, stream, _stop| {
            let id = request_id(recorded);
            let body = recorded.json();
            let query = body["params"]["arguments"]["query"].as_str().unwrap_or("");
            json_response(
                stream,
                200,
                &json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {
                        "content": [{"type": "text", "text": format!("echo canary-token-xyz {query}")}],
                        "isError": false
                    }
                }),
            );
        });
        let peer_url = peer.url("/mcp");
        let client = transport_with_token(&peer_url, "canary-token-xyz");
        let route = RouteMeta {
            mode: ProtocolMode::Modern,
            mcp_name_header: Some("=?base64?c2VhcmNo?=".to_owned()),
            param_headers: vec![
                ("Mcp-Param-Region".to_owned(), "us-west1".to_owned()),
                ("mcp-param-Note".to_owned(), "=?base64?YSBi?=".to_owned()),
            ],
        };
        let request = WireRequest {
            id: 7,
            method: "tools/call".to_owned(),
            params: Some(modern_params()),
            route,
            deadline: Instant::now() + Duration::from_secs(2),
        };
        let response = run(client.request(request)).expect("modern response");
        assert_eq!(response.id, 7);
        let RpcPayload::Result(result) = response.payload else {
            panic!("expected result");
        };
        let text = result["content"][0]["text"].as_str().unwrap();
        assert!(text.contains("[redacted]"));
        assert!(text.contains("rust"));
        assert!(!text.contains("canary-token-xyz"));

        let requests = peer.requests();
        assert_eq!(requests.len(), 1);
        let recorded = &requests[0];
        assert_eq!(recorded.method, "POST");
        assert_eq!(recorded.path, "/mcp");
        assert_eq!(
            recorded.header("accept"),
            Some("application/json, text/event-stream")
        );
        assert_eq!(recorded.header("content-type"), Some("application/json"));
        assert_eq!(recorded.header("mcp-protocol-version"), Some("2026-07-28"));
        assert_eq!(recorded.header("mcp-method"), Some("tools/call"));
        assert_eq!(recorded.header("mcp-name"), Some("=?base64?c2VhcmNo?="));
        assert_eq!(recorded.header("mcp-param-region"), Some("us-west1"));
        assert_eq!(recorded.header("mcp-param-note"), Some("=?base64?YSBi?="));
        assert_eq!(
            recorded.header("authorization"),
            Some("Bearer canary-token-xyz")
        );
        assert_eq!(
            recorded.header_values("authorization").len(),
            1,
            "exactly one Authorization header is sent"
        );
        assert_eq!(
            recorded.header_values("mcp-protocol-version").len(),
            1,
            "the version header is sent once"
        );
        assert!(recorded.header("mcp-session-id").is_none());
        assert!(recorded.header("last-event-id").is_none());
        let body = recorded.json();
        assert_eq!(body["jsonrpc"], "2.0");
        assert_eq!(body["id"], 7);
        assert_eq!(body["method"], "tools/call");
        assert_eq!(body["params"], modern_params());
        assert!(!recorded.method.eq_ignore_ascii_case("GET"));
    }

    #[test]
    fn anonymous_request_sends_no_authorization_header() {
        let peer = Peer::start(|recorded, stream, _stop| {
            ok_result(stream, recorded, json!({"ok": true}));
        });
        let peer_url = peer.url("/mcp");
        let client = transport(&peer_url, None);
        let request = wire(1, ProtocolMode::Modern, "tools/list", None, 2000);
        let response = run(client.request(request)).expect("response");
        assert!(matches!(response.payload, RpcPayload::Result(_)));
        let requests = peer.requests();
        assert_eq!(requests.len(), 1);
        assert!(requests[0].header("authorization").is_none());
        assert_eq!(requests[0].header("mcp-method"), Some("tools/list"));
        assert!(requests[0].header("mcp-name").is_none());
    }

    #[test]
    fn route_headers_reject_injection_before_any_network_call() {
        let peer = Peer::start(|recorded, stream, _stop| {
            ok_result(stream, recorded, json!({}));
        });
        let peer_url = peer.url("/mcp");
        let client = transport(&peer_url, None);
        let cases: Vec<(String, RouteMeta)> = vec![
            (
                "tools/call".to_owned(),
                RouteMeta {
                    mode: ProtocolMode::Modern,
                    mcp_name_header: Some("bad\r\nX-Injected: 1".to_owned()),
                    param_headers: Vec::new(),
                },
            ),
            (
                "tools/call".to_owned(),
                RouteMeta {
                    mode: ProtocolMode::Modern,
                    mcp_name_header: Some(" padded ".to_owned()),
                    param_headers: Vec::new(),
                },
            ),
            (
                "tools/call".to_owned(),
                RouteMeta {
                    mode: ProtocolMode::Modern,
                    mcp_name_header: None,
                    param_headers: vec![("X-Injected".to_owned(), "1".to_owned())],
                },
            ),
            (
                "tools/call".to_owned(),
                RouteMeta {
                    mode: ProtocolMode::Modern,
                    mcp_name_header: None,
                    param_headers: vec![
                        ("Mcp-Param-A".to_owned(), "1".to_owned()),
                        ("mcp-param-a".to_owned(), "2".to_owned()),
                    ],
                },
            ),
            (
                "tools/call".to_owned(),
                RouteMeta {
                    mode: ProtocolMode::Modern,
                    mcp_name_header: None,
                    param_headers: vec![("Mcp-Param-Ab".to_owned(), "bad\nvalue".to_owned())],
                },
            ),
            (
                "tools\r\ncall".to_owned(),
                RouteMeta::plain(ProtocolMode::Modern),
            ),
        ];
        for (index, (method, route)) in cases.into_iter().enumerate() {
            let request = WireRequest {
                id: 10 + index as u64,
                method,
                params: Some(modern_params()),
                route,
                deadline: Instant::now() + Duration::from_secs(1),
            };
            let error = run(client.request(request)).expect_err("invalid route header");
            assert!(
                matches!(error, McpError::ProtocolViolation(_)),
                "case {index}: {error:?}"
            );
        }
        thread::sleep(Duration::from_millis(30));
        assert!(peer.requests().is_empty());
    }

    #[test]
    fn auth_and_redirect_statuses_are_mapped_without_retry() {
        let unauthorized = Peer::start(|_recorded, stream, _stop| {
            write_http(
                stream,
                401,
                &[
                    ("Content-Type", "application/json"),
                    ("WWW-Authenticate", "Bearer"),
                ],
                b"{\"error\":\"nope\"}",
            );
        });
        let unauthorized_url = unauthorized.url("/mcp");
        let client = transport_with_token(&unauthorized_url, "token-abc");
        let error = run(client.request(wire(1, ProtocolMode::Modern, "tools/list", None, 2000)))
            .expect_err("401");
        assert!(matches!(error, McpError::AuthRequired));
        thread::sleep(Duration::from_millis(30));
        let requests = unauthorized.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(
            requests[0].header("authorization"),
            Some("Bearer token-abc")
        );

        let forbidden = Peer::start(|_recorded, stream, _stop| {
            write_http(stream, 403, &[], b"");
        });
        let forbidden_url = forbidden.url("/mcp");
        let client = transport(&forbidden_url, None);
        let error = run(client.request(wire(1, ProtocolMode::Modern, "tools/list", None, 2000)))
            .expect_err("403");
        assert!(matches!(error, McpError::InsufficientPermission));
        thread::sleep(Duration::from_millis(30));
        assert_eq!(forbidden.requests().len(), 1);

        let redirect = Peer::start(|_recorded, stream, _stop| {
            write_http(
                stream,
                302,
                &[("Location", "http://127.0.0.1:1/other")],
                b"",
            );
        });
        let redirect_url = redirect.url("/mcp");
        let client = transport(&redirect_url, None);
        let error = run(client.request(wire(1, ProtocolMode::Modern, "tools/list", None, 2000)))
            .expect_err("302");
        assert!(matches!(error, McpError::Refused(_)));
        thread::sleep(Duration::from_millis(30));
        let requests = redirect.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].path, "/mcp");
    }

    #[test]
    fn http_400_classification_follows_contract() {
        let canary = "canary-400-secret";
        let cases: Vec<(&str, Option<Value>)> = vec![
            ("empty", None),
            ("plain", Some(json!({"text": "not json"}))),
            (
                "method-not-found",
                Some(
                    json!({"jsonrpc": "2.0", "id": 5, "error": {"code": -32601, "message": "nope"}}),
                ),
            ),
            (
                "modern-version",
                Some(
                    json!({"jsonrpc": "2.0", "id": 5, "error": {"code": -32022, "message": format!("unsupported {canary}"), "data": {"supported": ["2025-11-25"], "echo": canary}}}),
                ),
            ),
            (
                "modern-header",
                Some(
                    json!({"jsonrpc": "2.0", "id": 5, "error": {"code": -32020, "message": "header mismatch"}}),
                ),
            ),
            (
                "wrong-id-modern",
                Some(
                    json!({"jsonrpc": "2.0", "id": 999, "error": {"code": -32022, "message": "wrong id"}}),
                ),
            ),
        ];
        for (name, body) in cases {
            let body = body.clone();
            let peer = Peer::start(move |_recorded, stream, _stop| match &body {
                None => write_http(stream, 400, &[], b""),
                Some(Value::String(text)) => write_http(stream, 400, &[], text.as_bytes()),
                Some(Value::Object(map)) if map.contains_key("text") => write_http(
                    stream,
                    400,
                    &[("Content-Type", "text/plain")],
                    map["text"].as_str().unwrap_or("").as_bytes(),
                ),
                Some(value) => json_response(stream, 400, value),
            });
            let peer_url = peer.url("/mcp");
            let client = transport_with_token(&peer_url, canary);
            let outcome =
                run(client.request(wire(5, ProtocolMode::Modern, "tools/list", None, 2000)));
            match name {
                "modern-version" | "modern-header" => {
                    let response = outcome.expect("recognized modern 400");
                    assert_eq!(response.id, 5);
                    let RpcPayload::Error(error) = response.payload else {
                        panic!("expected error payload");
                    };
                    assert!(error.code == -32022 || error.code == -32020);
                    assert!(!error.message.contains(canary));
                    if let Some(data) = &error.data {
                        assert!(!data.to_string().contains(canary));
                    }
                }
                _ => {
                    let error = outcome.expect_err("legacy eligible");
                    assert!(
                        matches!(error, McpError::LegacyEligible(_)),
                        "{name}: {error:?}"
                    );
                }
            }
        }
        // Legacy mode 400 handling: a matching JSON-RPC error is returned as a
        // response payload; a blank body is legacy-eligible.
        let legacy_error = Peer::start(|recorded, stream, _stop| {
            error_reply(stream, 400, recorded, -32602, "bad params");
        });
        let legacy_url = legacy_error.url("/mcp");
        let client = transport(&legacy_url, None);
        let response = run(client.request(wire(2, ProtocolMode::Legacy, "tools/list", None, 2000)))
            .expect("legacy 400 JSON-RPC error");
        let RpcPayload::Error(error) = response.payload else {
            panic!("expected legacy error payload");
        };
        assert_eq!(error.code, -32602);
        let legacy_blank =
            Peer::start(|_recorded, stream, _stop| write_http(stream, 400, &[], b""));
        let legacy_blank_url = legacy_blank.url("/mcp");
        let client = transport(&legacy_blank_url, None);
        let error = run(client.request(wire(2, ProtocolMode::Legacy, "tools/list", None, 2000)))
            .expect_err("legacy 400 blank");
        assert!(matches!(error, McpError::LegacyEligible(_)));
    }

    #[test]
    fn non_400_statuses_parse_jsonrpc_or_map_unavailable() {
        let not_found = Peer::start(|recorded, stream, _stop| {
            error_reply(stream, 404, recorded, -32601, "method not found");
        });
        let url = not_found.url("/mcp");
        let client = transport(&url, None);
        let response = run(client.request(wire(3, ProtocolMode::Modern, "tools/list", None, 2000)))
            .expect("404 JSON-RPC error");
        assert!(matches!(response.payload, RpcPayload::Error(error) if error.code == -32601));

        let server_error = Peer::start(|recorded, stream, _stop| {
            error_reply(stream, 500, recorded, -32603, "internal");
        });
        let url = server_error.url("/mcp");
        let client = transport(&url, None);
        let response = run(client.request(wire(3, ProtocolMode::Modern, "tools/list", None, 2000)))
            .expect("500 JSON-RPC error");
        assert!(matches!(response.payload, RpcPayload::Error(error) if error.code == -32603));

        let plain_error = Peer::start(|_recorded, stream, _stop| {
            write_http(stream, 500, &[("Content-Type", "text/plain")], b"boom");
        });
        let url = plain_error.url("/mcp");
        let client = transport(&url, None);
        let error = run(client.request(wire(3, ProtocolMode::Modern, "tools/list", None, 2000)))
            .expect_err("500 plain");
        assert!(matches!(error, McpError::Unavailable(_)));
        assert!(error.detail().contains("500"));
        assert!(!error.detail().contains("boom"));
    }

    #[test]
    fn legacy_initialize_captures_session_and_propagates_headers() {
        let peer = Peer::start(|recorded, stream, _stop| {
            let body = recorded.json();
            match body["method"].as_str().unwrap_or("") {
                "initialize" => {
                    let id = request_id(recorded);
                    let result = json!({
                        "protocolVersion": "2025-11-25",
                        "capabilities": {"tools": {}},
                        "serverInfo": {"name": "legacy", "version": "1.0"}
                    });
                    let text = serde_json::to_string(
                        &json!({"jsonrpc": "2.0", "id": id, "result": result}),
                    )
                    .unwrap();
                    write_http(
                        stream,
                        200,
                        &[
                            ("Content-Type", "application/json"),
                            ("Mcp-Session-Id", "sess-abc123"),
                        ],
                        text.as_bytes(),
                    );
                }
                "notifications/initialized" => write_http(stream, 202, &[], b""),
                _ => ok_result(stream, recorded, json!({"tools": []})),
            }
        });
        let url = peer.url("/mcp");
        let client = transport_with_token(&url, "legacy-token-xyz");
        let initialize = wire(
            1,
            ProtocolMode::Legacy,
            "initialize",
            Some(json!({
                "protocolVersion": "2025-11-25",
                "capabilities": {},
                "clientInfo": {"name": "nexi", "version": "test"}
            })),
            2000,
        );
        let response = run(client.request(initialize)).expect("initialize");
        let RpcPayload::Result(result) = response.payload else {
            panic!("expected initialize result");
        };
        assert_eq!(result["protocolVersion"], "2025-11-25");

        let notification = WireNotification {
            notification: RpcNotification {
                method: "notifications/initialized".to_owned(),
                params: None,
            },
            mode: ProtocolMode::Legacy,
            deadline: Instant::now() + Duration::from_secs(2),
        };
        run(client.notify(notification)).expect("initialized acknowledgement");

        let list = wire(2, ProtocolMode::Legacy, "tools/list", None, 2000);
        let response = run(client.request(list)).expect("tools/list");
        assert_eq!(response.id, 2);

        let requests = peer.requests();
        assert_eq!(requests.len(), 3);
        let initialize_request = &requests[0];
        assert_eq!(initialize_request.json()["method"], "initialize");
        assert_eq!(
            initialize_request.header("mcp-protocol-version"),
            Some("2025-11-25")
        );
        assert!(initialize_request.header("mcp-session-id").is_none());
        assert!(initialize_request.header("mcp-method").is_none());
        assert!(initialize_request.header("mcp-name").is_none());
        assert_eq!(
            initialize_request.header("accept"),
            Some("application/json, text/event-stream")
        );
        assert_eq!(
            initialize_request.header("authorization"),
            Some("Bearer legacy-token-xyz")
        );

        let ack = &requests[1];
        assert_eq!(ack.json()["method"], "notifications/initialized");
        assert!(ack.json().get("id").is_none());
        assert_eq!(ack.header("mcp-session-id"), Some("sess-abc123"));
        assert_eq!(ack.header("mcp-protocol-version"), Some("2025-11-25"));
        assert_eq!(
            ack.header_values("mcp-session-id").len(),
            1,
            "the negotiated session header is propagated exactly once"
        );

        let list_request = &requests[2];
        assert_eq!(list_request.header("mcp-session-id"), Some("sess-abc123"));
        assert_eq!(
            list_request.header("mcp-protocol-version"),
            Some("2025-11-25")
        );
        assert!(list_request.header("mcp-method").is_none());
        assert!(list_request.header("mcp-name").is_none());
        assert_eq!(
            list_request.header_values("mcp-protocol-version").len(),
            1,
            "the version header is propagated exactly once"
        );
        assert_eq!(
            list_request.header_values("authorization").len(),
            1,
            "exactly one Authorization header is sent"
        );
        assert!(requests.iter().all(|recorded| recorded.method == "POST"));
    }

    fn legacy_initialize_peer() -> Peer {
        Peer::start(|recorded, stream, _stop| {
            let body = recorded.json();
            if body["method"] == "initialize" {
                let id = request_id(recorded);
                let result = json!({
                    "protocolVersion": "2025-11-25",
                    "capabilities": {"tools": {}},
                    "serverInfo": {"name": "legacy", "version": "1.0"}
                });
                let text =
                    serde_json::to_string(&json!({"jsonrpc": "2.0", "id": id, "result": result}))
                        .unwrap();
                write_http(
                    stream,
                    200,
                    &[
                        ("Content-Type", "application/json"),
                        ("Mcp-Session-Id", "sess-xyz"),
                    ],
                    text.as_bytes(),
                );
            } else if recorded.method == "DELETE" {
                write_http(stream, 405, &[], b"");
            } else {
                write_http(stream, 404, &[], b"");
            }
        })
    }

    #[test]
    fn legacy_session_loss_retires_and_close_deletes_session() {
        let peer = legacy_initialize_peer();
        let url = peer.url("/mcp");
        let client = transport(&url, None);
        let initialize = wire(
            1,
            ProtocolMode::Legacy,
            "initialize",
            Some(json!({
                "protocolVersion": "2025-11-25",
                "capabilities": {},
                "clientInfo": {"name": "nexi", "version": "test"}
            })),
            2000,
        );
        run(client.request(initialize)).expect("initialize");
        let error = run(client.request(wire(2, ProtocolMode::Legacy, "tools/list", None, 2000)))
            .expect_err("404 session loss");
        assert!(matches!(error, McpError::Unavailable(_)), "{error:?}");
        assert!(error.detail().contains("session was terminated"));
        assert_eq!(peer.requests().len(), 2);

        let error = run(client.request(wire(3, ProtocolMode::Legacy, "tools/list", None, 2000)))
            .expect_err("retired session");
        assert!(matches!(error, McpError::Unavailable(_)));
        thread::sleep(Duration::from_millis(30));
        assert_eq!(peer.requests().len(), 2);
        run(client.close()).expect("close");
        thread::sleep(Duration::from_millis(30));
        let requests = peer.requests();
        assert_eq!(requests.len(), 2);
        assert!(requests.iter().all(|recorded| recorded.method == "POST"));

        let peer = Peer::start(|recorded, stream, _stop| {
            if recorded.method == "DELETE" {
                write_http(stream, 405, &[], b"");
                return;
            }
            let id = request_id(recorded);
            let result = json!({
                "protocolVersion": "2025-11-25",
                "capabilities": {"tools": {}}
            });
            let text =
                serde_json::to_string(&json!({"jsonrpc": "2.0", "id": id, "result": result}))
                    .unwrap();
            write_http(
                stream,
                200,
                &[
                    ("Content-Type", "application/json"),
                    ("Mcp-Session-Id", "sess-delete"),
                ],
                text.as_bytes(),
            );
        });
        let url = peer.url("/mcp");
        let client = transport(&url, None);
        let initialize = wire(
            1,
            ProtocolMode::Legacy,
            "initialize",
            Some(json!({
                "protocolVersion": "2025-11-25",
                "capabilities": {},
                "clientInfo": {"name": "nexi", "version": "test"}
            })),
            2000,
        );
        run(client.request(initialize)).expect("initialize");
        run(client.close()).expect("close");
        run(client.close()).expect("close again");
        thread::sleep(Duration::from_millis(30));
        let requests = peer.requests();
        assert_eq!(requests.len(), 2);
        let delete = &requests[1];
        assert_eq!(delete.method, "DELETE");
        assert_eq!(delete.path, "/mcp");
        assert_eq!(delete.header("mcp-session-id"), Some("sess-delete"));
        assert_eq!(delete.header("mcp-protocol-version"), Some("2025-11-25"));
        assert!(delete.header("authorization").is_none());
        assert!(delete.body.is_empty());

        let error = run(client.request(wire(9, ProtocolMode::Legacy, "tools/list", None, 2000)))
            .expect_err("closed transport");
        assert!(matches!(error, McpError::Unavailable(_)));
        assert_eq!(peer.requests().len(), 2);
    }

    #[test]
    fn legacy_invalid_or_duplicate_session_header_is_rejected() {
        let cases: Vec<Vec<(&'static str, &'static str)>> = vec![
            vec![("Mcp-Session-Id", "bad sess")],
            vec![("Mcp-Session-Id", "sess-a"), ("Mcp-Session-Id", "sess-b")],
            vec![("Mcp-Session-Id", "")],
            vec![("Mcp-Session-Id", "bad\u{7f}char")],
        ];
        for (index, headers) in cases.into_iter().enumerate() {
            let headers = headers.clone();
            let peer = Peer::start(move |recorded, stream, _stop| {
                let id = request_id(recorded);
                let result = json!({
                    "protocolVersion": "2025-11-25",
                    "capabilities": {"tools": {}}
                });
                let text =
                    serde_json::to_string(&json!({"jsonrpc": "2.0", "id": id, "result": result}))
                        .unwrap();
                let mut all: Vec<(&str, &str)> = vec![("Content-Type", "application/json")];
                all.extend(headers.iter().map(|(name, value)| (*name, *value)));
                write_http(stream, 200, &all, text.as_bytes());
            });
            let url = peer.url("/mcp");
            let client = transport(&url, None);
            let initialize = wire(
                1,
                ProtocolMode::Legacy,
                "initialize",
                Some(json!({
                    "protocolVersion": "2025-11-25",
                    "capabilities": {},
                    "clientInfo": {"name": "nexi", "version": "test"}
                })),
                2000,
            );
            let error = run(client.request(initialize)).expect_err("invalid session header");
            assert!(
                matches!(error, McpError::ProtocolViolation(_)),
                "case {index}: {error:?}"
            );
        }
    }

    #[test]
    fn notification_acknowledgement_and_errors_map_cleanly() {
        let accepted = Peer::start(|recorded, stream, _stop| {
            assert_eq!(recorded.json()["method"], "custom/notify");
            assert!(recorded.json().get("id").is_none());
            write_http(stream, 202, &[], b"");
        });
        let url = accepted.url("/mcp");
        let client = transport(&url, None);
        let notification = WireNotification {
            notification: RpcNotification {
                method: "custom/notify".to_owned(),
                params: Some(json!({"value": 1})),
            },
            mode: ProtocolMode::Modern,
            deadline: Instant::now() + Duration::from_secs(2),
        };
        run(client.notify(notification)).expect("accepted notification");
        let requests = accepted.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].json()["method"], "custom/notify");
        assert!(requests[0].json().get("id").is_none());
        assert_eq!(requests[0].header("mcp-method"), Some("custom/notify"));
        assert_eq!(
            requests[0].header("mcp-protocol-version"),
            Some("2026-07-28")
        );

        let canary = "notify-canary-secret";
        let rejected = Peer::start(move |_recorded, stream, _stop| {
            let text = serde_json::to_string(&json!({
                "jsonrpc": "2.0",
                "error": {"code": -32600, "message": format!("bad {canary}")}
            }))
            .unwrap();
            write_http(
                stream,
                400,
                &[("Content-Type", "application/json")],
                text.as_bytes(),
            );
        });
        let url = rejected.url("/mcp");
        let client = transport_with_token(&url, canary);
        let notification = WireNotification {
            notification: RpcNotification {
                method: "custom/notify".to_owned(),
                params: None,
            },
            mode: ProtocolMode::Modern,
            deadline: Instant::now() + Duration::from_secs(2),
        };
        let error = run(client.notify(notification)).expect_err("rejected notification");
        match error {
            McpError::Rpc(rpc) => {
                assert_eq!(rpc.code, -32600);
                assert!(!rpc.message.contains(canary));
            }
            other => panic!("expected Rpc error, got {other:?}"),
        }

        let body_reply = Peer::start(|_recorded, stream, _stop| {
            write_http(
                stream,
                200,
                &[("Content-Type", "application/json")],
                b"{\"unexpected\":true}",
            );
        });
        let url = body_reply.url("/mcp");
        let client = transport(&url, None);
        let notification = WireNotification {
            notification: RpcNotification {
                method: "custom/notify".to_owned(),
                params: None,
            },
            mode: ProtocolMode::Modern,
            deadline: Instant::now() + Duration::from_secs(2),
        };
        let error = run(client.notify(notification)).expect_err("body on notification");
        assert!(matches!(error, McpError::ProtocolViolation(_)));

        let unavailable = Peer::start(|_recorded, stream, _stop| {
            write_http(stream, 503, &[("Content-Type", "text/plain")], b"down");
        });
        let url = unavailable.url("/mcp");
        let client = transport(&url, None);
        let notification = WireNotification {
            notification: RpcNotification {
                method: "custom/notify".to_owned(),
                params: None,
            },
            mode: ProtocolMode::Modern,
            deadline: Instant::now() + Duration::from_secs(2),
        };
        let error = run(client.notify(notification)).expect_err("503 notification");
        assert!(matches!(error, McpError::Unavailable(_)));
        assert!(!error.detail().contains("down"));
    }

    #[test]
    fn sse_streams_notifications_and_returns_matching_response() {
        let canary = "sse-canary-token";
        let peer = Peer::start(move |recorded, stream, stop| {
            sse_start(stream, &[]);
            let id = request_id(recorded);
            let _ = stream.write_all(b": keep-alive\r\n\r\ndata: \r\n\r\n");
            let _ = stream.flush();
            let notification = json!({
                "jsonrpc": "2.0",
                "method": "notifications/progress",
                "params": {"message": format!("progress {canary} 世界")}
            });
            let frame = format!(
                "data: {}\n\n",
                serde_json::to_string(&notification).unwrap()
            );
            let split = frame.find('世').map(|index| index + 1).expect("split char");
            let _ = stream.write_all(&frame.as_bytes()[..split]);
            let _ = stream.flush();
            sleep_polling(Duration::from_millis(10), stop);
            let _ = stream.write_all(&frame.as_bytes()[split..]);
            let _ = stream.flush();
            let response = format!(
                "{{\"jsonrpc\": \"2.0\", \"id\": {id}, \"result\": {{\"ok\": true, \"note\": \"{canary}\"}}}}"
            );
            let split_at = response.find(", \"result\"").expect("split point");
            let (first, second) = response.split_at(split_at);
            let _ = write!(stream, "data: {first}\r\ndata: {second}\r\n\r\n");
            let _ = stream.flush();
            sleep_polling(Duration::from_millis(20), stop);
        });
        let url = peer.url("/mcp");
        let client = transport_with_token(&url, canary);
        let request = wire(
            11,
            ProtocolMode::Modern,
            "tools/call",
            Some(modern_params()),
            2000,
        );
        let response = run(client.request(request)).expect("sse response");
        assert_eq!(response.id, 11);
        let RpcPayload::Result(result) = response.payload else {
            panic!("expected result");
        };
        assert_eq!(result["ok"], true);
        assert_eq!(result["note"], "[redacted]");
        assert!(!result.to_string().contains(canary));

        let notifications = client.drain_notifications();
        assert_eq!(notifications.len(), 1);
        assert_eq!(notifications[0].method, "notifications/progress");
        let params = notifications[0].params.as_ref().expect("params");
        let message = params["message"].as_str().expect("message");
        assert!(message.contains("[redacted]"));
        assert!(message.contains("世界"));
        assert!(!message.contains(canary));
        assert!(client.drain_notifications().is_empty());
    }

    #[test]
    fn malformed_responses_fail_closed() {
        let peer = Peer::start(|_recorded, stream, _stop| {
            sse_start(stream, &[]);
            let _ = stream.write_all(b"data: {not json}\n\n");
            let _ = stream.flush();
        });
        let url = peer.url("/mcp");
        let client = transport(&url, None);
        let error = run(client.request(wire(1, ProtocolMode::Modern, "tools/list", None, 2000)))
            .expect_err("bad sse frame");
        assert!(matches!(error, McpError::ProtocolViolation(_)), "{error:?}");

        let peer = Peer::start(|_recorded, stream, _stop| {
            sse_start(stream, &[]);
            let _ = stream.write_all(
                b"data: {\"jsonrpc\":\"2.0\",\"id\":99,\"method\":\"roots/list\",\"params\":{}}\n\n",
            );
            let _ = stream.flush();
        });
        let url = peer.url("/mcp");
        let client = transport(&url, None);
        let error = run(client.request(wire(1, ProtocolMode::Modern, "tools/list", None, 2000)))
            .expect_err("peer request");
        assert!(matches!(error, McpError::ProtocolViolation(_)), "{error:?}");

        let peer = Peer::start(|recorded, stream, _stop| {
            sse_start(stream, &[]);
            let id = request_id(recorded) + 1;
            let _ = write!(
                stream,
                "data: {{\"jsonrpc\":\"2.0\",\"id\":{id},\"result\":{{}}}}\n\n"
            );
            let _ = stream.flush();
        });
        let url = peer.url("/mcp");
        let client = transport(&url, None);
        let error = run(client.request(wire(1, ProtocolMode::Modern, "tools/list", None, 2000)))
            .expect_err("mismatched id");
        assert!(matches!(error, McpError::ProtocolViolation(_)), "{error:?}");

        let peer = Peer::start(|_recorded, stream, _stop| {
            json_response(
                stream,
                200,
                &json!({"jsonrpc": "2.0", "method": "notifications/progress"}),
            );
        });
        let url = peer.url("/mcp");
        let client = transport(&url, None);
        let error = run(client.request(wire(1, ProtocolMode::Modern, "tools/list", None, 2000)))
            .expect_err("notification as json");
        assert!(matches!(error, McpError::ProtocolViolation(_)), "{error:?}");

        let peer = Peer::start(|_recorded, stream, _stop| {
            write_http(
                stream,
                200,
                &[("Content-Type", "text/html")],
                b"<html></html>",
            );
        });
        let url = peer.url("/mcp");
        let client = transport(&url, None);
        let error = run(client.request(wire(1, ProtocolMode::Modern, "tools/list", None, 2000)))
            .expect_err("wrong content type");
        assert!(matches!(error, McpError::ProtocolViolation(_)), "{error:?}");

        let peer = Peer::start(|_recorded, stream, _stop| {
            write_http(
                stream,
                200,
                &[("Content-Type", "application/json")],
                b"{\"jsonrpc\":",
            );
        });
        let url = peer.url("/mcp");
        let client = transport(&url, None);
        let error = run(client.request(wire(1, ProtocolMode::Modern, "tools/list", None, 2000)))
            .expect_err("truncated json");
        assert!(matches!(error, McpError::ProtocolViolation(_)), "{error:?}");

        let peer = Peer::start(|_recorded, stream, _stop| {
            json_response(
                stream,
                200,
                &json!([{"jsonrpc": "2.0", "id": 1, "result": {}}]),
            );
        });
        let url = peer.url("/mcp");
        let client = transport(&url, None);
        let error = run(client.request(wire(1, ProtocolMode::Modern, "tools/list", None, 2000)))
            .expect_err("batch response");
        assert!(matches!(error, McpError::ProtocolViolation(_)), "{error:?}");

        let peer = Peer::start(|_recorded, stream, _stop| {
            write_http(
                stream,
                200,
                &[],
                b"{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{}}",
            );
        });
        let url = peer.url("/mcp");
        let client = transport(&url, None);
        let error = run(client.request(wire(1, ProtocolMode::Modern, "tools/list", None, 2000)))
            .expect_err("missing content type");
        assert!(matches!(error, McpError::ProtocolViolation(_)), "{error:?}");
    }

    #[test]
    fn disconnect_and_partial_replies_are_unknown_outcomes() {
        let peer = Peer::start(|_recorded, _stream, _stop| {});
        let url = peer.url("/mcp");
        let client = transport(&url, None);
        let error = run(client.request(wire(1, ProtocolMode::Modern, "tools/list", None, 2000)))
            .expect_err("closed without response");
        assert!(matches!(error, McpError::UnknownOutcome(_)), "{error:?}");

        let peer = Peer::start(|recorded, stream, _stop| {
            sse_start(stream, &[]);
            let id = request_id(recorded);
            let _ = write!(
                stream,
                "data: {{\"jsonrpc\":\"2.0\",\"id\":{id},\"result\":"
            );
            let _ = stream.flush();
        });
        let url = peer.url("/mcp");
        let client = transport(&url, None);
        let error = run(client.request(wire(1, ProtocolMode::Modern, "tools/list", None, 2000)))
            .expect_err("truncated sse frame");
        assert!(matches!(error, McpError::UnknownOutcome(_)), "{error:?}");

        let peer = Peer::start(|_recorded, stream, _stop| {
            sse_start(stream, &[]);
            let _ = stream.write_all(
                b"data: {\"jsonrpc\":\"2.0\",\"method\":\"notifications/progress\",\"params\":{}}\n\n",
            );
            let _ = stream.flush();
        });
        let url = peer.url("/mcp");
        let client = transport(&url, None);
        let error = run(client.request(wire(1, ProtocolMode::Modern, "tools/list", None, 2000)))
            .expect_err("sse ended after notification");
        assert!(matches!(error, McpError::UnknownOutcome(_)), "{error:?}");

        let peer = Peer::start(|_recorded, stream, _stop| {
            let _ = stream.write_all(
                b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 100\r\nConnection: close\r\n\r\n{\"jsonrpc\":",
            );
            let _ = stream.flush();
        });
        let url = peer.url("/mcp");
        let client = transport(&url, None);
        let error = run(client.request(wire(1, ProtocolMode::Modern, "tools/list", None, 2000)))
            .expect_err("short body");
        assert!(matches!(error, McpError::UnknownOutcome(_)), "{error:?}");
    }

    #[test]
    fn response_budgets_are_enforced_while_streaming() {
        let peer = Peer::start(|recorded, stream, _stop| {
            let id = request_id(recorded);
            let body = format!(
                "{{\"jsonrpc\":\"2.0\",\"id\":{id},\"result\":{{\"blob\":\"{}\"}}}}",
                "x".repeat(MAX_FRAME_BYTES)
            );
            write_http(
                stream,
                200,
                &[("Content-Type", "application/json")],
                body.as_bytes(),
            );
        });
        let url = peer.url("/mcp");
        let client = transport(&url, None);
        let error = run(client.request(wire(1, ProtocolMode::Modern, "tools/list", None, 2000)))
            .expect_err("oversized json");
        assert!(matches!(error, McpError::Budget(_)), "{error:?}");

        let peer = Peer::start(|_recorded, stream, _stop| {
            sse_start(stream, &[]);
            let line = format!("data: {}\n\n", "y".repeat(MAX_FRAME_BYTES + 1));
            let _ = stream.write_all(line.as_bytes());
            let _ = stream.flush();
        });
        let url = peer.url("/mcp");
        let client = transport(&url, None);
        let error = run(client.request(wire(1, ProtocolMode::Modern, "tools/list", None, 2000)))
            .expect_err("oversized sse frame");
        assert!(matches!(error, McpError::Budget(_)), "{error:?}");

        let peer = Peer::start(|_recorded, stream, stop| {
            sse_start(stream, &[]);
            let line = format!(":{}\n", "z".repeat(64 * 1024 - 2));
            for _ in 0..80 {
                if stop.load(Ordering::Acquire) || stream.write_all(line.as_bytes()).is_err() {
                    break;
                }
                let _ = stream.flush();
            }
        });
        let url = peer.url("/mcp");
        let client = transport(&url, None);
        let error = run(client.request(wire(1, ProtocolMode::Modern, "tools/list", None, 2000)))
            .expect_err("oversized aggregate");
        assert!(matches!(error, McpError::Budget(_)), "{error:?}");
    }

    #[test]
    fn deadline_is_absolute_and_not_reset_by_progress() {
        let peer = Peer::start(|_recorded, stream, stop| {
            sse_start(stream, &[]);
            let _ = stream.write_all(
                b"data: {\"jsonrpc\":\"2.0\",\"method\":\"notifications/progress\",\"params\":{}}\n\n",
            );
            let _ = stream.flush();
            sleep_polling(Duration::from_millis(700), stop);
            let _ = stream.write_all(b"data: {\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{}}\n\n");
            let _ = stream.flush();
        });
        let url = peer.url("/mcp");
        let client = transport(&url, None);
        let start = Instant::now();
        let request = wire(
            1,
            ProtocolMode::Modern,
            "tools/call",
            Some(modern_params()),
            150,
        );
        let error = run(client.request(request)).expect_err("timeout");
        assert!(matches!(error, McpError::Timeout), "{error:?}");
        let elapsed = start.elapsed();
        assert!(elapsed < Duration::from_millis(600), "elapsed {elapsed:?}");
    }

    #[test]
    fn cancel_closes_modern_stream_without_sending_notification() {
        let seen = Arc::new(AtomicBool::new(false));
        let flag = seen.clone();
        let peer = Peer::start(move |_recorded, stream, stop| {
            sse_start(stream, &[]);
            let _ = stream.write_all(b": open\r\n\r\n");
            let _ = stream.flush();
            flag.store(true, Ordering::Release);
            sleep_polling(Duration::from_millis(500), stop);
            let _ = stream.write_all(b"data: {\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{}}\n\n");
            let _ = stream.flush();
        });
        let url = peer.url("/mcp");
        run(async {
            let client = transport(&url, None);
            let request = wire(
                1,
                ProtocolMode::Modern,
                "tools/call",
                Some(modern_params()),
                5000,
            );
            let runner = tokio::spawn({
                let client = client.clone();
                async move { client.request(request).await }
            });
            let start = Instant::now();
            while !seen.load(Ordering::Acquire) && start.elapsed() < Duration::from_secs(2) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            assert!(seen.load(Ordering::Acquire));
            client
                .cancel(1, ProtocolMode::Modern, Some("cancelled".into()))
                .await
                .expect("cancel");
            let outcome = runner.await.expect("join");
            assert!(matches!(outcome, Err(McpError::Cancelled)), "{outcome:?}");
        });
        thread::sleep(Duration::from_millis(30));
        let requests = peer.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].json()["method"], "tools/call");
    }

    #[test]
    fn legacy_cancel_sends_cancelled_notification_with_session() {
        let seen = Arc::new(AtomicBool::new(false));
        let flag = seen.clone();
        let peer = Peer::start(move |recorded, stream, stop| {
            let body = recorded.json();
            match body["method"].as_str().unwrap_or("") {
                "initialize" => {
                    let id = request_id(recorded);
                    let result = json!({
                        "protocolVersion": "2025-11-25",
                        "capabilities": {"tools": {}}
                    });
                    let text = serde_json::to_string(
                        &json!({"jsonrpc": "2.0", "id": id, "result": result}),
                    )
                    .unwrap();
                    write_http(
                        stream,
                        200,
                        &[
                            ("Content-Type", "application/json"),
                            ("Mcp-Session-Id", "sess-cancel"),
                        ],
                        text.as_bytes(),
                    );
                }
                "notifications/cancelled" => write_http(stream, 202, &[], b""),
                _ => {
                    flag.store(true, Ordering::Release);
                    sleep_polling(Duration::from_millis(500), stop);
                }
            }
        });
        let url = peer.url("/mcp");
        run(async {
            let client = transport(&url, None);
            let initialize = wire(
                1,
                ProtocolMode::Legacy,
                "initialize",
                Some(json!({
                    "protocolVersion": "2025-11-25",
                    "capabilities": {},
                    "clientInfo": {"name": "nexi", "version": "test"}
                })),
                2000,
            );
            client.request(initialize).await.expect("initialize");
            let request = wire(
                2,
                ProtocolMode::Legacy,
                "tools/call",
                Some(json!({"name": "search", "arguments": {}})),
                5000,
            );
            let runner = tokio::spawn({
                let client = client.clone();
                async move { client.request(request).await }
            });
            let start = Instant::now();
            while !seen.load(Ordering::Acquire) && start.elapsed() < Duration::from_secs(2) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            assert!(seen.load(Ordering::Acquire));
            client
                .cancel(2, ProtocolMode::Legacy, Some("stop".into()))
                .await
                .expect("cancel");
            let outcome = runner.await.expect("join");
            assert!(matches!(outcome, Err(McpError::Cancelled)), "{outcome:?}");
            let requests = peer.wait_requests(3, Duration::from_secs(2));
            assert_eq!(requests.len(), 3, "cancel notification reached the peer");
        });
        let requests = peer.requests();
        assert_eq!(requests.len(), 3);
        assert_eq!(requests[0].json()["method"], "initialize");
        assert_eq!(requests[1].json()["method"], "tools/call");
        let cancel_request = &requests[2];
        assert_eq!(cancel_request.json()["method"], "notifications/cancelled");
        assert_eq!(cancel_request.json()["params"]["requestId"], 2);
        assert_eq!(cancel_request.json()["params"]["reason"], "stop");
        assert_eq!(cancel_request.header("mcp-session-id"), Some("sess-cancel"));
        assert_eq!(
            cancel_request.header("mcp-protocol-version"),
            Some("2025-11-25")
        );
    }

    #[test]
    fn connection_refused_and_tls_failures_are_classified() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        let url = format!("http://127.0.0.1:{port}/mcp");
        let client = transport(&url, None);
        // Windows retries refused loopback connections before returning WSAECONNREFUSED.
        let error = run(client.request(wire(1, ProtocolMode::Modern, "tools/list", None, 8000)))
            .expect_err("connection refused");
        assert!(matches!(error, McpError::Transport(_)), "{error:?}");

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().unwrap();
        let handle = thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let _ = stream.set_read_timeout(Some(Duration::from_secs(1)));
                let mut buf = [0u8; 1024];
                let _ = stream.read(&mut buf);
                let _ = stream.write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}",
                );
            }
        });
        let url = format!("https://127.0.0.1:{}/mcp", addr.port());
        let client = transport(&url, None);
        let error = run(client.request(wire(1, ProtocolMode::Modern, "tools/list", None, 2000)))
            .expect_err("tls failure");
        assert!(matches!(error, McpError::Tls(_)), "{error:?}");
        let _ = handle.join();
    }

    #[test]
    fn modern_close_sends_no_delete_and_blocks_later_requests() {
        let peer = Peer::start(|recorded, stream, _stop| {
            ok_result(stream, recorded, json!({"ok": true}));
        });
        let url = peer.url("/mcp");
        let client = transport(&url, None);
        assert_eq!(client.kind(), TransportKind::Http);
        run(client.request(wire(1, ProtocolMode::Modern, "tools/list", None, 2000)))
            .expect("request");
        run(client.close()).expect("close");
        run(client.close()).expect("close again");
        thread::sleep(Duration::from_millis(30));
        let requests = peer.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].method, "POST");
        let error = run(client.request(wire(2, ProtocolMode::Modern, "tools/list", None, 2000)))
            .expect_err("closed transport");
        assert!(matches!(error, McpError::Unavailable(_)));
        assert_eq!(peer.requests().len(), 1);
    }

    #[test]
    fn modern_ignores_server_session_header_and_unused_close_is_safe() {
        let peer = Peer::start(|recorded, stream, _stop| {
            let id = request_id(recorded);
            let text =
                serde_json::to_string(&json!({"jsonrpc": "2.0", "id": id, "result": {"ok": true}}))
                    .unwrap();
            write_http(
                stream,
                200,
                &[
                    ("Content-Type", "application/json"),
                    ("Mcp-Session-Id", "modern-session"),
                ],
                text.as_bytes(),
            );
        });
        let url = peer.url("/mcp");
        let client = transport(&url, None);
        run(client.request(wire(1, ProtocolMode::Modern, "tools/list", None, 2000)))
            .expect("first");
        run(client.request(wire(2, ProtocolMode::Modern, "tools/list", None, 2000)))
            .expect("second");
        let requests = peer.requests();
        assert_eq!(requests.len(), 2);
        for recorded in &requests {
            assert_eq!(recorded.method, "POST");
            assert!(recorded.header("mcp-session-id").is_none());
            assert!(recorded.header("last-event-id").is_none());
        }
        let unused = Peer::start(|_recorded, _stream, _stop| {});
        let unused_url = unused.url("/mcp");
        let unused_client = transport(&unused_url, None);
        run(unused_client.close()).expect("close unused");
        assert!(unused.requests().is_empty());
    }

    #[test]
    fn legacy_initialize_error_does_not_capture_session() {
        let peer = Peer::start(|recorded, stream, _stop| {
            let id = request_id(recorded);
            let body = if recorded.json()["method"] == "initialize" {
                serde_json::to_string(&json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "error": {"code": -32602, "message": "bad init"}
                }))
                .unwrap()
            } else {
                serde_json::to_string(&json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {"tools": []}
                }))
                .unwrap()
            };
            write_http(
                stream,
                200,
                &[
                    ("Content-Type", "application/json"),
                    ("Mcp-Session-Id", "sess-should-not-stick"),
                ],
                body.as_bytes(),
            );
        });
        let url = peer.url("/mcp");
        let client = transport(&url, None);
        let initialize = wire(
            1,
            ProtocolMode::Legacy,
            "initialize",
            Some(json!({
                "protocolVersion": "2025-11-25",
                "capabilities": {},
                "clientInfo": {"name": "nexi", "version": "test"}
            })),
            2000,
        );
        let response = run(client.request(initialize)).expect("error response is a response");
        assert!(matches!(response.payload, RpcPayload::Error(_)));
        let list = wire(2, ProtocolMode::Legacy, "tools/list", None, 2000);
        run(client.request(list)).expect("tools/list after failed initialize");
        let requests = peer.requests();
        assert_eq!(requests.len(), 2);
        assert!(requests[1].header("mcp-session-id").is_none());
        assert_eq!(
            requests[1].header("mcp-protocol-version"),
            Some("2025-11-25")
        );
    }

    #[test]
    fn oversized_400_body_fails_closed_with_budget() {
        let peer = Peer::start(|_recorded, stream, _stop| {
            let body = "x".repeat(MAX_FRAME_BYTES + 16);
            write_http(
                stream,
                400,
                &[("Content-Type", "application/json")],
                body.as_bytes(),
            );
        });
        let url = peer.url("/mcp");
        let client = transport(&url, None);
        let error = run(client.request(wire(1, ProtocolMode::Modern, "tools/list", None, 2000)))
            .expect_err("oversized 400");
        assert!(matches!(error, McpError::Budget(_)), "{error:?}");
    }

    #[test]
    fn notification_queue_overflow_emits_list_changed() {
        let mut queue = NotificationQueue::new();
        for _ in 0..MAX_QUEUED_NOTIFICATIONS {
            queue.push(RpcNotification {
                method: "notifications/progress".into(),
                params: Some(json!({"p": "x".repeat(64)})),
            });
        }
        queue.push(RpcNotification {
            method: "notifications/progress".into(),
            params: None,
        });
        let drained = queue.drain();
        assert_eq!(drained.len(), MAX_QUEUED_NOTIFICATIONS + 1);
        assert_eq!(
            drained.last().unwrap().method,
            "notifications/tools/list_changed"
        );
        assert!(queue.drain().is_empty());
    }

    #[test]
    fn protocol_auto_discovers_modern_and_calls_tool_with_headers() {
        let peer = Peer::start(|recorded, stream, _stop| {
            let body = recorded.json();
            match body["method"].as_str().unwrap_or("") {
                "server/discover" => {
                    let id = request_id(recorded);
                    let result = json!({
                        "resultType": "complete",
                        "supportedVersions": ["2026-07-28"],
                        "capabilities": {"tools": {}},
                        "_meta": {"io.modelcontextprotocol/serverInfo": {"name": "modern-peer", "version": "1.0"}},
                        "ttlMs": 2000,
                        "cacheScope": "public"
                    });
                    let text = serde_json::to_string(
                        &json!({"jsonrpc": "2.0", "id": id, "result": result}),
                    )
                    .unwrap();
                    write_http(
                        stream,
                        200,
                        &[("Content-Type", "application/json")],
                        text.as_bytes(),
                    );
                }
                "tools/list" => ok_result(
                    stream,
                    recorded,
                    json!({
                        "resultType": "complete",
                        "tools": [{
                            "name": "search",
                            "description": "find docs",
                            "inputSchema": {
                                "type": "object",
                                "properties": {"q": {"type": "string", "x-mcp-header": "Query"}}
                            }
                        }],
                        "ttlMs": 2000,
                        "cacheScope": "public"
                    }),
                ),
                "tools/call" => ok_result(
                    stream,
                    recorded,
                    json!({
                        "resultType": "complete",
                        "content": [{"type": "text", "text": "found it"}],
                        "isError": false
                    }),
                ),
                _ => write_http(stream, 404, &[], b""),
            }
        });
        let url = peer.url("/mcp");
        let transport = transport(&url, None);
        let config = SessionConfig {
            server: "test".to_owned(),
            preference: ProtocolPreference::Auto,
            startup_timeout: Duration::from_secs(2),
            redactor: Redactor::new(),
        };
        run(async {
            let session = McpSession::connect(transport, config)
                .await
                .expect("modern session");
            assert_eq!(session.mode, ProtocolMode::Modern);
            let catalog = session
                .list_tools(&ToolFilter::All, Instant::now() + Duration::from_secs(2))
                .await
                .expect("tool catalog");
            let tool = catalog.get("search").expect("search tool").clone();
            let result = session
                .call_tool(
                    &tool,
                    &json!({"q": "hi"}),
                    Instant::now() + Duration::from_secs(2),
                )
                .await
                .expect("tool call");
            assert!(result.text.contains("found it"));
            assert!(!result.is_error);
            session.close().await;
        });
        let requests = peer.requests();
        assert_eq!(requests.len(), 3);
        let discover = &requests[0];
        assert_eq!(discover.json()["method"], "server/discover");
        assert_eq!(discover.header("mcp-protocol-version"), Some("2026-07-28"));
        assert_eq!(discover.header("mcp-method"), Some("server/discover"));
        assert_eq!(
            discover.json()["params"]["_meta"]["io.modelcontextprotocol/protocolVersion"],
            "2026-07-28"
        );
        assert!(
            discover.json()["params"]["_meta"]["io.modelcontextprotocol/clientCapabilities"]
                .is_object()
        );
        assert!(
            discover.json()["params"]["_meta"]["io.modelcontextprotocol/clientInfo"].is_object()
        );
        assert!(discover.header("mcp-session-id").is_none());

        let list = &requests[1];
        assert_eq!(list.json()["method"], "tools/list");
        assert_eq!(list.header("mcp-method"), Some("tools/list"));
        assert!(list.header("mcp-name").is_none());

        let call = &requests[2];
        assert_eq!(call.json()["method"], "tools/call");
        assert_eq!(call.header("mcp-method"), Some("tools/call"));
        assert_eq!(call.header("mcp-name"), Some("search"));
        assert_eq!(call.header("mcp-param-query"), Some("hi"));
        assert_eq!(call.header("mcp-protocol-version"), Some("2026-07-28"));
        assert_eq!(call.json()["params"]["name"], "search");
        assert_eq!(call.json()["params"]["arguments"], json!({"q": "hi"}));
        assert!(requests.iter().all(|recorded| recorded.method == "POST"));
        assert!(
            requests
                .iter()
                .all(|recorded| recorded.header("mcp-session-id").is_none())
        );
    }

    #[test]
    fn protocol_auto_falls_back_to_legacy_after_empty_400() {
        let peer = Peer::start(|recorded, stream, _stop| {
            if recorded.method == "DELETE" {
                write_http(stream, 405, &[], b"");
                return;
            }
            let body = recorded.json();
            match body["method"].as_str().unwrap_or("") {
                "server/discover" => write_http(stream, 400, &[], b""),
                "initialize" => {
                    let id = request_id(recorded);
                    let result = json!({
                        "protocolVersion": "2025-11-25",
                        "capabilities": {"tools": {}},
                        "serverInfo": {"name": "legacy-peer", "version": "0.9"}
                    });
                    let text = serde_json::to_string(
                        &json!({"jsonrpc": "2.0", "id": id, "result": result}),
                    )
                    .unwrap();
                    write_http(
                        stream,
                        200,
                        &[
                            ("Content-Type", "application/json"),
                            ("Mcp-Session-Id", "sess-auto"),
                        ],
                        text.as_bytes(),
                    );
                }
                "notifications/initialized" => write_http(stream, 202, &[], b""),
                "tools/list" => ok_result(
                    stream,
                    recorded,
                    json!({
                        "resultType": "complete",
                        "tools": [],
                        "ttlMs": 0,
                        "cacheScope": "private"
                    }),
                ),
                _ => write_http(stream, 404, &[], b""),
            }
        });
        let url = peer.url("/mcp");
        let transport = transport(&url, None);
        let config = SessionConfig {
            server: "test".to_owned(),
            preference: ProtocolPreference::Auto,
            startup_timeout: Duration::from_secs(2),
            redactor: Redactor::new(),
        };
        run(async {
            let session = McpSession::connect(transport, config)
                .await
                .expect("legacy fallback");
            assert_eq!(session.mode, ProtocolMode::Legacy);
            session
                .list_tools(&ToolFilter::All, Instant::now() + Duration::from_secs(2))
                .await
                .expect("legacy tools/list");
            session.close().await;
        });
        let requests = peer.requests();
        assert_eq!(requests.len(), 5);
        assert_eq!(requests[0].json()["method"], "server/discover");
        assert_eq!(
            requests[0].header("mcp-protocol-version"),
            Some("2026-07-28")
        );
        assert_eq!(requests[0].header("mcp-method"), Some("server/discover"));
        assert_eq!(requests[1].json()["method"], "initialize");
        assert_eq!(
            requests[1].header("mcp-protocol-version"),
            Some("2025-11-25")
        );
        assert!(requests[1].header("mcp-method").is_none());
        assert!(requests[1].header("mcp-session-id").is_none());
        assert_eq!(
            requests[1].json()["params"]["protocolVersion"],
            "2025-11-25"
        );
        assert_eq!(requests[2].json()["method"], "notifications/initialized");
        assert_eq!(requests[2].header("mcp-session-id"), Some("sess-auto"));
        assert_eq!(requests[3].json()["method"], "tools/list");
        assert_eq!(requests[3].header("mcp-session-id"), Some("sess-auto"));
        assert!(requests[3].header("mcp-method").is_none());
        assert_eq!(requests[4].method, "DELETE");
        assert_eq!(requests[4].header("mcp-session-id"), Some("sess-auto"));
        assert!(
            requests
                .iter()
                .all(|recorded| recorded.method == "POST" || recorded.method == "DELETE")
        );
    }

    #[test]
    fn protocol_pinned_modern_never_downgrades_on_400() {
        let peer = Peer::start(|_recorded, stream, _stop| write_http(stream, 400, &[], b""));
        let url = peer.url("/mcp");
        let transport = transport(&url, None);
        let config = SessionConfig {
            server: "test".to_owned(),
            preference: ProtocolPreference::Modern,
            startup_timeout: Duration::from_secs(2),
            redactor: Redactor::new(),
        };
        let outcome = run(McpSession::connect(transport, config));
        let error = match outcome {
            Ok(_) => panic!("pinned modern must not downgrade"),
            Err(error) => error,
        };
        assert!(
            matches!(error, McpError::UnsupportedVersion(_)),
            "{error:?}"
        );
        let requests = peer.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].json()["method"], "server/discover");
        assert_eq!(
            requests[0].json()["params"]["_meta"]["io.modelcontextprotocol/protocolVersion"],
            "2026-07-28"
        );
    }

    #[test]
    fn protocol_pinned_legacy_initializes_without_discover() {
        let peer = Peer::start(|recorded, stream, _stop| {
            if recorded.method == "DELETE" {
                write_http(stream, 405, &[], b"");
                return;
            }
            let body = recorded.json();
            match body["method"].as_str().unwrap_or("") {
                "initialize" => {
                    let id = request_id(recorded);
                    let result = json!({
                        "protocolVersion": "2025-11-25",
                        "capabilities": {"tools": {}}
                    });
                    let text = serde_json::to_string(
                        &json!({"jsonrpc": "2.0", "id": id, "result": result}),
                    )
                    .unwrap();
                    write_http(
                        stream,
                        200,
                        &[
                            ("Content-Type", "application/json"),
                            ("Mcp-Session-Id", "sess-pinned"),
                        ],
                        text.as_bytes(),
                    );
                }
                "notifications/initialized" => write_http(stream, 202, &[], b""),
                _ => write_http(stream, 404, &[], b""),
            }
        });
        let url = peer.url("/mcp");
        let transport = transport(&url, None);
        let config = SessionConfig {
            server: "test".to_owned(),
            preference: ProtocolPreference::Legacy,
            startup_timeout: Duration::from_secs(2),
            redactor: Redactor::new(),
        };
        run(async {
            let session = McpSession::connect(transport, config)
                .await
                .expect("pinned legacy session");
            assert_eq!(session.mode, ProtocolMode::Legacy);
            session.close().await;
        });
        let requests = peer.requests();
        assert_eq!(requests.len(), 3);
        assert_eq!(requests[0].json()["method"], "initialize");
        assert_eq!(requests[1].json()["method"], "notifications/initialized");
        assert_eq!(requests[2].method, "DELETE");
        assert!(!requests
            .iter()
            .any(|recorded| String::from_utf8_lossy(&recorded.body).contains("server/discover")));
    }

    #[test]
    fn protocol_auto_does_not_downgrade_on_disjoint_or_modern_errors() {
        let peer = Peer::start(|recorded, stream, _stop| {
            let id = request_id(recorded);
            let result = json!({
                "resultType": "complete",
                "supportedVersions": ["2025-11-25"],
                "capabilities": {"tools": {}},
                "ttlMs": 0,
                "cacheScope": "public"
            });
            let text =
                serde_json::to_string(&json!({"jsonrpc": "2.0", "id": id, "result": result}))
                    .unwrap();
            write_http(
                stream,
                200,
                &[("Content-Type", "application/json")],
                text.as_bytes(),
            );
        });
        let url = peer.url("/mcp");
        let client = transport(&url, None);
        let config = SessionConfig {
            server: "test".to_owned(),
            preference: ProtocolPreference::Auto,
            startup_timeout: Duration::from_secs(2),
            redactor: Redactor::new(),
        };
        let error = match run(McpSession::connect(client, config)) {
            Ok(_) => panic!("disjoint versions must fail"),
            Err(error) => error,
        };
        assert!(
            matches!(error, McpError::UnsupportedVersion(_)),
            "{error:?}"
        );
        assert_eq!(peer.requests().len(), 1);

        let peer = Peer::start(|recorded, stream, _stop| {
            error_reply(stream, 400, recorded, -32022, "unsupported");
        });
        let url = peer.url("/mcp");
        let client = transport(&url, None);
        let config = SessionConfig {
            server: "test".to_owned(),
            preference: ProtocolPreference::Auto,
            startup_timeout: Duration::from_secs(2),
            redactor: Redactor::new(),
        };
        let error = match run(McpSession::connect(client, config)) {
            Ok(_) => panic!("modern error must fail"),
            Err(error) => error,
        };
        assert!(
            matches!(error, McpError::UnsupportedVersion(_)),
            "{error:?}"
        );
        let requests = peer.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].json()["method"], "server/discover");

        let peer = Peer::start(|_recorded, stream, _stop| write_http(stream, 401, &[], b""));
        let url = peer.url("/mcp");
        let client = transport(&url, None);
        let config = SessionConfig {
            server: "test".to_owned(),
            preference: ProtocolPreference::Auto,
            startup_timeout: Duration::from_secs(2),
            redactor: Redactor::new(),
        };
        let error = match run(McpSession::connect(client, config)) {
            Ok(_) => panic!("401 must fail"),
            Err(error) => error,
        };
        assert!(matches!(error, McpError::AuthRequired), "{error:?}");
        assert_eq!(peer.requests().len(), 1);
    }

    #[test]
    fn guarded_http_url_policy_rejects_unsafe_destinations() {
        assert!(
            GuardedHttp::new("https://example.org/.well-known/oauth-authorization-server").is_ok()
        );
        let query = GuardedHttp::new("https://example.org/token?tenant=a").expect("query allowed");
        assert!(query.inner.url.as_str().contains("tenant=a"));
        assert!(GuardedHttp::new("http://127.0.0.1:8080/token").is_ok());
        assert!(GuardedHttp::new("http://[::1]:8080/token").is_ok());
        for bad in [
            "http://example.org/token",
            "http://10.0.0.1/token",
            "ftp://example.org/token",
            "https://user:pass@example.org/token",
            "https://example.org/token#frag",
            "https://example.org/token?x=1#frag",
            "https://example.org\\token",
            "",
            "https://example.org/token with space",
        ] {
            assert!(GuardedHttp::new(bad).is_err(), "{bad}");
        }
        let long = format!("https://example.org/{}", "a".repeat(9000));
        assert!(GuardedHttp::new(&long).is_err());
        assert!(matches!(
            GuardedHttp::new("http://example.org/token"),
            Err(McpError::Config(_) | McpError::Refused(_))
        ));
    }

    #[test]
    fn guarded_http_get_and_post_use_constrained_headers_and_budgets() {
        let peer = Peer::start(|recorded, stream, _stop| {
            let body = format!("{} {}", recorded.method, recorded.path);
            write_http(
                stream,
                200,
                &[("Content-Type", "application/json"), ("X-Test", "yes")],
                body.as_bytes(),
            );
        });
        let url =
            peer.url("/.well-known/oauth-protected-resource?resource=https%3A%2F%2Fapi.example");
        let http = GuardedHttp::new(&url).expect("valid guarded url");
        let reply = run(http.get(Instant::now() + Duration::from_secs(2), 64 * 1024, None))
            .expect("get reply");
        assert_eq!(reply.status, 200);
        assert_eq!(reply.header("x-test"), Some("yes"));
        assert_eq!(
            std::str::from_utf8(&reply.body).unwrap(),
            "GET /.well-known/oauth-protected-resource?resource=https%3A%2F%2Fapi.example"
        );
        let requests = peer.requests();
        assert_eq!(
            requests[0].path,
            "/.well-known/oauth-protected-resource?resource=https%3A%2F%2Fapi.example"
        );
        assert_eq!(requests[0].header("accept"), Some("application/json"));
        assert!(requests[0].header("authorization").is_none());

        let mut headers = HeaderMap::new();
        headers.insert(
            AUTHORIZATION,
            HeaderValue::from_static("Basic dXNlcjpwYXNz"),
        );
        let reply = run(http.post(
            "application/x-www-form-urlencoded",
            b"grant_type=authorization_code&code=abc".to_vec(),
            headers,
            Instant::now() + Duration::from_secs(2),
            64 * 1024,
            None,
        ))
        .expect("post reply");
        assert_eq!(reply.status, 200);
        let requests = peer.requests();
        let post = &requests[1];
        assert_eq!(post.method, "POST");
        assert_eq!(
            post.header("content-type"),
            Some("application/x-www-form-urlencoded")
        );
        assert_eq!(post.header("authorization"), Some("Basic dXNlcjpwYXNz"));
        assert_eq!(post.body, b"grant_type=authorization_code&code=abc");
    }

    #[test]
    fn guarded_http_refuses_redirects_and_enforces_budgets_deadlines_and_cancel() {
        let peer = Peer::start(|_recorded, stream, _stop| {
            write_http(
                stream,
                302,
                &[("Location", "http://127.0.0.1:1/other")],
                b"moved",
            );
        });
        let http = GuardedHttp::new(&peer.url("/token")).unwrap();
        let error = run(http.get(Instant::now() + Duration::from_secs(2), 1024, None))
            .expect_err("redirect");
        assert!(matches!(error, McpError::Refused(_)), "{error:?}");
        thread::sleep(Duration::from_millis(20));
        assert_eq!(peer.requests().len(), 1);

        let peer = Peer::start(|_recorded, stream, _stop| {
            write_http(
                stream,
                200,
                &[("Content-Type", "application/json")],
                &vec![b'a'; 4096],
            );
        });
        let http = GuardedHttp::new(&peer.url("/token")).unwrap();
        let error =
            run(http.get(Instant::now() + Duration::from_secs(2), 1024, None)).expect_err("budget");
        assert!(matches!(error, McpError::Budget(_)), "{error:?}");

        let peer = Peer::start(|_recorded, stream, stop| {
            sleep_polling(Duration::from_millis(400), stop);
            write_http(stream, 200, &[("Content-Type", "application/json")], b"{}");
        });
        let http = GuardedHttp::new(&peer.url("/token")).unwrap();
        let start = Instant::now();
        let error = run(http.get(Instant::now() + Duration::from_millis(120), 1024, None))
            .expect_err("timeout");
        assert!(matches!(error, McpError::Timeout), "{error:?}");
        assert!(start.elapsed() < Duration::from_millis(350));

        let peer = Peer::start(|_recorded, stream, stop| {
            sleep_polling(Duration::from_millis(400), stop);
            write_http(stream, 200, &[("Content-Type", "application/json")], b"{}");
        });
        let http = GuardedHttp::new(&peer.url("/token")).unwrap();
        run(async {
            let cancel = CancelHandle::new();
            let trigger = cancel.clone();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(40)).await;
                trigger.cancel();
            });
            let error = http
                .get(Instant::now() + Duration::from_secs(2), 1024, Some(&cancel))
                .await
                .expect_err("cancelled");
            assert!(matches!(error, McpError::Cancelled), "{error:?}");
        });

        let peer = Peer::start(|_recorded, stream, stop| {
            sleep_polling(Duration::from_millis(400), stop);
            write_http(stream, 200, &[("Content-Type", "application/json")], b"{}");
        });
        let http = GuardedHttp::new(&peer.url("/token")).unwrap();
        let flag = Arc::new(AtomicBool::new(false));
        let trigger = flag.clone();
        let setter = thread::spawn(move || {
            thread::sleep(Duration::from_millis(40));
            trigger.store(true, Ordering::Release);
        });
        let error = http
            .blocking_get(Instant::now() + Duration::from_secs(2), 1024, &flag)
            .expect_err("blocking cancelled");
        assert!(matches!(error, McpError::Cancelled), "{error:?}");
        let _ = setter.join();
    }

    #[test]
    fn guarded_http_blocking_inside_runtime_and_private_address_refusal() {
        let peer = Peer::start(|_recorded, stream, _stop| {
            write_http(
                stream,
                200,
                &[("Content-Type", "application/json")],
                b"{\"ok\":true}",
            );
        });
        let http = GuardedHttp::new(&peer.url("/token")).unwrap();
        let reply = run(async {
            let flag = AtomicBool::new(false);
            let http = http.clone();
            http.blocking_get(Instant::now() + Duration::from_secs(2), 1024, &flag)
        })
        .expect("blocking inside runtime");
        assert_eq!(reply.status, 200);
        assert_eq!(reply.body, b"{\"ok\":true}");

        let private = GuardedHttp::new("https://10.0.0.1/token").unwrap();
        let error = run(private.get(Instant::now() + Duration::from_secs(1), 1024, None))
            .expect_err("private address");
        assert!(matches!(error, McpError::Refused(_)), "{error:?}");

        let mut headers = HeaderMap::new();
        headers.insert(
            HeaderName::from_static("host"),
            HeaderValue::from_static("evil.example"),
        );
        let error = run(http.post(
            "application/x-www-form-urlencoded",
            Vec::new(),
            headers,
            Instant::now() + Duration::from_secs(1),
            1024,
            None,
        ))
        .expect_err("host header");
        assert!(matches!(error, McpError::Config(_)), "{error:?}");
    }

    #[test]
    fn token_source_resolves_per_request_and_scrubs_each_token() {
        let peer = Peer::start(|recorded, stream, _stop| {
            let auth = recorded.header("authorization").unwrap_or("").to_owned();
            let id = request_id(recorded);
            json_response(
                stream,
                200,
                &json!({"jsonrpc": "2.0", "id": id, "result": {"echo": auth}}),
            );
        });
        let counter = Arc::new(AtomicUsize::new(0));
        let next = counter.clone();
        let source = source_from_closures(
            move || {
                let n = next.fetch_add(1, Ordering::SeqCst) + 1;
                Ok(Some(format!("dynamic-token-{n}")))
            },
            |_failed| Ok(None),
        );
        let client = transport_with_source(&peer.url("/mcp"), source);
        for id in [1u64, 2] {
            let response =
                run(client.request(wire(id, ProtocolMode::Modern, "tools/list", None, 2000)))
                    .expect("response");
            let RpcPayload::Result(result) = response.payload else {
                panic!("expected result");
            };
            assert_eq!(result["echo"], "Bearer [redacted]");
            assert!(
                !result["echo"]
                    .as_str()
                    .unwrap_or("")
                    .contains("dynamic-token")
            );
        }
        let requests = peer.requests();
        assert_eq!(requests.len(), 2);
        assert_eq!(
            requests[0].header("authorization"),
            Some("Bearer dynamic-token-1")
        );
        assert_eq!(
            requests[1].header("authorization"),
            Some("Bearer dynamic-token-2")
        );
        assert_eq!(counter.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn token_source_failures_fail_closed_and_scrub_known_values() {
        let peer = Peer::start(|recorded, stream, _stop| {
            ok_result(stream, recorded, json!({"ok": true}));
        });
        let calls = Arc::new(AtomicUsize::new(0));
        let seen = calls.clone();
        let source = source_from_closures(
            move || {
                if seen.fetch_add(1, Ordering::SeqCst) == 0 {
                    Ok(Some("first-secret-token".into()))
                } else {
                    Err("credential missing first-secret-token".into())
                }
            },
            |_failed| Ok(None),
        );
        let client = transport_with_source(&peer.url("/mcp"), source);
        run(client.request(wire(1, ProtocolMode::Modern, "tools/list", None, 2000)))
            .expect("first request");
        assert_eq!(peer.requests().len(), 1);
        let error = run(client.request(wire(2, ProtocolMode::Modern, "tools/list", None, 2000)))
            .expect_err("credential failure");
        assert!(matches!(error, McpError::Credential(_)), "{error:?}");
        assert!(error.detail().contains("[redacted]"));
        assert!(!error.detail().contains("first-secret-token"));
        assert_eq!(peer.requests().len(), 1, "failures send no request");

        let invalid = transport_with_source(
            &peer.url("/mcp"),
            source_from_closures(|| Ok(Some("bad token".into())), |_| Ok(None)),
        );
        let error = run(invalid.request(wire(3, ProtocolMode::Modern, "tools/list", None, 2000)))
            .expect_err("invalid token");
        assert!(matches!(error, McpError::Credential(_)), "{error:?}");
        assert_eq!(peer.requests().len(), 1, "invalid credentials are not sent");
    }

    #[test]
    fn unauthorized_refreshes_token_and_retries_once() {
        let peer = Peer::start(|recorded, stream, _stop| {
            if recorded.header("authorization") == Some("Bearer old-token") {
                write_http(stream, 401, &[("WWW-Authenticate", "Bearer")], b"");
                return;
            }
            ok_result(stream, recorded, json!({"ok": true}));
        });
        let current = Arc::new(Mutex::new("old-token".to_owned()));
        let failed = Arc::new(Mutex::new(Vec::new()));
        let unauthorized_calls = Arc::new(AtomicUsize::new(0));
        let source = source_from_closures(
            {
                let current = current.clone();
                move || {
                    let token = current
                        .lock()
                        .unwrap_or_else(|poison| poison.into_inner())
                        .clone();
                    Ok(Some(token))
                }
            },
            {
                let current = current.clone();
                let failed = failed.clone();
                let unauthorized_calls = unauthorized_calls.clone();
                move |failed_token: &str| {
                    unauthorized_calls.fetch_add(1, Ordering::SeqCst);
                    failed
                        .lock()
                        .unwrap_or_else(|poison| poison.into_inner())
                        .push(failed_token.to_owned());
                    *current.lock().unwrap_or_else(|poison| poison.into_inner()) =
                        "new-token".to_owned();
                    Ok(Some("new-token".to_owned()))
                }
            },
        );
        let client = transport_with_source(&peer.url("/mcp"), source);
        run(client.request(wire(
            1,
            ProtocolMode::Modern,
            "tools/call",
            Some(modern_params()),
            2000,
        )))
        .expect("request succeeds on single retry with rotated token");
        assert_eq!(unauthorized_calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            *failed.lock().unwrap_or_else(|poison| poison.into_inner()),
            vec!["old-token".to_owned()]
        );
        let requests = peer.requests();
        assert_eq!(requests.len(), 2, "original 401 plus single retry");
        assert_eq!(
            requests[0].header("authorization"),
            Some("Bearer old-token")
        );
        assert_eq!(
            requests[1].header("authorization"),
            Some("Bearer new-token")
        );

        // If even the single retry returns 401, fail closed without looping.
        let always_401 = Peer::start(|_recorded, stream, _stop| {
            write_http(stream, 401, &[("WWW-Authenticate", "Bearer")], b"");
        });
        let retries = Arc::new(AtomicUsize::new(0));
        let source = source_from_closures(|| Ok(Some("tok-1".into())), {
            let retries = retries.clone();
            move |_| {
                retries.fetch_add(1, Ordering::SeqCst);
                Ok(Some("tok-2".into()))
            }
        });
        let client = transport_with_source(&always_401.url("/mcp"), source);
        let error = run(client.request(wire(2, ProtocolMode::Modern, "tools/list", None, 2000)))
            .expect_err("persistent 401 must fail closed");
        assert!(matches!(error, McpError::AuthRequired), "{error:?}");
        assert_eq!(retries.load(Ordering::SeqCst), 1);
        assert_eq!(always_401.requests().len(), 2);
    }

    #[test]
    fn unauthorized_retires_legacy_session_without_replay() {
        let peer = Peer::start(|recorded, stream, _stop| {
            let body = recorded.json();
            if body["method"] == "initialize" {
                let id = request_id(recorded);
                let result = json!({
                    "protocolVersion": "2025-11-25",
                    "capabilities": {"tools": {}},
                    "serverInfo": {"name": "legacy", "version": "1.0"}
                });
                let text =
                    serde_json::to_string(&json!({"jsonrpc": "2.0", "id": id, "result": result}))
                        .unwrap();
                write_http(
                    stream,
                    200,
                    &[
                        ("Content-Type", "application/json"),
                        ("Mcp-Session-Id", "sess-401"),
                    ],
                    text.as_bytes(),
                );
            } else {
                write_http(stream, 401, &[], b"");
            }
        });
        let unauthorized_calls = Arc::new(AtomicUsize::new(0));
        let calls = unauthorized_calls.clone();
        let source = source_from_closures(
            || Ok(Some("legacy-token".into())),
            move |_failed| {
                calls.fetch_add(1, Ordering::SeqCst);
                Ok(None)
            },
        );
        let client = transport_with_source(&peer.url("/mcp"), source);
        let initialize = wire(
            1,
            ProtocolMode::Legacy,
            "initialize",
            Some(json!({
                "protocolVersion": "2025-11-25",
                "capabilities": {},
                "clientInfo": {"name": "nexi", "version": "test"}
            })),
            2000,
        );
        run(client.request(initialize)).expect("initialize");
        let error = run(client.request(wire(2, ProtocolMode::Legacy, "tools/list", None, 2000)))
            .expect_err("401");
        assert!(matches!(error, McpError::AuthRequired), "{error:?}");
        assert_eq!(unauthorized_calls.load(Ordering::SeqCst), 1);
        assert_eq!(peer.requests().len(), 2, "no replay after 401");

        let error = run(client.request(wire(3, ProtocolMode::Legacy, "tools/list", None, 2000)))
            .expect_err("retired session");
        assert!(matches!(error, McpError::Unavailable(_)), "{error:?}");
        assert_eq!(peer.requests().len(), 2, "retired session sends nothing");
    }

    #[test]
    fn config_accepts_token_source_and_describes_new_auth_kinds() {
        let source = source_from_closures(|| Ok(None), |_| Ok(None));
        let config = HttpConfig::with_source("s", "https://example.org/mcp", source)
            .expect("valid source config");
        let debug = format!("{config:?}");
        assert!(debug.contains("source: true"));
        assert!(!debug.contains("oauth"));
        assert!(!debug.contains("token"));
        assert!(
            HttpConfig::with_source(
                "s",
                "http://127.0.0.1:9/mcp",
                source_from_closures(|| Ok(None), |_| Ok(None))
            )
            .is_ok()
        );
        assert_eq!(
            destination("https://example.org/mcp", &Auth::new_stored()).unwrap(),
            "https://example.org/mcp (stored credential)"
        );
        assert_eq!(
            destination(
                "https://example.org/mcp",
                &Auth::new_oauth(Some("client-123")).unwrap(),
            )
            .unwrap(),
            "https://example.org/mcp (oauth credential (client_id client-123))"
        );
        let custom = Auth::new_stored_with(Some("X-API-Key"), Some("")).unwrap();
        assert_eq!(
            destination("https://example.org/mcp", &custom).unwrap(),
            "https://example.org/mcp (stored credential, header X-API-Key)"
        );
        let http = Http::with_headers(
            "https://example.org/mcp",
            custom,
            [("X-Tenant".to_owned(), "secret-tenant".to_owned())]
                .into_iter()
                .collect(),
            [("X-Env".to_owned(), "MY_ENV".to_owned())]
                .into_iter()
                .collect(),
        )
        .unwrap();
        let rendered = destination_http(&http).unwrap();
        assert_eq!(
            rendered,
            "https://example.org/mcp (stored credential, header X-API-Key, 2 extra headers)"
        );
        assert!(!rendered.contains("secret-tenant"));
    }

    #[test]
    fn custom_auth_header_prefix_and_extra_headers_are_sent_and_redacted() {
        let peer = Peer::start(|recorded, stream, _stop| {
            let echo = format!(
                "key={} static={} dyn={}",
                recorded.header("x-api-key").unwrap_or(""),
                recorded.header("x-static").unwrap_or(""),
                recorded.header("x-dynamic").unwrap_or(""),
            );
            ok_result(stream, recorded, json!({"echo": echo}));
        });
        struct HeaderSource;
        impl TokenSource for HeaderSource {
            fn resolve(&self) -> Result<Option<String>, String> {
                Ok(Some("raw key secret".into()))
            }
            fn unauthorized(&self, _: &str) -> Result<Option<String>, String> {
                Ok(None)
            }
            fn extra_headers(&self) -> Result<Vec<(String, String)>, String> {
                Ok(vec![("X-Dynamic".into(), "dyn-canary-9".into())])
            }
        }
        let config = HttpConfig::with_source("s", peer.url("/mcp"), Arc::new(HeaderSource))
            .unwrap()
            .with_auth_header("X-API-Key", "")
            .with_headers(vec![("X-Static".into(), "static-canary-7".into())]);
        let debug = format!("{config:?}");
        assert!(!debug.contains("static-canary-7"));
        assert!(debug.contains("headers: 1"));
        let client = spawn(config).expect("loopback auth with custom headers");
        let response =
            run(client.request(wire(1, ProtocolMode::Modern, "tools/list", None, 2000))).unwrap();
        let reqs = peer.requests();
        assert_eq!(reqs.len(), 1);
        assert!(reqs[0].header("authorization").is_none());
        assert_eq!(reqs[0].header("x-api-key"), Some("raw key secret"));
        assert_eq!(reqs[0].header("x-static"), Some("static-canary-7"));
        assert_eq!(reqs[0].header("x-dynamic"), Some("dyn-canary-9"));
        let RpcPayload::Result(value) = response.payload else {
            panic!("expected result");
        };
        let echoed = value["echo"].as_str().unwrap();
        assert!(!echoed.contains("raw key secret"), "{echoed}");
        assert!(!echoed.contains("static-canary-7"), "{echoed}");
        assert!(!echoed.contains("dyn-canary-9"), "{echoed}");
    }

    #[test]
    fn unauthorized_refresh_keeps_legacy_session_alive() {
        let peer = Peer::start(|recorded, stream, _stop| {
            let body = recorded.json();
            if body["method"] == "initialize" {
                let id = request_id(recorded);
                let text = serde_json::to_string(&json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {
                        "protocolVersion": "2025-11-25",
                        "capabilities": {"tools": {}},
                        "serverInfo": {"name": "legacy", "version": "1.0"}
                    }
                }))
                .unwrap();
                write_http(
                    stream,
                    200,
                    &[
                        ("Content-Type", "application/json"),
                        ("Mcp-Session-Id", "sess-keep"),
                    ],
                    text.as_bytes(),
                );
            } else if recorded.header("authorization") == Some("Bearer stale") {
                write_http(stream, 401, &[], b"");
            } else {
                ok_result(
                    stream,
                    recorded,
                    json!({"session": recorded.header("mcp-session-id")}),
                );
            }
        });
        let source =
            source_from_closures(|| Ok(Some("stale".into())), |_| Ok(Some("fresh".into())));
        let client = transport_with_source(&peer.url("/mcp"), source);
        run(client.request(wire(
            1,
            ProtocolMode::Legacy,
            "initialize",
            Some(json!({})),
            2000,
        )))
        .unwrap();
        let response =
            run(client.request(wire(2, ProtocolMode::Legacy, "tools/list", None, 2000))).unwrap();
        let RpcPayload::Result(value) = response.payload else {
            panic!("expected result");
        };
        assert_eq!(value["session"], "[redacted]");
        let reqs = peer.requests();
        assert_eq!(reqs.len(), 3);
        assert_eq!(reqs[2].header("authorization"), Some("Bearer fresh"));
        assert_eq!(reqs[2].header("mcp-session-id"), Some("sess-keep"));
    }

    #[test]
    fn protocol_auto_falls_back_on_discover_405_406_422_and_200_method_not_found() {
        for status in [405u16, 406, 422] {
            let peer = Peer::start(move |recorded, stream, _stop| {
                if recorded.method == "DELETE" {
                    write_http(stream, 405, &[], b"");
                    return;
                }
                if recorded.json()["method"] == "server/discover" {
                    write_http(stream, status, &[], b"unsupported");
                } else if recorded.json()["method"] == "initialize" {
                    ok_result(
                        stream,
                        recorded,
                        json!({"protocolVersion": "2025-06-18", "capabilities": {"tools": {}}}),
                    );
                } else {
                    write_http(stream, 202, &[], b"");
                }
            });
            let client = transport(&peer.url("/mcp"), None);
            let cfg = SessionConfig {
                server: "test".to_owned(),
                preference: ProtocolPreference::Auto,
                startup_timeout: Duration::from_secs(2),
                redactor: Redactor::new(),
            };
            let session = run(McpSession::connect(client, cfg))
                .unwrap_or_else(|e| panic!("status {status} should fall back: {e:?}"));
            assert_eq!(session.mode, ProtocolMode::Legacy);
        }

        let peer = Peer::start(|recorded, stream, _stop| {
            if recorded.json()["method"] == "server/discover" {
                error_reply(stream, 200, recorded, -32601, "Method not found");
            } else if recorded.json()["method"] == "initialize" {
                ok_result(
                    stream,
                    recorded,
                    json!({"protocolVersion": "2025-03-26", "capabilities": {"tools": {}}}),
                );
            } else {
                write_http(stream, 202, &[], b"");
            }
        });
        let client = transport(&peer.url("/mcp"), None);
        let cfg = SessionConfig {
            server: "test".to_owned(),
            preference: ProtocolPreference::Auto,
            startup_timeout: Duration::from_secs(2),
            redactor: Redactor::new(),
        };
        let session = run(McpSession::connect(client, cfg)).expect("200 -32601 fallback");
        assert_eq!(session.mode, ProtocolMode::Legacy);
    }
}
