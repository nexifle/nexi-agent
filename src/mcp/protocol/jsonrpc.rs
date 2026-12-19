//! JSON-RPC 2.0 envelope types, strict parsing and compact encoding.

use super::{MAX_FRAME_BYTES, MAX_JSON_DEPTH, McpError};
use serde_json::Value;

/// Unique JSON-RPC request identifier allocated by the protocol layer.
pub type RequestId = u64;

/// A JSON-RPC 2.0 request issued by Nexi.
#[derive(Clone, Debug, PartialEq)]
pub struct RpcRequest {
    /// Request identifier.
    pub id: RequestId,
    /// JSON-RPC method name.
    pub method: String,
    /// Optional params object.
    pub params: Option<Value>,
}

/// A JSON-RPC 2.0 notification (no identifier, no response expected).
#[derive(Clone, Debug, PartialEq)]
pub struct RpcNotification {
    /// JSON-RPC method name.
    pub method: String,
    /// Optional params object.
    pub params: Option<Value>,
}

/// A JSON-RPC 2.0 error object.
#[derive(Clone, Debug, PartialEq)]
pub struct RpcError {
    /// Numeric error code.
    pub code: i32,
    /// Sanitized human-readable message.
    pub message: String,
    /// Optional structured error data.
    pub data: Option<Value>,
}

/// Payload of a JSON-RPC response: exactly one of result or error.
#[derive(Clone, Debug, PartialEq)]
pub enum RpcPayload {
    /// Successful result object.
    Result(Value),
    /// JSON-RPC error object.
    Error(RpcError),
}

/// A JSON-RPC 2.0 response correlated by identifier.
#[derive(Clone, Debug, PartialEq)]
pub struct RpcResponse {
    /// Correlated request identifier.
    pub id: RequestId,
    /// Result or error payload.
    pub payload: RpcPayload,
}

/// Any JSON-RPC 2.0 message received from a peer.
#[derive(Clone, Debug, PartialEq)]
pub enum RpcMessage {
    /// Response to a client request.
    Response(RpcResponse),
    /// Server-initiated notification.
    Notification(RpcNotification),
    /// Server-initiated request. Nexi never executes these.
    PeerRequest(RpcRequest),
}

fn violation(message: &str) -> McpError {
    McpError::ProtocolViolation(message.to_string())
}

/// Rejects JSON values nested deeper than [`MAX_JSON_DEPTH`].
///
/// Uses an explicit stack so deeply nested peer input cannot overflow the call
/// stack while the limit is checked.
pub fn check_json_depth(value: &Value) -> Result<(), McpError> {
    let mut stack: Vec<(&Value, usize)> = vec![(value, 1)];
    while let Some((current, depth)) = stack.pop() {
        if depth > MAX_JSON_DEPTH {
            return Err(McpError::Budget(format!(
                "JSON nesting depth exceeds the limit of {MAX_JSON_DEPTH}"
            )));
        }
        match current {
            Value::Object(map) => {
                for child in map.values() {
                    stack.push((child, depth + 1));
                }
            }
            Value::Array(items) => {
                for child in items {
                    stack.push((child, depth + 1));
                }
            }
            _ => {}
        }
    }
    Ok(())
}

fn parse_params(map: &serde_json::Map<String, Value>) -> Result<Option<Value>, McpError> {
    match map.get("params") {
        None => Ok(None),
        Some(Value::Object(_)) => Ok(Some(map["params"].clone())),
        Some(_) => Err(violation("params must be a JSON object")),
    }
}

fn parse_id(value: &Value) -> Result<RequestId, McpError> {
    value
        .as_u64()
        .ok_or_else(|| violation("request id must be a non-negative integer"))
}

fn parse_error_object(value: &Value) -> Result<RpcError, McpError> {
    let map = value
        .as_object()
        .ok_or_else(|| violation("error must be a JSON object"))?;
    for key in map.keys() {
        if !matches!(key.as_str(), "code" | "message" | "data") {
            return Err(violation("error object contains an unknown field"));
        }
    }
    let code = map
        .get("code")
        .and_then(Value::as_i64)
        .and_then(|code| i32::try_from(code).ok())
        .ok_or_else(|| violation("error code must be a 32-bit integer"))?;
    let message = map
        .get("message")
        .and_then(Value::as_str)
        .ok_or_else(|| violation("error message must be a string"))?
        .to_string();
    let data = map.get("data").cloned();
    Ok(RpcError {
        code,
        message,
        data,
    })
}

/// Parses and validates a decoded JSON value as a JSON-RPC 2.0 message.
///
/// Rejects batches, unknown top-level keys, non-`2.0` envelopes, non-object
/// params/results, malformed error objects, non-numeric response identifiers
/// and excessive nesting. Peer-initiated requests are reported as
/// [`RpcMessage::PeerRequest`]; callers must fail closed and never execute them.
pub fn parse_message(value: Value) -> Result<RpcMessage, McpError> {
    check_json_depth(&value)?;
    let map = match &value {
        Value::Object(map) => map,
        Value::Array(_) => return Err(violation("JSON-RPC batches are not supported")),
        _ => return Err(violation("JSON-RPC message must be an object")),
    };
    if map.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
        return Err(violation("JSON-RPC envelope must declare jsonrpc 2.0"));
    }
    let has_method = map.contains_key("method");
    let has_id = map.contains_key("id");
    let has_result = map.contains_key("result");
    let has_error = map.contains_key("error");

    if has_method {
        if has_result || has_error {
            return Err(violation(
                "request or notification must not carry result or error",
            ));
        }
        for key in map.keys() {
            if !matches!(key.as_str(), "jsonrpc" | "id" | "method" | "params") {
                return Err(violation("message contains an unknown top-level field"));
            }
        }
        let method = map
            .get("method")
            .and_then(Value::as_str)
            .filter(|method| !method.is_empty())
            .ok_or_else(|| violation("method must be a non-empty string"))?
            .to_string();
        let params = parse_params(map)?;
        return if has_id {
            let id = parse_id(&map["id"])?;
            Ok(RpcMessage::PeerRequest(RpcRequest { id, method, params }))
        } else {
            Ok(RpcMessage::Notification(RpcNotification { method, params }))
        };
    }

    if !has_id {
        return Err(violation("JSON-RPC message has neither method nor id"));
    }
    for key in map.keys() {
        if !matches!(key.as_str(), "jsonrpc" | "id" | "result" | "error") {
            return Err(violation("response contains an unknown top-level field"));
        }
    }
    if has_result == has_error {
        return Err(violation(
            "response must contain exactly one of result or error",
        ));
    }
    let id = parse_id(&map["id"])?;
    let payload = if has_result {
        let result = map["result"].clone();
        if !result.is_object() {
            return Err(violation("result must be a JSON object"));
        }
        RpcPayload::Result(result)
    } else {
        RpcPayload::Error(parse_error_object(&map["error"])?)
    };
    Ok(RpcMessage::Response(RpcResponse { id, payload }))
}

/// Parses a UTF-8 JSON-RPC frame from text, enforcing frame and depth limits.
pub fn parse_message_str(text: &str) -> Result<RpcMessage, McpError> {
    if text.len() > MAX_FRAME_BYTES {
        return Err(McpError::Budget(format!(
            "JSON frame exceeds the {MAX_FRAME_BYTES} byte limit"
        )));
    }
    let value: Value =
        serde_json::from_str(text).map_err(|_| violation("invalid JSON in JSON-RPC frame"))?;
    parse_message(value)
}

/// Serializes a JSON value as compact JSON with depth and frame checks.
pub fn encode_value(value: &Value) -> Result<String, McpError> {
    check_json_depth(value)?;
    let text =
        serde_json::to_string(value).map_err(|_| violation("failed to serialize JSON value"))?;
    if text.len() > MAX_FRAME_BYTES {
        return Err(McpError::Budget(format!(
            "JSON message exceeds the {MAX_FRAME_BYTES} byte limit"
        )));
    }
    if text.contains('\n') || text.contains('\r') {
        return Err(violation(
            "serialized JSON message contains an embedded line break",
        ));
    }
    Ok(text)
}

/// Serializes a JSON-RPC request as a compact single-line JSON string.
pub fn encode_request(request: &RpcRequest) -> Result<String, McpError> {
    if request.method.is_empty() {
        return Err(violation("method must be a non-empty string"));
    }
    let mut map = serde_json::Map::new();
    map.insert("jsonrpc".into(), Value::String("2.0".into()));
    map.insert("id".into(), Value::from(request.id));
    map.insert("method".into(), Value::String(request.method.clone()));
    if let Some(params) = &request.params {
        if !params.is_object() {
            return Err(violation("params must be a JSON object"));
        }
        map.insert("params".into(), params.clone());
    }
    encode_value(&Value::Object(map))
}

/// Serializes a JSON-RPC notification as a compact single-line JSON string.
pub fn encode_notification(notification: &RpcNotification) -> Result<String, McpError> {
    if notification.method.is_empty() {
        return Err(violation("method must be a non-empty string"));
    }
    let mut map = serde_json::Map::new();
    map.insert("jsonrpc".into(), Value::String("2.0".into()));
    map.insert("method".into(), Value::String(notification.method.clone()));
    if let Some(params) = &notification.params {
        if !params.is_object() {
            return Err(violation("params must be a JSON object"));
        }
        map.insert("params".into(), params.clone());
    }
    encode_value(&Value::Object(map))
}

/// Validates the `resultType` field of a result object.
///
/// An absent field is treated as `"complete"` for backward compatibility.
/// `"input_required"` is rejected with
/// [`McpError::UnsupportedInteraction`]; unknown values fail closed.
pub fn check_result_type(result: &Value) -> Result<(), McpError> {
    match result.get("resultType") {
        None => Ok(()),
        Some(Value::String(kind)) if kind == "complete" => Ok(()),
        Some(Value::String(kind)) if kind == "input_required" => Err(
            McpError::UnsupportedInteraction("server requested an unsupported interaction".into()),
        ),
        Some(Value::String(_)) => Err(violation("unrecognized resultType")),
        Some(_) => Err(violation("resultType must be a string")),
    }
}

/// True when `err` is a recognized modern (2026-07-28) MCP error code.
///
/// The modern specification reserves `-32020..=-32099` for protocol-defined
/// errors (`HeaderMismatch`, `MissingRequiredClientCapability`,
/// `UnsupportedProtocolVersion`, ...). Legacy servers answer unknown
/// pre-initialize requests with implementation-defined codes outside this
/// range, so this predicate distinguishes a modern rejection from a legacy
/// server without keying on one code.
pub fn is_recognized_modern_error(err: &RpcError) -> bool {
    (-32099..=-32020).contains(&err.code)
}
