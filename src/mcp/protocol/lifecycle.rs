//! Session lifecycle, version negotiation, tool discovery and tool calls.

use super::jsonrpc::{
    RequestId, RpcError, RpcNotification, RpcPayload, RpcResponse, check_result_type,
    is_recognized_modern_error,
};
use super::schema::{self, encode_mcp_header_value};
use super::scrub::{Redactor, sanitize_line};
use super::tools::{self, ExcludedTool, ToolCallResult, ToolCatalog, ToolDef, ToolFilter};
use super::{
    CLIENT_NAME, CLIENT_VERSION, LEGACY_VERSION, MAX_ADVERTISED_TOOLS, MAX_DESCRIPTOR_BYTES,
    MAX_DISCOVERED_TOOLS, MAX_PAGES, MODERN_VERSION, McpError, PROBE_MAX_MS, ProtocolMode,
    ProtocolPreference, RouteMeta, Transport, TransportKind, WireNotification, WireRequest,
};
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Client configuration for one server session.
#[derive(Clone, Debug)]
pub struct SessionConfig {
    /// Server name from `mcp.toml`.
    pub server: String,
    /// Configured protocol preference.
    pub preference: ProtocolPreference,
    /// Total startup deadline for negotiation.
    pub startup_timeout: Duration,
    /// Known literal secrets scrubbed from peer text and results.
    pub redactor: Redactor,
}

/// Outcome of the bounded modern discovery probe.
enum ProbeOutcome {
    /// Modern discovery succeeded.
    Ready,
    /// Modern discovery failed with a recognized, non-fallback error.
    ModernError(McpError),
    /// The peer did not recognize modern discovery and the policy allows
    /// one legacy handshake.
    FallbackEligible,
}

fn alloc_id(counter: &AtomicU64) -> RequestId {
    counter.fetch_add(1, Ordering::Relaxed) + 1
}

/// Clears the keyed in-flight call on drop, including dropped futures.
struct ActiveGuard<'a> {
    session: &'a McpSession,
    key: u64,
}

impl Drop for ActiveGuard<'_> {
    fn drop(&mut self) {
        let mut active = self
            .session
            .active
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if matches!(*active, Some((key, _)) if key == self.key) {
            *active = None;
        }
    }
}

fn inject_modern_meta(params: Option<Value>) -> Value {
    let mut map = match params {
        Some(Value::Object(map)) => map,
        _ => serde_json::Map::new(),
    };
    let meta = json!({
        "io.modelcontextprotocol/protocolVersion": MODERN_VERSION,
        "io.modelcontextprotocol/clientCapabilities": {},
        "io.modelcontextprotocol/clientInfo": {
            "name": CLIENT_NAME,
            "version": CLIENT_VERSION,
        },
    });
    map.insert("_meta".into(), meta);
    Value::Object(map)
}

fn scrub_response(response: &mut RpcResponse, redactor: &Redactor) {
    if let RpcPayload::Error(error) = &mut response.payload {
        error.message = redactor.scrub(&error.message);
        if let Some(data) = error.data.as_mut() {
            redactor.scrub_value(data);
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn request_raw(
    transport: &Arc<dyn Transport>,
    mode: ProtocolMode,
    id: RequestId,
    method: &str,
    params: Option<Value>,
    mcp_name: Option<&str>,
    param_headers: Vec<(String, String)>,
    deadline: Instant,
    redactor: &Redactor,
) -> Result<RpcResponse, McpError> {
    if Instant::now() >= deadline {
        return Err(McpError::Timeout);
    }
    let params = match mode {
        ProtocolMode::Modern => Some(inject_modern_meta(params)),
        ProtocolMode::Legacy => params,
    };
    let (mcp_name_header, param_headers) = match mode {
        ProtocolMode::Modern => (mcp_name.map(encode_mcp_header_value), param_headers),
        ProtocolMode::Legacy => (None, Vec::new()),
    };
    let wire = WireRequest {
        id,
        method: method.to_string(),
        params,
        route: RouteMeta {
            mode,
            mcp_name_header,
            param_headers,
        },
        deadline,
    };
    let future = transport.request(wire);
    match tokio::time::timeout_at(tokio::time::Instant::from_std(deadline), future).await {
        Ok(result) => result.map(|mut response| {
            scrub_response(&mut response, redactor);
            response
        }),
        Err(_) => {
            let _ = tokio::time::timeout(
                Duration::from_millis(250),
                transport.cancel(id, mode, Some("timeout".into())),
            )
            .await;
            Err(McpError::Timeout)
        }
    }
}

async fn notify_raw(
    transport: &Arc<dyn Transport>,
    mode: ProtocolMode,
    notification: RpcNotification,
    deadline: Instant,
) -> Result<(), McpError> {
    if Instant::now() >= deadline {
        return Err(McpError::Timeout);
    }
    let wire = WireNotification {
        notification,
        mode,
        deadline,
    };
    match tokio::time::timeout_at(
        tokio::time::Instant::from_std(deadline),
        transport.notify(wire),
    )
    .await
    {
        Ok(result) => result,
        Err(_) => Err(McpError::Timeout),
    }
}

/// Parses the freshness metadata of one discovery or `tools/list` result.
///
/// `ttlMs` is returned for the catalog. `cacheScope` is validated but never
/// retained: Nexi keeps no shared caches, so a `private` scope is never widened
/// by reuse in another authorization context.
fn parse_ttl_ms(map: &serde_json::Map<String, Value>) -> Result<u64, McpError> {
    let ttl_ms = match map.get("ttlMs") {
        None | Some(Value::Null) => 0,
        Some(value) => {
            if let Some(number) = value.as_u64() {
                number
            } else if let Some(number) = value.as_i64() {
                if number < 0 { 0 } else { number as u64 }
            } else {
                return Err(McpError::ProtocolViolation(
                    "ttlMs must be an integer".into(),
                ));
            }
        }
    };
    match map.get("cacheScope") {
        None | Some(Value::Null) => {}
        Some(Value::String(scope)) if scope == "public" || scope == "private" => {}
        Some(_) => {
            return Err(McpError::ProtocolViolation(
                "cacheScope must be public or private".into(),
            ));
        }
    };
    Ok(ttl_ms)
}

/// Validates one discovery or `initialize` result and returns the negotiated
/// era.
///
/// Only what the client acts on is retained: the negotiated protocol version,
/// the tools capability and the freshness metadata. Self-reported server
/// identity, instructions and the remaining capabilities are never stored,
/// published, or used as instructions or grants, but malformed values still
/// fail closed.
fn parse_negotiated(result: &Value, mode: ProtocolMode) -> Result<ProtocolMode, McpError> {
    check_result_type(result)?;
    let map = result
        .as_object()
        .ok_or_else(|| McpError::ProtocolViolation("discovery result must be an object".into()))?;

    match mode {
        ProtocolMode::Modern => {
            let supported = map
                .get("supportedVersions")
                .and_then(Value::as_array)
                .ok_or_else(|| {
                    McpError::ProtocolViolation(
                        "discovery result is missing supportedVersions".into(),
                    )
                })?;
            let mut supported_version = false;
            for entry in supported {
                let version = entry.as_str().ok_or_else(|| {
                    McpError::ProtocolViolation("supportedVersions entries must be strings".into())
                })?;
                if version == MODERN_VERSION {
                    supported_version = true;
                }
            }
            if !supported_version {
                return Err(McpError::UnsupportedVersion(format!(
                    "server does not support protocol {MODERN_VERSION}"
                )));
            }
        }
        ProtocolMode::Legacy => {
            let version = map
                .get("protocolVersion")
                .and_then(Value::as_str)
                .ok_or_else(|| {
                    McpError::ProtocolViolation(
                        "initialize result is missing protocolVersion".into(),
                    )
                })?;
            if !matches!(version, LEGACY_VERSION | "2025-06-18" | "2025-03-26") {
                return Err(McpError::UnsupportedVersion(
                    "server negotiated an unsupported protocol version".into(),
                ));
            }
        }
    }

    let capabilities = map
        .get("capabilities")
        .and_then(Value::as_object)
        .ok_or_else(|| {
            McpError::ProtocolViolation("discovery result is missing capabilities".into())
        })?;
    match capabilities.get("tools") {
        Some(Value::Object(_)) => {}
        Some(_) => {
            return Err(McpError::ProtocolViolation(
                "capabilities.tools must be an object".into(),
            ));
        }
        None => {
            return Err(McpError::Unavailable(
                "server does not advertise the tools capability".into(),
            ));
        }
    }
    match map.get("instructions") {
        None | Some(Value::Null) | Some(Value::String(_)) => {}
        Some(_) => {
            return Err(McpError::ProtocolViolation(
                "instructions must be a string".into(),
            ));
        }
    }
    if mode == ProtocolMode::Modern {
        parse_ttl_ms(map)?;
    }
    Ok(mode)
}

fn modern_error_to_mcp(error: RpcError) -> McpError {
    match error.code {
        -32022 => McpError::UnsupportedVersion(format!(
            "server does not support protocol {MODERN_VERSION}"
        )),
        -32021 => McpError::Unavailable("server requires an unsupported client capability".into()),
        -32020 => McpError::ProtocolViolation("server rejected request headers".into()),
        _ if is_recognized_modern_error(&error) => McpError::ProtocolViolation(
            "server rejected the request with a modern MCP error".into(),
        ),
        _ => McpError::Rpc(error),
    }
}

async fn modern_discover(
    transport: &Arc<dyn Transport>,
    counter: &AtomicU64,
    redactor: &Redactor,
    deadline: Instant,
) -> Result<ProtocolMode, McpError> {
    let id = alloc_id(counter);
    let response = request_raw(
        transport,
        ProtocolMode::Modern,
        id,
        "server/discover",
        None,
        None,
        Vec::new(),
        deadline,
        redactor,
    )
    .await
    .map_err(|error| match error {
        McpError::LegacyEligible(_) => McpError::UnsupportedVersion(format!(
            "server does not support protocol {MODERN_VERSION}"
        )),
        other => other,
    })?;
    match response.payload {
        RpcPayload::Result(result) => parse_negotiated(&result, ProtocolMode::Modern),
        RpcPayload::Error(error) => Err(modern_error_to_mcp(error)),
    }
}

async fn modern_probe(
    transport: &Arc<dyn Transport>,
    counter: &AtomicU64,
    redactor: &Redactor,
    deadline: Instant,
) -> ProbeOutcome {
    let id = alloc_id(counter);
    match request_raw(
        transport,
        ProtocolMode::Modern,
        id,
        "server/discover",
        None,
        None,
        Vec::new(),
        deadline,
        redactor,
    )
    .await
    {
        Ok(RpcResponse {
            payload: RpcPayload::Result(result),
            ..
        }) => match parse_negotiated(&result, ProtocolMode::Modern) {
            Ok(_) => ProbeOutcome::Ready,
            Err(error) => ProbeOutcome::ModernError(error),
        },
        Ok(RpcResponse {
            payload: RpcPayload::Error(error),
            ..
        }) => {
            if is_recognized_modern_error(&error) {
                ProbeOutcome::ModernError(modern_error_to_mcp(error))
            } else if transport.kind() == TransportKind::Stdio || error.code == -32601 {
                ProbeOutcome::FallbackEligible
            } else {
                ProbeOutcome::ModernError(McpError::Rpc(error))
            }
        }
        Err(McpError::LegacyEligible(_)) => ProbeOutcome::FallbackEligible,
        Err(McpError::Timeout) if transport.kind() == TransportKind::Stdio => {
            ProbeOutcome::FallbackEligible
        }
        Err(error) => ProbeOutcome::ModernError(error),
    }
}

async fn legacy_handshake(
    transport: &Arc<dyn Transport>,
    counter: &AtomicU64,
    redactor: &Redactor,
    deadline: Instant,
) -> Result<ProtocolMode, McpError> {
    let id = alloc_id(counter);
    let params = json!({
        "protocolVersion": LEGACY_VERSION,
        "capabilities": {},
        "clientInfo": {
            "name": CLIENT_NAME,
            "version": CLIENT_VERSION,
        },
    });
    let response = request_raw(
        transport,
        ProtocolMode::Legacy,
        id,
        "initialize",
        Some(params),
        None,
        Vec::new(),
        deadline,
        redactor,
    )
    .await?;
    let mode = match response.payload {
        RpcPayload::Result(result) => parse_negotiated(&result, ProtocolMode::Legacy)?,
        RpcPayload::Error(error) => {
            if is_recognized_modern_error(&error) {
                return Err(modern_error_to_mcp(error));
            }
            return Err(McpError::Rpc(error));
        }
    };
    let notification = RpcNotification {
        method: "notifications/initialized".into(),
        params: None,
    };
    notify_raw(transport, ProtocolMode::Legacy, notification, deadline).await?;
    Ok(mode)
}

/// One live MCP protocol session over a transport.
pub struct McpSession {
    transport: Arc<dyn Transport>,
    config: SessionConfig,
    /// Negotiated protocol era. Read by every request the session sends.
    pub(crate) mode: ProtocolMode,
    next_id: AtomicU64,
    active: Mutex<Option<(u64, RequestId)>>,
    closed: AtomicBool,
}

impl McpSession {
    /// Negotiates the protocol and returns a ready session.
    ///
    /// In `auto` mode the modern `server/discover` probe runs first. On stdio
    /// an unrecognized JSON-RPC error or probe timeout permits exactly one
    /// legacy handshake; on HTTP only a transport-reported
    /// [`McpError::LegacyEligible`] permits it. Recognized modern errors,
    /// disjoint version sets, authentication failures, redirects, TLS
    /// failures, transport failures and protocol corruption never downgrade.
    pub async fn connect(
        transport: Arc<dyn Transport>,
        config: SessionConfig,
    ) -> Result<Self, McpError> {
        let deadline = Instant::now() + config.startup_timeout;
        let counter = AtomicU64::new(0);
        let mode = match config.preference.pinned() {
            Some(ProtocolMode::Modern) => {
                modern_discover(&transport, &counter, &config.redactor, deadline).await?
            }
            Some(ProtocolMode::Legacy) => {
                legacy_handshake(&transport, &counter, &config.redactor, deadline).await?
            }
            None => {
                let now = Instant::now();
                let probe_deadline = match transport.kind() {
                    TransportKind::Stdio => {
                        let remaining = deadline.saturating_duration_since(now);
                        let capped = remaining
                            .checked_div(2)
                            .unwrap_or(remaining)
                            .min(Duration::from_millis(PROBE_MAX_MS));
                        now + capped
                    }
                    TransportKind::Http => deadline,
                };
                match modern_probe(&transport, &counter, &config.redactor, probe_deadline).await {
                    ProbeOutcome::Ready => ProtocolMode::Modern,
                    ProbeOutcome::ModernError(error) => return Err(error),
                    ProbeOutcome::FallbackEligible => {
                        if Instant::now() >= deadline {
                            return Err(McpError::Timeout);
                        }
                        legacy_handshake(&transport, &counter, &config.redactor, deadline).await?
                    }
                }
            }
        };
        Ok(Self {
            transport,
            config,
            mode,
            next_id: counter,
            active: Mutex::new(None),
            closed: AtomicBool::new(false),
        })
    }

    /// Enumerates `tools/list` to completion, validates, filters and sorts.
    ///
    /// Follows opaque cursors up to [`MAX_PAGES`], rejects cycles, duplicate
    /// names, partial pages and over-budget catalogs, excludes invalid tools
    /// with safe reasons and enforces the advertised-tool and descriptor
    /// budgets. Never publishes a partial catalog on error.
    pub async fn list_tools(
        &self,
        filter: &ToolFilter,
        deadline: Instant,
    ) -> Result<ToolCatalog, McpError> {
        if self.closed.load(Ordering::SeqCst) {
            return Err(McpError::Unavailable("MCP session is closed".into()));
        }
        let mode = self.mode;
        let mut cursor: Option<String> = None;
        let mut seen_cursors: BTreeSet<String> = BTreeSet::new();
        let mut pages = 0usize;
        let mut raw_count = 0usize;
        let mut names: BTreeSet<String> = BTreeSet::new();
        let mut tools: Vec<ToolDef> = Vec::new();
        let mut excluded: Vec<ExcludedTool> = Vec::new();
        let mut ttl_min: Option<u64> = None;
        let mut descriptor_bytes = 0usize;

        loop {
            pages += 1;
            if pages > MAX_PAGES {
                return Err(McpError::Budget(format!(
                    "tools/list exceeded {MAX_PAGES} pages; use allow_tools to filter tools"
                )));
            }
            let params = cursor.as_ref().map(|cursor| json!({ "cursor": cursor }));
            let id = alloc_id(&self.next_id);
            let response = request_raw(
                &self.transport,
                mode,
                id,
                "tools/list",
                params,
                None,
                Vec::new(),
                deadline,
                &self.config.redactor,
            )
            .await?;
            let result = match response.payload {
                RpcPayload::Result(result) => result,
                RpcPayload::Error(error) => return Err(McpError::Rpc(error)),
            };
            let map = result.as_object().ok_or_else(|| {
                McpError::ProtocolViolation("tools/list result must be an object".into())
            })?;
            check_result_type(&result)?;
            let page_ttl = parse_ttl_ms(map)?;
            ttl_min = Some(match ttl_min {
                Some(current) => current.min(page_ttl),
                None => page_ttl,
            });
            let list = map.get("tools").and_then(Value::as_array).ok_or_else(|| {
                McpError::ProtocolViolation("tools/list result is missing tools".into())
            })?;
            for item in list {
                raw_count += 1;
                if raw_count > MAX_DISCOVERED_TOOLS {
                    return Err(McpError::Budget(format!(
                        "server advertises more than {MAX_DISCOVERED_TOOLS} tools; use allow_tools to filter tools"
                    )));
                }
                let object = item.as_object().ok_or_else(|| {
                    McpError::ProtocolViolation(
                        "tools/list returned a non-object tool entry".into(),
                    )
                })?;
                let name = object.get("name").and_then(Value::as_str).ok_or_else(|| {
                    McpError::ProtocolViolation(
                        "tools/list returned a tool without a string name".into(),
                    )
                })?;
                if !names.insert(name.to_string()) {
                    return Err(McpError::ProtocolViolation(
                        "tools/list returned a duplicate tool name".into(),
                    ));
                }
                if !filter.allows(name) {
                    continue;
                }
                match tools::parse_tool(&self.config.server, item, &self.config.redactor) {
                    Ok(tool) => {
                        if tools.len() + 1 > MAX_ADVERTISED_TOOLS {
                            return Err(McpError::Budget(format!(
                                "server advertises more than {MAX_ADVERTISED_TOOLS} eligible tools; use allow_tools to filter tools"
                            )));
                        }
                        let item_bytes = tool.descriptor_bytes();
                        if item_bytes > MAX_DESCRIPTOR_BYTES {
                            return Err(McpError::Budget(format!(
                                "tool descriptor exceeds the {MAX_DESCRIPTOR_BYTES} byte limit"
                            )));
                        }
                        descriptor_bytes = descriptor_bytes.saturating_add(item_bytes);
                        if descriptor_bytes > 16 * 1024 * 1024 {
                            return Err(McpError::Budget(
                                "eligible tool descriptors exceed the 16 MiB server budget; use allow_tools to filter tools".into(),
                            ));
                        }
                        tools.push(tool);
                    }
                    Err(reason) => {
                        let reason = self.config.redactor.scrub(&sanitize_line(&reason, 200));
                        excluded.push(ExcludedTool {
                            name: name.to_string(),
                            reason,
                        });
                    }
                }
            }
            match map.get("nextCursor") {
                None | Some(Value::Null) => break,
                Some(Value::String(next)) => {
                    if !seen_cursors.insert(next.clone()) {
                        return Err(McpError::ProtocolViolation(
                            "tools/list pagination cycle detected".into(),
                        ));
                    }
                    cursor = Some(next.clone());
                }
                Some(_) => {
                    return Err(McpError::ProtocolViolation(
                        "nextCursor must be a string".into(),
                    ));
                }
            }
        }

        tools.sort_by(|left, right| {
            left.server
                .cmp(&right.server)
                .then_with(|| left.name.cmp(&right.name))
        });
        excluded.sort_by(|left, right| left.name.cmp(&right.name));
        Ok(ToolCatalog {
            tools,
            excluded,
            ttl_ms: ttl_min.unwrap_or(0),
        })
    }

    /// Calls one tool after local argument and header validation.
    ///
    /// Unkeyed convenience for in-crate protocol tests. Production callers use
    /// [`McpSession::call_tool_keyed`] so the manager can cancel a tracked call.
    #[cfg(test)]
    pub async fn call_tool(
        &self,
        tool: &ToolDef,
        arguments: &Value,
        deadline: Instant,
    ) -> Result<ToolCallResult, McpError> {
        self.call_tool_inner(None, tool, arguments, deadline).await
    }

    /// Calls one tool, tracking `request_key` for [`McpSession::cancel_keyed`].
    pub(crate) async fn call_tool_keyed(
        &self,
        request_key: u64,
        tool: &ToolDef,
        arguments: &Value,
        deadline: Instant,
    ) -> Result<ToolCallResult, McpError> {
        self.call_tool_inner(Some(request_key), tool, arguments, deadline)
            .await
    }

    async fn call_tool_inner(
        &self,
        request_key: Option<u64>,
        tool: &ToolDef,
        arguments: &Value,
        deadline: Instant,
    ) -> Result<ToolCallResult, McpError> {
        if self.closed.load(Ordering::SeqCst) {
            return Err(McpError::Unavailable("MCP session is closed".into()));
        }
        if tool.server != self.config.server {
            return Err(McpError::Denied(
                "tool belongs to a different server".into(),
            ));
        }
        let specs = schema::validate_arguments_with_headers(&tool.input_schema, arguments)
            .map_err(McpError::InvalidArguments)?;
        let param_headers = if self.mode == ProtocolMode::Modern {
            schema::header_values(&specs, arguments).map_err(McpError::InvalidArguments)?
        } else {
            Vec::new()
        };
        let params = json!({
            "name": tool.name,
            "arguments": arguments,
        });
        let id = alloc_id(&self.next_id);
        if let Some(key) = request_key {
            *self
                .active
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some((key, id));
        }
        let _active = request_key.map(|key| ActiveGuard { session: self, key });
        let outcome = request_raw(
            &self.transport,
            self.mode,
            id,
            "tools/call",
            Some(params),
            Some(&tool.name),
            param_headers,
            deadline,
            &self.config.redactor,
        )
        .await;
        let response = match outcome {
            Ok(response) => response,
            Err(McpError::Timeout) => {
                return Err(McpError::UnknownOutcome(
                    "tool call timed out before a response".into(),
                ));
            }
            Err(McpError::Cancelled) => {
                return Err(McpError::UnknownOutcome(
                    "tool call was cancelled after dispatch".into(),
                ));
            }
            Err(error) => return Err(error),
        };
        match response.payload {
            RpcPayload::Result(result) => {
                tools::normalize_call_result(&result, tool, &self.config.redactor)
            }
            RpcPayload::Error(error) => Err(McpError::Rpc(error)),
        }
    }

    /// Best-effort cancellation for the call tracked under `request_key`.
    pub(crate) async fn cancel_keyed(&self, request_key: u64) -> Result<(), McpError> {
        let internal = {
            let active = self
                .active
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            match *active {
                Some((key, id)) if key == request_key => Some(id),
                _ => None,
            }
        };
        if let Some(id) = internal {
            let _ = self
                .transport
                .cancel(id, self.mode, Some("cancelled".into()))
                .await;
        }
        Ok(())
    }

    /// Freshly re-discovers tools and rejects a changed or missing descriptor.
    pub async fn revalidate_tool(
        &self,
        tool: &ToolDef,
        filter: &ToolFilter,
        deadline: Instant,
    ) -> Result<ToolCatalog, McpError> {
        let catalog = self.list_tools(filter, deadline).await?;
        match catalog.get(&tool.name) {
            Some(fresh) if fresh == tool => Ok(catalog),
            Some(_) => Err(McpError::Stale(
                "tool definition changed since discovery".into(),
            )),
            None => Err(McpError::Stale(
                "tool is no longer advertised by the server".into(),
            )),
        }
    }

    /// Drains server-initiated notifications buffered by the transport.
    pub fn drain_notifications(&self) -> Vec<RpcNotification> {
        self.transport.drain_notifications()
    }

    /// Closes the session and its transport. Idempotent.
    pub async fn close(&self) {
        if self.closed.swap(true, Ordering::SeqCst) {
            return;
        }
        *self
            .active
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
        let _ = self.transport.close().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mcp::protocol::RpcPayload;
    use std::collections::VecDeque;

    struct QueueTransport {
        kind: TransportKind,
        replies: Mutex<VecDeque<Result<RpcResponse, McpError>>>,
        methods: Mutex<Vec<String>>,
    }

    impl Transport for QueueTransport {
        fn kind(&self) -> TransportKind {
            self.kind
        }

        fn request(
            &self,
            request: WireRequest,
        ) -> crate::mcp::protocol::BoxFuture<'_, Result<RpcResponse, McpError>> {
            self.methods.lock().unwrap().push(request.method);
            let next = self.replies.lock().unwrap().pop_front().unwrap();
            Box::pin(async move { next })
        }

        fn notify(
            &self,
            _: WireNotification,
        ) -> crate::mcp::protocol::BoxFuture<'_, Result<(), McpError>> {
            Box::pin(async { Ok(()) })
        }

        fn cancel(
            &self,
            _: RequestId,
            _: ProtocolMode,
            _: Option<String>,
        ) -> crate::mcp::protocol::BoxFuture<'_, Result<(), McpError>> {
            Box::pin(async { Ok(()) })
        }

        fn close(&self) -> crate::mcp::protocol::BoxFuture<'_, Result<(), McpError>> {
            Box::pin(async { Ok(()) })
        }

        fn drain_notifications(&self) -> Vec<RpcNotification> {
            Vec::new()
        }
    }

    #[tokio::test]
    async fn auto_http_falls_back_on_method_not_found_and_accepts_older_legacy_versions() {
        for version in ["2025-11-25", "2025-06-18", "2025-03-26"] {
            let transport = Arc::new(QueueTransport {
                kind: TransportKind::Http,
                replies: Mutex::new(VecDeque::from([
                    Ok(RpcResponse {
                        id: 1,
                        payload: RpcPayload::Error(RpcError {
                            code: -32601,
                            message: "Method not found".into(),
                            data: None,
                        }),
                    }),
                    Ok(RpcResponse {
                        id: 2,
                        payload: RpcPayload::Result(json!({
                            "protocolVersion": version,
                            "capabilities": {"tools": {}},
                        })),
                    }),
                ])),
                methods: Mutex::new(Vec::new()),
            });
            let cfg = SessionConfig {
                server: "s".into(),
                preference: ProtocolPreference::Auto,
                startup_timeout: Duration::from_secs(2),
                redactor: Redactor::new(),
            };
            let session = McpSession::connect(transport.clone(), cfg)
                .await
                .unwrap_or_else(|e| panic!("version {version} failed: {e:?}"));
            assert_eq!(session.mode, ProtocolMode::Legacy);
            assert_eq!(
                *transport.methods.lock().unwrap(),
                vec!["server/discover", "initialize"]
            );
        }
    }
}
