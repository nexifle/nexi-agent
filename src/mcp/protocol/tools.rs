//! Tool descriptors, catalogs, argument filters and call-result normalization.

use super::jsonrpc::check_result_type;
use super::schema::{self, HeaderSpec};
use super::scrub::{append_bounded, sanitize_line, sanitize_text, truncate_with_marker};
use super::{MAX_TOOL_TEXT_BYTES, McpError, Redactor};
use serde_json::Value;
use std::collections::BTreeSet;

/// Marker appended when tool output is truncated.
pub(crate) const TRUNCATION_MARKER: &str = "\n[truncated]";
/// Maximum number of content blocks processed per tool result.
const MAX_CONTENT_BLOCKS: usize = 1024;
/// Maximum length of a tool name in characters.
const MAX_TOOL_NAME_CHARS: usize = 128;

/// Filter applied to original tool names from `allow_tools`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum ToolFilter {
    /// Every eligible tool is allowed.
    #[default]
    All,
    /// Only the exact original names in the set are allowed (empty = none).
    Only(BTreeSet<String>),
}

impl ToolFilter {
    /// Builds a filter from the optional `allow_tools` configuration list.
    pub fn from_allow_tools(allow: Option<&[String]>) -> Self {
        match allow {
            None => Self::All,
            Some(names) => Self::Only(names.iter().cloned().collect()),
        }
    }

    /// True when `name` (an exact original tool name) is selected.
    pub fn allows(&self, name: &str) -> bool {
        match self {
            Self::All => true,
            Self::Only(names) => names.contains(name),
        }
    }
}

/// Validated tool definition owned by one server catalog.
#[derive(Clone, Debug, PartialEq)]
pub struct ToolDef {
    /// Owning MCP server name.
    pub server: String,
    /// Original tool name from the server.
    pub name: String,
    /// Optional sanitized title.
    pub title: Option<String>,
    /// Optional sanitized description.
    pub description: Option<String>,
    /// Validated JSON Schema subset for object arguments.
    pub input_schema: Value,
    /// Validated JSON Schema subset for structured output, when declared.
    pub output_schema: Option<Value>,
    /// Validated `x-mcp-header` specs derived from `inputSchema`.
    pub(crate) headers: Vec<HeaderSpec>,
}

impl ToolDef {
    /// Sanitized provenance description shown to the model and in reviews.
    pub fn provider_description(&self, redactor: &Redactor) -> String {
        let mut text = format!(
            "MCP server \"{}\" tool \"{}\"",
            sanitize_line(&redactor.scrub(&self.server), 64),
            sanitize_line(&redactor.scrub(&self.name), MAX_TOOL_NAME_CHARS)
        );
        if let Some(description) = &self.description {
            let line = sanitize_line(&redactor.scrub(description), 1024);
            if !line.is_empty() {
                text.push_str(": ");
                text.push_str(&line);
            }
        }
        text
    }

    /// Serialized size of the descriptor as advertised to the provider.
    pub(crate) fn descriptor_bytes(&self) -> usize {
        let value = serde_json::json!({
            "name": self.name,
            "title": self.title,
            "description": self.description,
            "inputSchema": self.input_schema,
            "outputSchema": self.output_schema,
        });
        serde_json::to_string(&value)
            .map(|text| text.len())
            .unwrap_or(usize::MAX)
    }
}

/// Tool excluded during discovery, with a safe reason.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExcludedTool {
    /// Original tool name.
    pub name: String,
    /// Safe English reason for exclusion.
    pub reason: String,
}

/// Complete validated catalog for one server generation.
///
/// The server-declared `cacheScope` is validated but never retained: Nexi keeps
/// no shared caches, so a `private` scope is never widened by reuse.
#[derive(Clone, Debug)]
pub struct ToolCatalog {
    /// Advertised tools sorted by server and original name.
    pub tools: Vec<ToolDef>,
    /// Tools excluded during validation with a safe reason, sorted by name.
    pub excluded: Vec<ExcludedTool>,
    /// Conservative freshness TTL in milliseconds (0 = immediately stale).
    pub ttl_ms: u64,
}

impl ToolCatalog {
    /// Looks up an advertised tool by exact original name.
    pub fn get(&self, name: &str) -> Option<&ToolDef> {
        self.tools.iter().find(|tool| tool.name == name)
    }
}

/// Normalized result of one `tools/call`.
#[derive(Clone, Debug, PartialEq)]
pub struct ToolCallResult {
    /// True when the server marked the result as a tool error.
    pub is_error: bool,
    /// Bounded, sanitized text content (may include rendered structured JSON).
    pub text: String,
    /// Scrubbed structured content, when returned.
    pub structured: Option<Value>,
    /// Deterministic compact JSON for structured content when it fits budget.
    pub structured_json: Option<String>,
    /// True when text or structured content was truncated.
    pub truncated: bool,
}

impl ToolCallResult {
    /// Renders bounded text suitable for provider tool output.
    pub fn render_text(&self) -> String {
        let combined = match (&self.structured_json, self.text.is_empty()) {
            (Some(json), true) => json.clone(),
            (Some(json), false) => format!("{}\n{}", self.text, json),
            (None, _) => self.text.clone(),
        };
        let (bounded, _) = truncate_with_marker(&combined, MAX_TOOL_TEXT_BYTES, TRUNCATION_MARKER);
        bounded
    }
}

/// Parses, validates and scrubs one tool definition.
///
/// Returns a safe English reason when the tool must be excluded.
pub(crate) fn parse_tool(
    server: &str,
    value: &Value,
    redactor: &Redactor,
) -> Result<ToolDef, String> {
    let map = value
        .as_object()
        .ok_or_else(|| "tool definition must be an object".to_string())?;
    let name = map
        .get("name")
        .and_then(Value::as_str)
        .ok_or_else(|| "tool is missing a string name".to_string())?;
    if name.is_empty() {
        return Err("tool name is empty".into());
    }
    if name.chars().count() > MAX_TOOL_NAME_CHARS {
        return Err(format!(
            "tool name exceeds {MAX_TOOL_NAME_CHARS} characters"
        ));
    }
    if name.chars().any(char::is_control) {
        return Err("tool name contains control characters".into());
    }
    let title = match map.get("title") {
        None | Some(Value::Null) => None,
        Some(Value::String(text)) => Some(sanitize_text(&redactor.scrub(text))),
        Some(_) => return Err("tool title must be a string".into()),
    };
    let description = match map.get("description") {
        None | Some(Value::Null) => None,
        Some(Value::String(text)) => Some(sanitize_text(&redactor.scrub(text))),
        Some(_) => return Err("tool description must be a string".into()),
    };
    let input = map
        .get("inputSchema")
        .ok_or_else(|| "tool is missing inputSchema".to_string())?;
    if input.is_null() {
        return Err("inputSchema must be an object".into());
    }
    let mut headers = schema::validate_input_schema(input)?;
    let output_schema = match map.get("outputSchema") {
        None | Some(Value::Null) => None,
        Some(value) => {
            schema::validate_output_schema(value)?;
            Some(value.clone())
        }
    };
    let mut scrubbed_input = input.clone();
    redactor.scrub_value(&mut scrubbed_input);
    let scrubbed_output = output_schema.map(|mut value| {
        redactor.scrub_value(&mut value);
        value
    });
    for header in &mut headers {
        header.header = redactor.scrub(&header.header);
        if !schema::is_valid_parameter_header(&header.header) {
            return Err("tool header annotation is not a valid header name".into());
        }
    }
    Ok(ToolDef {
        server: server.to_string(),
        name: name.to_string(),
        title,
        description,
        input_schema: scrubbed_input,
        output_schema: scrubbed_output,
        headers,
    })
}

fn canonicalize(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            let mut output = serde_json::Map::new();
            for key in keys {
                output.insert(key.clone(), canonicalize(&map[key]));
            }
            Value::Object(output)
        }
        Value::Array(items) => Value::Array(items.iter().map(canonicalize).collect()),
        other => other.clone(),
    }
}

fn push_piece(text: &mut String, piece: &str, truncated: &mut bool) {
    if *truncated || piece.is_empty() {
        return;
    }
    let separator = if text.is_empty() { "" } else { "\n" };
    let needed = separator.len() + piece.len();
    if text.len() + needed <= MAX_TOOL_TEXT_BYTES {
        text.push_str(separator);
        text.push_str(piece);
        return;
    }
    if !separator.is_empty() && text.len() + separator.len() < MAX_TOOL_TEXT_BYTES {
        text.push_str(separator);
    }
    *truncated |= append_bounded(text, piece, MAX_TOOL_TEXT_BYTES, TRUNCATION_MARKER);
}

fn describe_block_size(map: &serde_json::Map<String, Value>) -> String {
    match map.get("data").and_then(Value::as_str) {
        Some(data) if !data.is_empty() => format!(", {} encoded bytes", data.len()),
        _ => String::new(),
    }
}

fn content_marker(kind: &str, map: &serde_json::Map<String, Value>) -> String {
    match kind {
        "image" | "audio" => {
            let mime = map
                .get("mimeType")
                .and_then(Value::as_str)
                .map(|mime| sanitize_line(mime, 64))
                .filter(|mime| !mime.is_empty());
            let size = describe_block_size(map);
            match mime {
                Some(mime) => format!("[unsupported {kind} content: {mime}{size}]"),
                None => format!("[unsupported {kind} content{size}]"),
            }
        }
        "resource_link" => "[resource link omitted]".into(),
        "resource" => "[embedded resource omitted]".into(),
        other => format!("[unsupported content type: {}]", sanitize_line(other, 64)),
    }
}

/// Validates and normalizes a `tools/call` result object.
pub(crate) fn normalize_call_result(
    result: &Value,
    tool: &ToolDef,
    redactor: &Redactor,
) -> Result<ToolCallResult, McpError> {
    let map = result
        .as_object()
        .ok_or_else(|| McpError::ProtocolViolation("tool result must be an object".into()))?;
    check_result_type(result)?;
    let is_error = match map.get("isError") {
        None => false,
        Some(Value::Bool(flag)) => *flag,
        Some(_) => {
            return Err(McpError::ProtocolViolation(
                "isError must be a boolean".into(),
            ));
        }
    };

    let mut structured = map.get("structuredContent").cloned();
    if let (Some(schema), Some(value)) = (&tool.output_schema, &structured) {
        schema::validate_output_value(schema, value).map_err(|reason| {
            McpError::InvalidResult(format!("structured content failed outputSchema: {reason}"))
        })?;
    }
    if let Some(value) = structured.as_mut() {
        redactor.scrub_value(value);
    }
    let mut structured_json = None;
    let mut structured_omitted = false;
    if let Some(value) = &structured {
        let canonical = canonicalize(value);
        if let Ok(text) = serde_json::to_string(&canonical) {
            if text.len() <= MAX_TOOL_TEXT_BYTES {
                structured_json = Some(text);
            } else {
                structured_omitted = true;
            }
        }
    }

    let mut text = String::new();
    let mut truncated = false;
    let mut blocks = 0usize;
    if let Some(content) = map.get("content") {
        let items = content
            .as_array()
            .ok_or_else(|| McpError::ProtocolViolation("content must be an array".into()))?;
        for item in items {
            if blocks >= MAX_CONTENT_BLOCKS {
                push_piece(&mut text, "[more content blocks omitted]", &mut truncated);
                truncated = true;
                break;
            }
            blocks += 1;
            let block = item.as_object().ok_or_else(|| {
                McpError::ProtocolViolation("content block must be an object".into())
            })?;
            let kind = block.get("type").and_then(Value::as_str).ok_or_else(|| {
                McpError::ProtocolViolation("content block is missing type".into())
            })?;
            match kind {
                "text" => {
                    let raw = block.get("text").and_then(Value::as_str).ok_or_else(|| {
                        McpError::ProtocolViolation("text content block is missing text".into())
                    })?;
                    let cleaned = sanitize_text(&redactor.scrub(raw));
                    push_piece(&mut text, &cleaned, &mut truncated);
                }
                other => {
                    let marker = content_marker(other, block);
                    push_piece(&mut text, &marker, &mut truncated);
                }
            }
        }
    }
    if structured_omitted {
        push_piece(
            &mut text,
            "[structured content omitted: exceeds budget]",
            &mut truncated,
        );
        truncated = true;
    }
    if is_error && text.is_empty() {
        text.push_str("The tool reported an error without details.");
    }
    let mut is_error = is_error;
    if !is_error && text.is_empty() && structured.is_none() {
        is_error = true;
        text.push_str("The tool returned no usable content.");
    }
    Ok(ToolCallResult {
        is_error,
        text,
        structured,
        structured_json,
        truncated,
    })
}
