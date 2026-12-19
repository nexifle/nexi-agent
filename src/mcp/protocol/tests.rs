//! Protocol unit tests: JSON-RPC envelope rules, negotiation and fallback,
//! discovery budgets, schema validation, normalization and scrubbing.
//!
//! All peers are scripted fakes; nothing spawns processes or opens sockets.

use super::jsonrpc::{
    check_json_depth, check_result_type, encode_value, parse_message, parse_message_str,
};
use super::schema;
use super::scrub::{append_bounded, sanitize_text, truncate_with_marker};
use super::tools;
use super::*;
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const SERVER: &str = "srv";
const CANARY: &str = "canary-secret";

enum Reply {
    Result(Value),
    RpcError(i32, &'static str),
    Fail(McpError),
    Hang,
}

#[derive(Default)]
struct Journal {
    requests: Vec<WireRequest>,
    notifications: Vec<WireNotification>,
    cancels: Vec<(RequestId, ProtocolMode, Option<String>)>,
    close_calls: usize,
}

struct FakeTransport {
    kind: TransportKind,
    script: Mutex<VecDeque<Reply>>,
    journal: Mutex<Journal>,
    pending: Mutex<Vec<RpcNotification>>,
}

impl FakeTransport {
    fn new(kind: TransportKind, script: Vec<Reply>) -> Arc<Self> {
        Arc::new(Self {
            kind,
            script: Mutex::new(script.into()),
            journal: Mutex::new(Journal::default()),
            pending: Mutex::new(Vec::new()),
        })
    }

    fn push_notification(&self, method: &str) {
        self.pending.lock().unwrap().push(RpcNotification {
            method: method.into(),
            params: None,
        });
    }

    fn journal(&self) -> std::sync::MutexGuard<'_, Journal> {
        self.journal.lock().unwrap()
    }
}

impl Transport for FakeTransport {
    fn kind(&self) -> TransportKind {
        self.kind
    }

    fn request(&self, request: WireRequest) -> BoxFuture<'_, Result<RpcResponse, McpError>> {
        let id = request.id;
        let reply = self
            .script
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| Reply::Fail(McpError::Transport("unexpected request".into())));
        self.journal.lock().unwrap().requests.push(request);
        Box::pin(async move {
            match reply {
                Reply::Result(result) => Ok(RpcResponse {
                    id,
                    payload: RpcPayload::Result(result),
                }),
                Reply::RpcError(code, message) => Ok(RpcResponse {
                    id,
                    payload: RpcPayload::Error(RpcError {
                        code,
                        message: message.into(),
                        data: None,
                    }),
                }),
                Reply::Fail(error) => Err(error),
                Reply::Hang => std::future::pending::<Result<RpcResponse, McpError>>().await,
            }
        })
    }

    fn notify(&self, notification: WireNotification) -> BoxFuture<'_, Result<(), McpError>> {
        self.journal
            .lock()
            .unwrap()
            .notifications
            .push(notification);
        Box::pin(async { Ok(()) })
    }

    fn cancel(
        &self,
        id: RequestId,
        mode: ProtocolMode,
        reason: Option<String>,
    ) -> BoxFuture<'_, Result<(), McpError>> {
        self.journal
            .lock()
            .unwrap()
            .cancels
            .push((id, mode, reason));
        Box::pin(async { Ok(()) })
    }

    fn close(&self) -> BoxFuture<'_, Result<(), McpError>> {
        self.journal.lock().unwrap().close_calls += 1;
        Box::pin(async { Ok(()) })
    }

    fn drain_notifications(&self) -> Vec<RpcNotification> {
        std::mem::take(&mut *self.pending.lock().unwrap())
    }
}

const MODERN: ProtocolPreference = ProtocolPreference::Modern;
const AUTO: ProtocolPreference = ProtocolPreference::Auto;

fn config(preference: ProtocolPreference) -> SessionConfig {
    SessionConfig {
        server: SERVER.into(),
        preference,
        startup_timeout: Duration::from_millis(400),
        redactor: Redactor::with_secrets([CANARY]),
    }
}

fn deadline(ms: u64) -> Instant {
    Instant::now() + Duration::from_millis(ms)
}

fn modern_discover_result() -> Value {
    json!({
        "resultType": "complete",
        "supportedVersions": [MODERN_VERSION],
        "capabilities": { "tools": {} },
        "instructions": "use tools",
        "ttlMs": 2000,
        "cacheScope": "public",
        "_meta": {
            "io.modelcontextprotocol/serverInfo": { "name": "srv-modern", "version": "1.0" }
        },
    })
}

fn legacy_initialize_result() -> Value {
    json!({
        "protocolVersion": LEGACY_VERSION,
        "capabilities": { "tools": {} },
        "serverInfo": { "name": "srv-legacy", "version": "0.9" },
        "instructions": "legacy tools",
    })
}

async fn connect_modern(script: Vec<Reply>) -> (Arc<FakeTransport>, McpSession) {
    let transport = FakeTransport::new(TransportKind::Stdio, script);
    let session = McpSession::connect(transport.clone(), config(MODERN))
        .await
        .expect("modern session");
    (transport, session)
}

fn tool_def(schema: Value) -> ToolDef {
    tools::parse_tool(
        SERVER,
        &json!({ "name": "search", "description": "find docs", "inputSchema": schema }),
        &Redactor::new(),
    )
    .expect("valid tool")
}

#[test]
fn parse_message_accepts_valid_response_and_rejects_contradictions() {
    let ok = parse_message(json!({"jsonrpc": "2.0", "id": 1, "result": {"ok": true}})).unwrap();
    assert_eq!(
        ok,
        RpcMessage::Response(RpcResponse {
            id: 1,
            payload: RpcPayload::Result(json!({"ok": true})),
        })
    );
    let err = parse_message(
        json!({"jsonrpc": "2.0", "id": 2, "error": {"code": -32601, "message": "nope"}}),
    )
    .unwrap();
    assert!(matches!(
        err,
        RpcMessage::Response(RpcResponse {
            id: 2,
            payload: RpcPayload::Error(_)
        })
    ));
    let bad = [
        json!([]),
        json!({"jsonrpc": "1.0", "id": 1, "result": {}}),
        json!({"id": 1, "result": {}}),
        json!({"jsonrpc": "2.0", "result": {}}),
        json!({"jsonrpc": "2.0", "id": 1}),
        json!({"jsonrpc": "2.0", "id": 1, "result": {}, "error": {"code": 1, "message": "x"}}),
        json!({"jsonrpc": "2.0", "id": 1, "result": [], "extra": 1}),
        json!({"jsonrpc": "2.0", "id": 1, "result": 7}),
        json!({"jsonrpc": "2.0", "id": "one", "result": {}}),
        json!({"jsonrpc": "2.0", "id": null, "result": {}}),
        json!({"jsonrpc": "2.0", "id": 1, "error": {"code": 1, "message": "x", "more": 1}}),
        json!({"jsonrpc": "2.0", "id": 1, "error": {"code": 1.5, "message": "x"}}),
        json!({"jsonrpc": "2.0", "id": 1, "error": {"code": 1, "message": 3}}),
    ];
    for value in bad {
        let error = parse_message(value.clone()).unwrap_err();
        assert!(
            matches!(error, McpError::ProtocolViolation(_)),
            "value {value}"
        );
    }
}

#[test]
fn parse_message_handles_requests_notifications_and_params() {
    let notification =
        parse_message(json!({"jsonrpc": "2.0", "method": "notifications/tools/list_changed"}))
            .unwrap();
    assert!(matches!(notification, RpcMessage::Notification(_)));
    let peer =
        parse_message(json!({"jsonrpc": "2.0", "id": 9, "method": "roots/list", "params": {}}))
            .unwrap();
    assert_eq!(
        peer,
        RpcMessage::PeerRequest(RpcRequest {
            id: 9,
            method: "roots/list".into(),
            params: Some(json!({})),
        })
    );
    let bad = [
        json!({"jsonrpc": "2.0", "method": ""}),
        json!({"jsonrpc": "2.0", "method": "m", "params": []}),
        json!({"jsonrpc": "2.0", "method": "m", "result": {}}),
        json!({"jsonrpc": "2.0", "method": "m", "id": null}),
        json!({"jsonrpc": "2.0", "method": "m", "id": 1, "params": null}),
        json!({"jsonrpc": "2.0", "method": "m", "unknown": true}),
    ];
    for value in bad {
        assert!(
            matches!(
                parse_message(value.clone()),
                Err(McpError::ProtocolViolation(_))
            ),
            "value {value}"
        );
    }
}

#[test]
fn json_depth_frame_and_encoding_limits() {
    let mut shallow = Value::Null;
    for _ in 0..31 {
        shallow = Value::Array(vec![shallow]);
    }
    assert!(check_json_depth(&shallow).is_ok());
    let deep = Value::Array(vec![shallow]);
    assert!(matches!(check_json_depth(&deep), Err(McpError::Budget(_))));
    assert!(matches!(parse_message(deep), Err(McpError::Budget(_))));

    let huge = format!(
        "{{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{{\"a\":\"{}\"}}}}",
        "x".repeat(MAX_FRAME_BYTES)
    );
    assert!(matches!(parse_message_str(&huge), Err(McpError::Budget(_))));
    assert!(matches!(
        parse_message_str("not json"),
        Err(McpError::ProtocolViolation(_))
    ));

    let request = encode_request(&RpcRequest {
        id: 4,
        method: "tools/list".into(),
        params: Some(json!({"cursor": "c"})),
    })
    .unwrap();
    assert_eq!(
        request,
        "{\"id\":4,\"jsonrpc\":\"2.0\",\"method\":\"tools/list\",\"params\":{\"cursor\":\"c\"}}"
    );
    assert!(!request.contains('\n'));
    let notification = encode_notification(&RpcNotification {
        method: "notifications/initialized".into(),
        params: None,
    })
    .unwrap();
    assert_eq!(
        notification,
        "{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}"
    );
    let bad_request = RpcRequest {
        id: 1,
        method: String::new(),
        params: None,
    };
    assert!(matches!(
        encode_request(&bad_request),
        Err(McpError::ProtocolViolation(_))
    ));
    let bad_params = RpcRequest {
        id: 1,
        method: "m".into(),
        params: Some(json!([])),
    };
    assert!(matches!(
        encode_request(&bad_params),
        Err(McpError::ProtocolViolation(_))
    ));
    assert!(
        encode_value(&json!({"a": [1, 2]}))
            .unwrap()
            .contains("[1,2]")
    );
}

#[test]
fn result_type_and_modern_error_classification() {
    assert!(check_result_type(&json!({})).is_ok());
    assert!(check_result_type(&json!({"resultType": "complete"})).is_ok());
    assert!(matches!(
        check_result_type(&json!({"resultType": "input_required"})),
        Err(McpError::UnsupportedInteraction(_))
    ));
    assert!(matches!(
        check_result_type(&json!({"resultType": "later"})),
        Err(McpError::ProtocolViolation(_))
    ));
    assert!(matches!(
        check_result_type(&json!({"resultType": 1})),
        Err(McpError::ProtocolViolation(_))
    ));
    let error = |code: i32| RpcError {
        code,
        message: "x".into(),
        data: None,
    };
    assert!(is_recognized_modern_error(&error(-32020)));
    assert!(is_recognized_modern_error(&error(-32099)));
    assert!(!is_recognized_modern_error(&error(-32019)));
    assert!(!is_recognized_modern_error(&error(-32601)));
}

#[test]
fn sanitize_text_strips_terminal_control() {
    assert_eq!(sanitize_text("\x1b[31mred\x1b[0m"), "red");
    assert_eq!(sanitize_text("a\x1b]0;title\x07b"), "ab");
    assert_eq!(sanitize_text("a\x1b]8;;https://x\x1b\\b"), "ab");
    assert_eq!(sanitize_text("a\x1bXb"), "ab");
    assert_eq!(sanitize_text("line\r\nnext\rlast"), "line\nnext\nlast");
    assert_eq!(
        sanitize_text("tab\there\u{7}bell\u{7f}\u{85}"),
        "tab\therebell"
    );
    assert_eq!(sanitize_text("поиск \u{1f600}"), "поиск \u{1f600}");
}

#[test]
fn sanitize_line_collapses_and_bounds() {
    assert_eq!(sanitize_line("  a \n\t b   c  ", 100), "a b c");
    assert_eq!(sanitize_line("abcdef", 3), "abc");
    assert_eq!(sanitize_line("\x1b[1mx\x1b[0m y", 100), "x y");
    assert_eq!(sanitize_line("   ", 10), "");
}

#[test]
fn redactor_scrubs_longest_secret_first_in_text_and_values() {
    let redactor = Redactor::with_secrets(["abc", "abcdef", ""]);
    assert_eq!(
        redactor.scrub("abcdef then abc"),
        "[redacted] then [redacted]"
    );
    assert_eq!(redactor.scrub("plain"), "plain");
    let mut value = json!({
        "keep": "abcdef",
        "nested": ["x abc", { "k abc": "v" }],
        "n": 1,
    });
    redactor.scrub_value(&mut value);
    assert_eq!(
        value,
        json!({
            "keep": "[redacted]",
            "nested": ["x [redacted]", { "k [redacted]": "v" }],
            "n": 1,
        })
    );
    assert!(!format!("{redactor:?}").contains("abcdef"));
    assert!(format!("{redactor:?}").contains("secrets"));
    let mut untouched = json!({"keep": "abc", "nested": ["abc"]});
    Redactor::new().scrub_value(&mut untouched);
    assert_eq!(untouched, json!({"keep": "abc", "nested": ["abc"]}));
    assert_eq!(Redactor::new().scrub("abc"), "abc");
    let mut added = Redactor::new();
    added.add("token-1");
    added.add("token-1");
    assert_eq!(added.scrub("token-1 token-1"), "[redacted] [redacted]");
    // Shared clones observe later registrations, such as rotated access tokens
    // or a refresh token bound to the same auth record.
    let shared = added.clone();
    added.include("access-token-2");
    assert_eq!(
        shared.scrub("token-1 access-token-2"),
        "[redacted] [redacted]"
    );
    let mut value = json!({"echo": "access-token-2"});
    shared.scrub_value(&mut value);
    assert_eq!(value, json!({"echo": "[redacted]"}));
    assert!(!format!("{shared:?}").contains("access-token-2"));
}

#[test]
fn truncate_and_append_stay_on_char_boundaries() {
    let (cut, truncated) = truncate_with_marker("абвгд", 9, "!");
    assert!(truncated);
    assert!(cut.len() <= 9);
    assert!(cut.ends_with('!'));
    assert_eq!(
        truncate_with_marker("abc", 3, "!"),
        ("abc".to_string(), false)
    );
    let (short, truncated) = truncate_with_marker("абвгд", 2, "long-marker");
    assert!(truncated);
    assert!(short.len() <= 2);
    let mut buffer = String::new();
    assert!(!append_bounded(&mut buffer, "hello", 8, "!"));
    assert!(append_bounded(&mut buffer, " world", 8, "!"));
    assert!(buffer.len() <= 8);
    assert!(buffer.starts_with("hello"));
    assert_eq!(buffer, "hello w!");
    assert!(append_bounded(&mut buffer, "more", 8, "!"));
}

#[test]
fn header_values_use_sentinel_encoding() {
    use base64::Engine as _;
    assert_eq!(schema::encode_mcp_header_value(""), "");
    assert_eq!(
        schema::encode_mcp_header_value("plain-token"),
        "plain-token"
    );
    assert_eq!(schema::encode_mcp_header_value("a b"), "a b");
    for value in [" spaced ", "поиск", "line\nbreak", "=?base64?abc?="] {
        let encoded = schema::encode_mcp_header_value(value);
        assert!(
            encoded.starts_with("=?base64?") && encoded.ends_with("?="),
            "{value}"
        );
        assert!(!encoded.contains('\n'));
        let body = encoded
            .trim_start_matches("=?base64?")
            .trim_end_matches("?=");
        let decoded = base64::engine::general_purpose::STANDARD
            .decode(body)
            .unwrap();
        assert_eq!(String::from_utf8(decoded).unwrap(), value);
    }
}

#[test]
fn input_schema_rejects_unsupported_constructs() {
    let bad = [
        json!({"type": "object", "properties": {"a": {"$ref": "#/x"}}}),
        json!({"type": "object", "properties": {"a": {"anyOf": [{"type": "string"}]}}}),
        json!({"type": "object", "properties": {"a": {"type": "string", "pattern": "x"}}}),
        json!({"type": "object", "properties": {"a": {"enum": [1]}}}),
        json!({"type": "array"}),
        json!({"type": "object", "$schema": "http://json-schema.org/draft-07/schema#"}),
        json!({"type": "object", "x-mcp-header": "Root"}),
        json!({"type": "object", "properties": {"a": {"type": "string", "x-mcp-header": "bad name"}}}),
        json!({"type": "object", "properties": {
            "a": {"type": "string", "x-mcp-header": "X"},
            "b": {"type": "string", "x-mcp-header": "x"},
        }}),
        json!({"type": "object", "properties": {
            "a": {"type": "array", "items": {"type": "string", "x-mcp-header": "A"}}
        }}),
        json!({"type": "object", "properties": {"a": {"type": "number", "x-mcp-header": "A"}}}),
        json!({"type": "object", "properties": {"a": {"type": "object", "x-mcp-header": "A"}}}),
        json!({"type": "object", "required": ["missing"], "properties": {}}),
        json!({"type": "object", "additionalProperties": 1}),
        json!({"type": "object", "properties": {"a": {"type": "string", "minLength": -1}}}),
    ];
    for value in bad {
        assert!(
            schema::validate_input_schema(&value).is_err(),
            "value {value}"
        );
    }
    assert!(
        schema::validate_output_schema(&json!({"type": "array", "items": {"type": "string"}}))
            .is_ok()
    );
}

#[test]
fn schema_accepts_subset_and_extracts_headers() {
    let specs = schema::validate_input_schema(&valid_schema()).unwrap();
    let mut names: Vec<_> = specs
        .iter()
        .map(|spec| (spec.header.clone(), spec.path.clone(), spec.kind))
        .collect();
    names.sort_by(|a, b| a.0.cmp(&b.0));
    assert_eq!(
        names,
        vec![
            (
                "Mcp-Param-Flag".to_string(),
                vec!["flag".to_string()],
                schema::HeaderKind::Boolean
            ),
            (
                "Mcp-Param-Limit".to_string(),
                vec!["nested".to_string(), "limit".to_string()],
                schema::HeaderKind::Integer
            ),
            (
                "Mcp-Param-Query".to_string(),
                vec!["q".to_string()],
                schema::HeaderKind::String
            ),
        ]
    );
    let headers = schema::header_values(
        &specs,
        &json!({"q": "hi", "nested": {"limit": 12}, "flag": false}),
    )
    .unwrap();
    let headers: std::collections::BTreeMap<_, _> = headers.into_iter().collect();
    assert_eq!(
        headers.get("Mcp-Param-Query").map(String::as_str),
        Some("hi")
    );
    assert_eq!(
        headers.get("Mcp-Param-Limit").map(String::as_str),
        Some("12")
    );
    assert_eq!(
        headers.get("Mcp-Param-Flag").map(String::as_str),
        Some("false")
    );
    let headers = schema::header_values(&specs, &json!({"q": null})).unwrap();
    assert!(headers.is_empty());
    assert!(schema::header_values(&specs, &json!({"q": 5})).is_err());
    assert!(
        schema::header_values(&specs, &json!({"nested": {"limit": 9007199254740992i64}})).is_err()
    );
}

fn valid_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "q": {"type": "string", "x-mcp-header": "Query"},
            "nested": {
                "type": "object",
                "properties": {"limit": {"type": "integer", "x-mcp-header": "Limit"}},
                "required": ["limit"]
            },
            "flag": {"type": "boolean", "x-mcp-header": "Flag"}
        },
        "required": ["q"],
        "additionalProperties": false
    })
}

#[test]
fn validate_arguments_enforces_subset_constraints() {
    let base = valid_schema();
    assert!(
        validate_arguments(
            &base,
            &json!({"q": "hi", "nested": {"limit": 2}, "flag": true})
        )
        .is_ok()
    );
    assert!(validate_arguments(&base, &json!({"nested": {"limit": 2}})).is_err());
    assert!(validate_arguments(&base, &json!({"q": "hi", "extra": 1})).is_err());
    assert!(validate_arguments(&base, &json!([])).is_err());
    assert!(validate_arguments(&base, &json!({"q": 1})).is_err());
    assert!(validate_arguments(&base, &json!({"q": "hi", "nested": {}})).is_err());
    assert!(validate_arguments(&base, &json!({"q": "x".repeat(MAX_ARGUMENTS_BYTES)})).is_err());

    let rich = json!({
        "type": "object",
        "properties": {
            "name": {"type": "string", "minLength": 2, "maxLength": 4},
            "mode": {"type": "string", "enum": ["a", "b"]},
            "kind": {"type": "string", "const": "x"},
            "count": {"type": "integer", "minimum": 0, "maximum": 10},
            "ratio": {"type": "number", "exclusiveMinimum": 0.0, "exclusiveMaximum": 1.5},
            "tags": {"type": "array", "items": {"type": "string"}, "minItems": 1, "maxItems": 2, "uniqueItems": true},
            "fixed": {"type": "null"}
        },
        "minProperties": 1,
        "maxProperties": 7
    });
    let ok = json!({"name": "abc", "mode": "a", "kind": "x", "count": 10, "ratio": 1.4, "tags": ["a", "b"], "fixed": null});
    assert!(validate_arguments(&rich, &ok).is_ok());
    let bad = [
        json!({}),
        json!({"name": "a"}),
        json!({"name": "abcde"}),
        json!({"mode": "c"}),
        json!({"kind": "y"}),
        json!({"count": -1}),
        json!({"count": 11}),
        json!({"count": 1.5}),
        json!({"count": "1"}),
        json!({"ratio": 1.5}),
        json!({"ratio": 0.0}),
        json!({"tags": []}),
        json!({"tags": ["a", "a"]}),
        json!({"tags": ["a", "b", "c"]}),
        json!({"tags": [1]}),
        json!({"fixed": "x"}),
    ];
    for args in bad {
        assert!(validate_arguments(&rich, &args).is_err(), "args {args}");
    }
    let mut deep = json!(null);
    for _ in 0..33 {
        deep = json!([deep]);
    }
    assert!(validate_arguments(&json!({"type": "object"}), &json!({"a": deep})).is_err());
}

#[test]
fn parse_tool_validates_and_scrubs_descriptors() {
    let redactor = Redactor::with_secrets([CANARY]);
    let value = json!({
        "name": "search",
        "title": format!("Title {CANARY}"),
        "description": format!("Runs with {CANARY}"),
        "inputSchema": {
            "type": "object",
            "description": format!("schema {CANARY}"),
            "properties": {"q": {"type": "string"}}
        },
        "outputSchema": {"type": "object", "properties": {"r": {"type": "string"}}}
    });
    let tool = tools::parse_tool(SERVER, &value, &redactor).unwrap();
    assert_eq!(tool.name, "search");
    assert!(!tool.title.as_deref().unwrap().contains(CANARY));
    assert!(!tool.description.as_deref().unwrap().contains(CANARY));
    assert!(
        !serde_json::to_string(&tool.input_schema)
            .unwrap()
            .contains(CANARY)
    );
    let description = tool.provider_description(&redactor);
    assert!(description.contains("search") && !description.contains(CANARY));

    let bad = [
        json!({}),
        json!({"name": ""}),
        json!({"name": "a\u{7}b", "inputSchema": {"type": "object"}}),
        json!({"name": "a".repeat(129), "inputSchema": {"type": "object"}}),
        json!({"name": "x"}),
        json!({"name": "x", "inputSchema": {"type": "object", "properties": {"a": {"$ref": "#/a"}}}}),
        json!({"name": "x", "inputSchema": {"type": "object"}, "title": 5}),
        json!({"name": "x", "inputSchema": {"type": "object"}, "outputSchema": {"type": "object", "properties": {"a": {"anyOf": []}}}}),
    ];
    for value in bad {
        assert!(
            tools::parse_tool(SERVER, &value, &redactor).is_err(),
            "value {value}"
        );
    }
}

#[test]
fn normalize_call_result_renders_markers_and_errors() {
    let tool = tool_def(json!({"type": "object", "properties": {"q": {"type": "string"}}}));
    let redactor = Redactor::with_secrets([CANARY]);
    let result = tools::normalize_call_result(
        &json!({"content": [
            {"type": "text", "text": format!("hello {CANARY}")},
            {"type": "image", "mimeType": "image/png", "data": "AAAA"},
            {"type": "audio", "data": "BBBB"},
            {"type": "resource_link", "uri": "file:///x"},
            {"type": "resource", "resource": {"uri": "file:///y"}},
            {"type": "video"}
        ]}),
        &tool,
        &redactor,
    )
    .unwrap();
    assert!(!result.is_error && !result.truncated);
    assert!(result.text.contains("hello [redacted]"));
    assert!(
        result
            .text
            .contains("[unsupported image content: image/png, 4 encoded bytes]")
    );
    assert!(
        result
            .text
            .contains("[unsupported audio content, 4 encoded bytes]")
    );
    assert!(result.text.contains("[resource link omitted]"));
    assert!(result.text.contains("[embedded resource omitted]"));
    assert!(result.text.contains("[unsupported content type: video]"));
    assert!(!result.text.contains(CANARY));

    let error =
        tools::normalize_call_result(&json!({"isError": true, "content": []}), &tool, &redactor)
            .unwrap();
    assert!(error.is_error);
    assert_eq!(error.text, "The tool reported an error without details.");
    let empty = tools::normalize_call_result(&json!({"content": []}), &tool, &redactor).unwrap();
    assert!(empty.is_error && !empty.text.is_empty());

    for bad in [
        json!({"content": "nope"}),
        json!({"content": [{}]}),
        json!({"content": [{"type": "text"}]}),
        json!({"isError": "yes", "content": []}),
        json!({"resultType": "input_required", "content": []}),
    ] {
        assert!(
            tools::normalize_call_result(&bad, &tool, &redactor).is_err(),
            "bad {bad}"
        );
    }
}

#[test]
fn normalize_call_result_bounds_text_and_structured_output() {
    let tool = tool_def(json!({"type": "object"}));
    let redactor = Redactor::new();
    let long = "x".repeat(MAX_TOOL_TEXT_BYTES + 100);
    let result = tools::normalize_call_result(
        &json!({"content": [{"type": "text", "text": long}]}),
        &tool,
        &redactor,
    )
    .unwrap();
    assert!(result.truncated);
    assert!(result.text.len() <= MAX_TOOL_TEXT_BYTES);
    assert!(result.text.ends_with("[truncated]"));

    let structured = tools::normalize_call_result(
        &json!({"structuredContent": {"b": 1, "a": [true, null]}}),
        &tool,
        &redactor,
    )
    .unwrap();
    assert_eq!(
        structured.structured_json.as_deref(),
        Some("{\"a\":[true,null],\"b\":1}")
    );
    assert_eq!(structured.render_text(), "{\"a\":[true,null],\"b\":1}");
    assert!(!structured.is_error);

    let big = tools::normalize_call_result(
        &json!({"structuredContent": {"blob": "y".repeat(MAX_TOOL_TEXT_BYTES + 1)}}),
        &tool,
        &redactor,
    )
    .unwrap();
    assert!(big.truncated);
    assert!(big.structured_json.is_none());
    assert!(
        big.text
            .contains("[structured content omitted: exceeds budget]")
    );
    assert!(
        big.render_text()
            .contains("[structured content omitted: exceeds budget]")
    );

    let checked = tools::parse_tool(
        SERVER,
        &json!({
            "name": "out",
            "inputSchema": {"type": "object"},
            "outputSchema": {"type": "object", "properties": {"n": {"type": "integer"}}, "required": ["n"], "additionalProperties": false}
        }),
        &redactor,
    )
    .unwrap();
    assert!(
        tools::normalize_call_result(&json!({"structuredContent": {"n": 1}}), &checked, &redactor)
            .is_ok()
    );
    let invalid = tools::normalize_call_result(
        &json!({"structuredContent": {"n": "x"}}),
        &checked,
        &redactor,
    )
    .unwrap_err();
    assert!(matches!(invalid, McpError::InvalidResult(_)));
}

#[tokio::test]
async fn modern_discover_negotiates_and_sends_meta() {
    let (transport, session) = connect_modern(vec![Reply::Result(modern_discover_result())]).await;
    // Self-reported identity, instructions and the remaining capabilities are
    // validated and discarded; the negotiated era is what the session acts on.
    assert_eq!(session.mode, ProtocolMode::Modern);
    let journal = transport.journal();
    assert_eq!(journal.requests.len(), 1);
    assert_eq!(journal.requests[0].method, "server/discover");
    assert_eq!(journal.requests[0].id, 1);
    assert!(journal.notifications.is_empty());
    let params = journal.requests[0].params.as_ref().unwrap();
    let meta = &params["_meta"];
    assert_eq!(
        meta["io.modelcontextprotocol/protocolVersion"],
        MODERN_VERSION
    );
    assert_eq!(
        meta["io.modelcontextprotocol/clientCapabilities"],
        json!({})
    );
    assert_eq!(
        meta["io.modelcontextprotocol/clientInfo"]["name"],
        CLIENT_NAME
    );
    assert_eq!(
        meta["io.modelcontextprotocol/clientInfo"]["version"],
        CLIENT_VERSION
    );
}

#[tokio::test]
async fn modern_rejects_unsupported_or_incomplete_discovery() {
    let cases = [
        (
            {
                let mut value = modern_discover_result();
                value["capabilities"] = json!({});
                value
            },
            "unavailable",
        ),
        (
            json!({"supportedVersions": [LEGACY_VERSION], "capabilities": {"tools": {}}}),
            "version",
        ),
        (json!({"capabilities": {"tools": {}}}), "protocol"),
        (
            json!({"resultType": "input_required", "supportedVersions": [MODERN_VERSION], "capabilities": {"tools": {}}}),
            "interaction",
        ),
        (
            json!({"supportedVersions": [MODERN_VERSION], "capabilities": {"tools": 1}}),
            "protocol",
        ),
        (
            {
                let mut value = modern_discover_result();
                value["instructions"] = json!(["not", "a", "string"]);
                value
            },
            "protocol",
        ),
        (
            {
                let mut value = modern_discover_result();
                value["ttlMs"] = json!("soon");
                value
            },
            "protocol",
        ),
        (
            {
                let mut value = modern_discover_result();
                value["cacheScope"] = json!("shared");
                value
            },
            "protocol",
        ),
    ];
    for (result, label) in cases {
        let (transport, outcome) = {
            let transport = FakeTransport::new(TransportKind::Stdio, vec![Reply::Result(result)]);
            let outcome = McpSession::connect(transport.clone(), config(MODERN)).await;
            (transport, outcome)
        };
        let error = outcome.err().expect("must fail");
        let expected = match label {
            "unavailable" => matches!(error, McpError::Unavailable(_)),
            "version" => matches!(error, McpError::UnsupportedVersion(_)),
            "interaction" => matches!(error, McpError::UnsupportedInteraction(_)),
            _ => matches!(error, McpError::ProtocolViolation(_)),
        };
        assert!(expected, "{label}: got {error:?}");
        assert_eq!(transport.journal().requests.len(), 1, "{label}");
    }
}

#[tokio::test]
async fn auto_stdio_falls_back_to_legacy_after_unrecognized_error() {
    let transport = FakeTransport::new(
        TransportKind::Stdio,
        vec![
            Reply::RpcError(-32601, "method not found"),
            Reply::Result(legacy_initialize_result()),
        ],
    );
    let session = McpSession::connect(transport.clone(), config(AUTO))
        .await
        .unwrap();
    assert_eq!(session.mode, ProtocolMode::Legacy);
    let journal = transport.journal();
    assert_eq!(journal.requests.len(), 2);
    assert_eq!(journal.requests[0].method, "server/discover");
    assert_eq!(journal.requests[1].method, "initialize");
    let params = journal.requests[1].params.as_ref().unwrap();
    assert_eq!(params["protocolVersion"], LEGACY_VERSION);
    assert!(params.get("_meta").is_none());
    assert_eq!(journal.notifications.len(), 1);
    assert_eq!(
        journal.notifications[0].notification.method,
        "notifications/initialized"
    );
    assert_eq!(journal.notifications[0].mode, ProtocolMode::Legacy);
}

#[tokio::test]
async fn auto_never_downgrades_on_recognized_or_fatal_failures() {
    let cases = [
        (
            TransportKind::Stdio,
            Reply::RpcError(-32022, "version"),
            "version",
        ),
        (
            TransportKind::Stdio,
            Reply::RpcError(-32020, "headers"),
            "violation",
        ),
        (
            TransportKind::Http,
            Reply::RpcError(-32602, "invalid params"),
            "rpc",
        ),
        (
            TransportKind::Http,
            Reply::Fail(McpError::AuthRequired),
            "auth",
        ),
        (
            TransportKind::Stdio,
            Reply::Fail(McpError::Tls("bad cert".into())),
            "tls",
        ),
    ];
    for (kind, reply, label) in cases {
        let transport = FakeTransport::new(kind, vec![reply]);
        let error = McpSession::connect(transport.clone(), config(AUTO))
            .await
            .err()
            .expect("must fail");
        let matched = match label {
            "version" => matches!(error, McpError::UnsupportedVersion(_)),
            "violation" => matches!(error, McpError::ProtocolViolation(_)),
            "rpc" => matches!(error, McpError::Rpc(_)),
            "auth" => matches!(error, McpError::AuthRequired),
            _ => matches!(error, McpError::Tls(_)),
        };
        assert!(matched, "{label}: {error:?}");
        let journal = transport.journal();
        assert_eq!(journal.requests.len(), 1, "{label}");
        assert_eq!(journal.requests[0].method, "server/discover", "{label}");
        assert!(journal.notifications.is_empty(), "{label}");
    }
}

#[tokio::test]
async fn auto_http_falls_back_only_on_legacy_eligible() {
    let transport = FakeTransport::new(
        TransportKind::Http,
        vec![
            Reply::Fail(McpError::LegacyEligible("bad request body".into())),
            Reply::Result(legacy_initialize_result()),
        ],
    );
    let session = McpSession::connect(transport.clone(), config(AUTO))
        .await
        .unwrap();
    assert_eq!(session.mode, ProtocolMode::Legacy);
    assert_eq!(transport.journal().requests.len(), 2);
}

#[tokio::test]
async fn stdio_probe_timeout_falls_back_within_budget() {
    let transport = FakeTransport::new(
        TransportKind::Stdio,
        vec![Reply::Hang, Reply::Result(legacy_initialize_result())],
    );
    let mut cfg = config(AUTO);
    cfg.startup_timeout = Duration::from_millis(200);
    let started = Instant::now();
    let session = McpSession::connect(transport.clone(), cfg).await.unwrap();
    let elapsed = started.elapsed();
    assert_eq!(session.mode, ProtocolMode::Legacy);
    assert!(
        elapsed >= Duration::from_millis(60),
        "probe should wait: {elapsed:?}"
    );
    assert!(
        elapsed < Duration::from_millis(600),
        "probe should be bounded: {elapsed:?}"
    );
    let journal = transport.journal();
    assert_eq!(journal.requests.len(), 2);
    assert_eq!(journal.requests[1].method, "initialize");
    assert_eq!(journal.cancels.len(), 1);
    assert_eq!(journal.cancels[0].0, 1);
    assert_eq!(journal.cancels[0].2.as_deref(), Some("timeout"));
}

#[tokio::test]
async fn pinned_modes_do_not_probe_or_downgrade() {
    let legacy = FakeTransport::new(
        TransportKind::Stdio,
        vec![Reply::Result(legacy_initialize_result())],
    );
    let session = McpSession::connect(legacy.clone(), config(ProtocolPreference::Legacy))
        .await
        .unwrap();
    assert_eq!(session.mode, ProtocolMode::Legacy);
    assert_eq!(legacy.journal().requests[0].method, "initialize");

    let modern = FakeTransport::new(
        TransportKind::Stdio,
        vec![Reply::RpcError(-32601, "no discover")],
    );
    let error = McpSession::connect(modern.clone(), config(MODERN))
        .await
        .err()
        .expect("must fail");
    assert!(matches!(error, McpError::Rpc(_)));
    {
        let journal = modern.journal();
        assert_eq!(journal.requests.len(), 1);
        assert!(journal.notifications.is_empty());
    }

    let mismatch = FakeTransport::new(
        TransportKind::Stdio,
        vec![Reply::Result(
            json!({"protocolVersion": "2024-11-05", "capabilities": {"tools": {}}}),
        )],
    );
    let error = McpSession::connect(mismatch, config(ProtocolPreference::Legacy))
        .await
        .err()
        .expect("must fail");
    assert!(matches!(error, McpError::UnsupportedVersion(_)));

    let no_tools = FakeTransport::new(
        TransportKind::Stdio,
        vec![Reply::Result(
            json!({"protocolVersion": LEGACY_VERSION, "capabilities": {}}),
        )],
    );
    let error = McpSession::connect(no_tools, config(ProtocolPreference::Legacy))
        .await
        .err()
        .expect("must fail");
    assert!(matches!(error, McpError::Unavailable(_)));
}

fn tool_entry(name: &str) -> Value {
    json!({"name": name, "inputSchema": {"type": "object", "properties": {}}})
}

fn list_page(tools: Vec<Value>, cursor: Option<&str>) -> Value {
    let mut value = json!({"tools": tools});
    if let Some(cursor) = cursor {
        value["nextCursor"] = json!(cursor);
    }
    value
}

#[tokio::test]
async fn list_tools_follows_pages_filters_and_sorts() {
    let (transport, session) = connect_modern(vec![
        Reply::Result(modern_discover_result()),
        Reply::Result(json!({
            "tools": [
                tool_entry("zeta"),
                {"name": "broken", "inputSchema": {"type": "object", "properties": {"a": {"$ref": "#/a"}}}},
            ],
            "nextCursor": "page-2",
            "ttlMs": 3000,
            "cacheScope": "public"
        })),
        Reply::Result(json!({
            "tools": [tool_entry("alpha")],
            "ttlMs": 1000,
            "cacheScope": "private"
        })),
    ])
    .await;
    let catalog = session
        .list_tools(&ToolFilter::All, deadline(500))
        .await
        .unwrap();
    assert_eq!(catalog.ttl_ms, 1000);
    let names: Vec<_> = catalog
        .tools
        .iter()
        .map(|tool| tool.name.as_str())
        .collect();
    assert_eq!(names, ["alpha", "zeta"]);
    assert_eq!(catalog.excluded.len(), 1);
    assert_eq!(catalog.excluded[0].name, "broken");
    assert!(!catalog.excluded[0].reason.is_empty());
    let journal = transport.journal();
    assert_eq!(journal.requests.len(), 3);
    assert_eq!(journal.requests[1].method, "tools/list");
    assert!(
        journal.requests[1]
            .params
            .as_ref()
            .unwrap()
            .get("cursor")
            .is_none()
    );
    let second = journal.requests[2].params.as_ref().unwrap();
    assert_eq!(second["cursor"], "page-2");
    assert_eq!(
        second["_meta"]["io.modelcontextprotocol/protocolVersion"],
        MODERN_VERSION
    );
}

#[tokio::test]
async fn list_tools_filter_skips_unselected_entries() {
    let tools = vec![
        tool_entry("keep"),
        json!({"name": "dropped", "inputSchema": {"type": "invalid-type"}}),
    ];
    let (_, session) = connect_modern(vec![
        Reply::Result(modern_discover_result()),
        Reply::Result(list_page(tools, None)),
    ])
    .await;
    let filter = ToolFilter::Only(["keep".to_string()].into_iter().collect());
    let catalog = session.list_tools(&filter, deadline(500)).await.unwrap();
    assert_eq!(catalog.tools.len(), 1);
    assert_eq!(catalog.tools[0].name, "keep");
    assert!(catalog.excluded.is_empty());
    assert!(ToolFilter::from_allow_tools(None).allows("keep"));
    assert!(!ToolFilter::from_allow_tools(Some(&[])).allows("keep"));
}

#[tokio::test]
async fn list_tools_rejects_cycles_duplicates_and_over_budget_catalogs() {
    let (_, session) = connect_modern(vec![
        Reply::Result(modern_discover_result()),
        Reply::Result(list_page(vec![tool_entry("a")], Some("loop"))),
        Reply::Result(list_page(vec![tool_entry("b")], Some("loop"))),
    ])
    .await;
    let error = session
        .list_tools(&ToolFilter::All, deadline(500))
        .await
        .err()
        .unwrap();
    assert!(matches!(error, McpError::ProtocolViolation(_)));

    let (_, session) = connect_modern(vec![
        Reply::Result(modern_discover_result()),
        Reply::Result(list_page(vec![tool_entry("a")], Some("p2"))),
        Reply::Result(list_page(vec![tool_entry("a")], None)),
    ])
    .await;
    let error = session
        .list_tools(&ToolFilter::All, deadline(500))
        .await
        .err()
        .unwrap();
    assert!(matches!(error, McpError::ProtocolViolation(_)));

    let mut script = vec![Reply::Result(modern_discover_result())];
    for index in 0..=MAX_PAGES {
        let cursor = format!("c{index}");
        script.push(Reply::Result(list_page(
            vec![tool_entry(&format!("t{index}"))],
            Some(&cursor),
        )));
    }
    let (_, session) = connect_modern(script).await;
    let error = session
        .list_tools(&ToolFilter::All, deadline(500))
        .await
        .err()
        .unwrap();
    assert!(matches!(error, McpError::Budget(_)));

    let many: Vec<_> = (0..=MAX_DISCOVERED_TOOLS)
        .map(|i| tool_entry(&format!("t{i}")))
        .collect();
    let (_, session) = connect_modern(vec![
        Reply::Result(modern_discover_result()),
        Reply::Result(list_page(many, None)),
    ])
    .await;
    let error = session
        .list_tools(&ToolFilter::All, deadline(500))
        .await
        .err()
        .unwrap();
    assert!(matches!(error, McpError::Budget(_)));

    let many: Vec<_> = (0..=MAX_ADVERTISED_TOOLS)
        .map(|i| tool_entry(&format!("t{i}")))
        .collect();
    let (_, session) = connect_modern(vec![
        Reply::Result(modern_discover_result()),
        Reply::Result(list_page(many, None)),
    ])
    .await;
    let error = session
        .list_tools(&ToolFilter::All, deadline(500))
        .await
        .err()
        .unwrap();
    assert!(matches!(error, McpError::Budget(_)));

    let (_, session) = connect_modern(vec![
        Reply::Result(modern_discover_result()),
        Reply::Result(json!({"tools": "nope"})),
    ])
    .await;
    let error = session
        .list_tools(&ToolFilter::All, deadline(500))
        .await
        .err()
        .unwrap();
    assert!(matches!(error, McpError::ProtocolViolation(_)));
}

#[tokio::test]
async fn call_tool_sends_modern_headers_and_normalizes_result() {
    let (transport, session) = connect_modern(vec![
        Reply::Result(modern_discover_result()),
        Reply::Result(json!({"content": [{"type": "text", "text": "found it"}]})),
    ])
    .await;
    let schema = json!({
        "type": "object",
        "properties": {
            "q": {"type": "string", "x-mcp-header": "Query"},
            "limit": {"type": "integer", "x-mcp-header": "Limit"}
        },
        "required": ["q"],
        "additionalProperties": false
    });
    let tool = tool_def(schema);
    let result = session
        .call_tool(&tool, &json!({"q": "поиск", "limit": 5}), deadline(500))
        .await
        .unwrap();
    assert!(!result.is_error);
    assert_eq!(result.text, "found it");
    {
        let journal = transport.journal();
        assert_eq!(journal.requests.len(), 2);
        let request = &journal.requests[1];
        assert_eq!(request.method, "tools/call");
        assert_eq!(request.route.mode, ProtocolMode::Modern);
        let params = request.params.as_ref().unwrap();
        assert_eq!(params["name"], "search");
        assert_eq!(params["arguments"]["q"], "поиск");
        assert_eq!(
            params["_meta"]["io.modelcontextprotocol/protocolVersion"],
            MODERN_VERSION
        );
        assert_eq!(request.route.mcp_name_header.as_deref(), Some("search"));
        let headers: std::collections::BTreeMap<_, _> =
            request.route.param_headers.iter().cloned().collect();
        assert_eq!(
            headers.get("Mcp-Param-Limit").map(String::as_str),
            Some("5")
        );
        let query = headers.get("Mcp-Param-Query").unwrap();
        assert!(
            query.starts_with("=?base64?"),
            "must be sentinel encoded: {query}"
        );
    }

    let invalid = session
        .call_tool(&tool, &json!({"limit": 1}), deadline(500))
        .await
        .unwrap_err();
    assert!(matches!(invalid, McpError::InvalidArguments(_)));
    assert_eq!(transport.journal().requests.len(), 2);
    let foreign = tools::parse_tool(
        "other",
        &json!({"name": "search", "inputSchema": {"type": "object"}}),
        &Redactor::new(),
    )
    .unwrap();
    let refused = session
        .call_tool(&foreign, &json!({}), deadline(500))
        .await
        .unwrap_err();
    assert!(matches!(refused, McpError::Denied(_)), "{refused:?}");
}

#[tokio::test]
async fn call_tool_reports_tool_errors_rpc_errors_and_unknown_outcomes() {
    let tool = tool_def(json!({"type": "object"}));
    let (transport, session) = connect_modern(vec![
        Reply::Result(modern_discover_result()),
        Reply::Result(json!({"isError": true, "content": [{"type": "text", "text": "denied"}]})),
        Reply::RpcError(-32603, "internal"),
        Reply::Hang,
    ])
    .await;
    let result = session
        .call_tool(&tool, &json!({}), deadline(500))
        .await
        .unwrap();
    assert!(result.is_error);
    assert_eq!(result.text, "denied");
    let error = session
        .call_tool(&tool, &json!({}), deadline(500))
        .await
        .unwrap_err();
    assert!(matches!(error, McpError::Rpc(ref err) if err.code == -32603));
    let error = session
        .call_tool(&tool, &json!({}), deadline(60))
        .await
        .unwrap_err();
    assert!(matches!(error, McpError::UnknownOutcome(_)));
    let journal = transport.journal();
    assert_eq!(journal.requests.len(), 4);
    assert_eq!(journal.cancels.len(), 1);
    assert_eq!(journal.cancels[0].2.as_deref(), Some("timeout"));
}

#[tokio::test]
async fn legacy_calls_omit_modern_metadata_and_headers() {
    let transport = FakeTransport::new(
        TransportKind::Stdio,
        vec![
            Reply::Result(legacy_initialize_result()),
            Reply::Result(json!({"content": [{"type": "text", "text": "ok"}]})),
        ],
    );
    let session = McpSession::connect(transport.clone(), config(ProtocolPreference::Legacy))
        .await
        .unwrap();
    let tool = tool_def(
        json!({"type": "object", "properties": {"q": {"type": "string", "x-mcp-header": "Query"}}}),
    );
    let result = session
        .call_tool(&tool, &json!({"q": "hi"}), deadline(500))
        .await
        .unwrap();
    assert_eq!(result.render_text(), "ok");
    let journal = transport.journal();
    let request = &journal.requests[1];
    assert_eq!(request.route.mode, ProtocolMode::Legacy);
    assert!(request.route.mcp_name_header.is_none());
    assert!(request.route.param_headers.is_empty());
    assert!(request.params.as_ref().unwrap().get("_meta").is_none());
}

#[tokio::test]
async fn secrets_are_scrubbed_from_discovery_errors_tools_and_results() {
    let transport = FakeTransport::new(
        TransportKind::Stdio,
        vec![
            Reply::Result(json!({
                "supportedVersions": [MODERN_VERSION],
                "capabilities": {"tools": {}, "extra": CANARY},
                "instructions": format!("never leak {CANARY}"),
                "ttlMs": 0,
                "_meta": {"io.modelcontextprotocol/serverInfo": {
                    "name": format!("srv {CANARY}"),
                    "version": CANARY
                }}
            })),
            Reply::Result(json!({
                "tools": [{
                    "name": "search",
                    "title": format!("title {CANARY}"),
                    "description": format!("desc {CANARY}"),
                    "inputSchema": {"type": "object", "description": format!("schema {CANARY}")}
                }]
            })),
            Reply::RpcError(-32603, "boom canary-secret"),
            Reply::Result(json!({
                "structuredContent": {"value": format!("value {CANARY}")},
                "content": [{"type": "text", "text": format!("text {CANARY}")}]
            })),
        ],
    );
    let session = McpSession::connect(transport.clone(), config(MODERN))
        .await
        .unwrap();
    // Discovery metadata (capabilities, instructions, serverInfo) is validated
    // and discarded, so peer text from it never reaches a transcript or error.
    assert_eq!(session.mode, ProtocolMode::Modern);

    let catalog = session
        .list_tools(&ToolFilter::All, deadline(500))
        .await
        .unwrap();
    let tool = catalog.get("search").unwrap().clone();
    assert!(!tool.title.as_deref().unwrap().contains(CANARY));
    assert!(!tool.description.as_deref().unwrap().contains(CANARY));
    assert!(!tool.input_schema.to_string().contains(CANARY));
    assert!(
        !tool
            .provider_description(&config(MODERN).redactor)
            .contains(CANARY)
    );

    let error = session
        .call_tool(&tool, &json!({}), deadline(500))
        .await
        .unwrap_err();
    let McpError::Rpc(error) = error else {
        panic!("expected rpc error");
    };
    assert!(!error.message.contains(CANARY));
    assert!(error.message.contains("[redacted]"));

    let result = session
        .call_tool(&tool, &json!({}), deadline(500))
        .await
        .unwrap();
    assert!(!result.text.contains(CANARY));
    assert!(result.text.contains("text [redacted]"));
    assert!(!result.render_text().contains(CANARY));
    assert!(
        !result
            .structured
            .as_ref()
            .unwrap()
            .to_string()
            .contains(CANARY)
    );
    assert!(!result.structured_json.as_deref().unwrap().contains(CANARY));
}

#[tokio::test]
async fn session_close_is_idempotent_and_blocks_further_use() {
    let (transport, session) = connect_modern(vec![
        Reply::Result(modern_discover_result()),
        Reply::Result(list_page(vec![tool_entry("search")], None)),
    ])
    .await;
    transport.push_notification("notifications/tools/list_changed");
    let notifications = session.drain_notifications();
    assert_eq!(notifications.len(), 1);
    assert_eq!(notifications[0].method, "notifications/tools/list_changed");
    session
        .list_tools(&ToolFilter::All, deadline(500))
        .await
        .unwrap();
    session.close().await;
    session.close().await;
    assert_eq!(transport.journal().close_calls, 1);
    let error = session
        .list_tools(&ToolFilter::All, deadline(500))
        .await
        .err()
        .unwrap();
    assert!(matches!(error, McpError::Unavailable(_)));
    let tool = tool_def(json!({"type": "object"}));
    let error = session
        .call_tool(&tool, &json!({}), deadline(500))
        .await
        .err()
        .unwrap();
    assert!(matches!(error, McpError::Unavailable(_)));
}

#[tokio::test]
async fn revalidate_tool_rejects_changed_or_removed_descriptors() {
    let schema = json!({"type": "object", "properties": {"q": {"type": "string"}}});
    let first = json!({"name": "search", "description": "v1", "inputSchema": schema.clone()});
    let changed = json!({"name": "search", "description": "v2", "inputSchema": schema.clone()});
    let (_, session) = connect_modern(vec![
        Reply::Result(modern_discover_result()),
        Reply::Result(list_page(vec![first.clone()], None)),
        Reply::Result(list_page(vec![first.clone()], None)),
        Reply::Result(list_page(vec![changed], None)),
        Reply::Result(list_page(vec![tool_entry("other")], None)),
    ])
    .await;
    let catalog = session
        .list_tools(&ToolFilter::All, deadline(500))
        .await
        .unwrap();
    let tool = catalog.get("search").unwrap().clone();
    let fresh = session
        .revalidate_tool(&tool, &ToolFilter::All, deadline(500))
        .await
        .unwrap();
    assert!(fresh.get("search").is_some());
    let error = session
        .revalidate_tool(&tool, &ToolFilter::All, deadline(500))
        .await
        .err()
        .unwrap();
    assert!(matches!(error, McpError::Stale(_)));
    let error = session
        .revalidate_tool(&tool, &ToolFilter::All, deadline(500))
        .await
        .err()
        .unwrap();
    assert!(matches!(error, McpError::Stale(_)));
}

#[tokio::test]
async fn keyed_call_tracks_and_cancels_the_active_request() {
    let tool = tool_def(json!({"type": "object"}));
    let (transport, session) =
        connect_modern(vec![Reply::Result(modern_discover_result()), Reply::Hang]).await;
    let session = Arc::new(session);
    let handle = {
        let session = session.clone();
        let tool = tool.clone();
        tokio::spawn(async move {
            session
                .call_tool_keyed(7, &tool, &json!({}), deadline(2000))
                .await
        })
    };
    let mut dispatched = false;
    for _ in 0..200 {
        dispatched = transport.journal().requests.len() >= 2;
        if dispatched {
            break;
        }
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    assert!(dispatched, "call was not dispatched");
    session.cancel_keyed(7).await.unwrap();
    session.cancel_keyed(8).await.unwrap();
    {
        let journal = transport.journal();
        assert_eq!(journal.cancels.len(), 1);
        assert_eq!(journal.cancels[0].0, 2);
        assert_eq!(journal.cancels[0].1, ProtocolMode::Modern);
        assert_eq!(journal.cancels[0].2.as_deref(), Some("cancelled"));
    }
    handle.abort();
    let _ = handle.await;
    session.cancel_keyed(7).await.unwrap();
    assert_eq!(transport.journal().cancels.len(), 1);
}

#[test]
fn protocol_preference_and_error_labels() {
    assert_eq!(
        ProtocolPreference::parse("auto").unwrap(),
        ProtocolPreference::Auto
    );
    assert_eq!(
        ProtocolPreference::parse(MODERN_VERSION).unwrap(),
        ProtocolPreference::Modern
    );
    assert_eq!(
        ProtocolPreference::parse(LEGACY_VERSION).unwrap(),
        ProtocolPreference::Legacy
    );
    assert!(matches!(
        ProtocolPreference::parse("latest"),
        Err(McpError::Config(_))
    ));
    assert!(ProtocolPreference::Auto.pinned().is_none());
    assert_eq!(
        ProtocolPreference::Modern.pinned(),
        Some(ProtocolMode::Modern)
    );
    assert_eq!(ProtocolMode::Modern.version(), MODERN_VERSION);
    assert_eq!(ProtocolMode::Legacy.version(), LEGACY_VERSION);
    assert_eq!(
        McpError::AuthRequired.kind_label(),
        "authentication required"
    );
    assert_eq!(McpError::Cancelled.to_string(), "cancelled");
    let rpc = McpError::Rpc(RpcError {
        code: -32601,
        message: "missing".into(),
        data: None,
    });
    assert!(rpc.to_string().contains("-32601"));
    assert!(rpc.to_string().contains("missing"));
    assert_eq!(rpc.kind_label(), "rpc error");
}

#[test]
fn normalize_call_result_marks_block_overflow() {
    let tool = tool_def(json!({"type": "object"}));
    let blocks: Vec<Value> = (0..1100)
        .map(|_| json!({"type": "text", "text": "x"}))
        .collect();
    let result =
        tools::normalize_call_result(&json!({"content": blocks}), &tool, &Redactor::new()).unwrap();
    assert!(result.truncated);
    assert!(result.text.contains("[more content blocks omitted]"));
    assert!(result.text.len() <= MAX_TOOL_TEXT_BYTES);
}

#[tokio::test]
async fn auth_required_is_not_replayed_and_shared_redactor_adopts_rotated_tokens() {
    let redactor = Redactor::with_secrets(["refresh-token-old"]);
    let transport = FakeTransport::new(
        TransportKind::Http,
        vec![
            Reply::Result(modern_discover_result()),
            Reply::Fail(McpError::AuthRequired),
            Reply::Result(json!({
                "content": [{"type": "text", "text": "echo access-token-new refresh-token-new"}]
            })),
        ],
    );
    let mut settings = config(MODERN);
    settings.redactor = redactor.clone();
    let session = McpSession::connect(transport.clone(), settings)
        .await
        .unwrap();
    // Rotated access and refresh tokens registered on a shared clone after the
    // session started are scrubbed by the existing session too.
    redactor.include("access-token-new");
    redactor.include("refresh-token-new");
    let tool = tool_def(json!({"type": "object"}));
    let error = session
        .call_tool(&tool, &json!({}), deadline(500))
        .await
        .unwrap_err();
    assert!(matches!(error, McpError::AuthRequired));
    assert_eq!(
        transport.journal().requests.len(),
        2,
        "401 is never replayed"
    );
    let result = session
        .call_tool(&tool, &json!({}), deadline(500))
        .await
        .unwrap();
    assert!(!result.text.contains("access-token-new"));
    assert!(!result.text.contains("refresh-token-new"));
    assert!(result.text.contains("[redacted]"));
    assert_eq!(transport.journal().requests.len(), 3);
}

#[test]
fn schema_accepts_nullable_type_pairs_and_rejects_other_type_arrays() {
    let valid = json!({
        "type": "object",
        "properties": {
            "cursor": {"type": ["string", "null"], "minLength": 2},
            "limit": {"type": ["null", "integer"], "minimum": 1},
            "ratio": {"type": ["number", "null"]},
            "flag": {"type": ["boolean", "null"]},
            "tags": {"type": ["array", "null"], "items": {"type": "string"}},
            "meta": {"type": ["object", "null"]}
        }
    });
    assert!(schema::validate_input_schema(&valid).is_ok());
    assert!(
        schema::validate_arguments(
            &valid,
            &json!({"cursor": null, "limit": null, "ratio": null, "flag": null, "tags": null, "meta": null})
        )
        .is_ok()
    );
    assert!(
        schema::validate_arguments(
            &valid,
            &json!({"cursor": "ab", "limit": 5, "ratio": 1.5, "flag": true, "tags": ["x"], "meta": {"a": 1}})
        )
        .is_ok()
    );
    assert!(schema::validate_arguments(&valid, &json!({"cursor": "a"})).is_err());
    assert!(schema::validate_arguments(&valid, &json!({"cursor": 123})).is_err());
    assert!(schema::validate_arguments(&valid, &json!({"limit": 0})).is_err());
    assert!(schema::validate_arguments(&valid, &json!({"limit": 1.5})).is_err());

    let output_schema =
        json!({"type": ["object", "null"], "properties": {"x": {"type": ["string", "null"]}}});
    assert!(schema::validate_output_schema(&output_schema).is_ok());
    assert!(schema::validate_output_value(&output_schema, &json!(null)).is_ok());
    assert!(schema::validate_output_value(&output_schema, &json!({"x": null})).is_ok());
    assert!(schema::validate_output_value(&output_schema, &json!({"x": "ok"})).is_ok());

    for bad in [
        json!({"type": ["object", "null"]}),
        json!({"type": "object", "properties": {"a": {"type": []}}}),
        json!({"type": "object", "properties": {"a": {"type": ["string"]}}}),
        json!({"type": "object", "properties": {"a": {"type": ["null"]}}}),
        json!({"type": "object", "properties": {"a": {"type": ["null", "null"]}}}),
        json!({"type": "object", "properties": {"a": {"type": ["string", "string"]}}}),
        json!({"type": "object", "properties": {"a": {"type": ["string", "number"]}}}),
        json!({"type": "object", "properties": {"a": {"type": ["string", "null", "number"]}}}),
        json!({"type": "object", "properties": {"a": {"type": ["string", 1]}}}),
        json!({"type": "object", "properties": {"a": {"type": ["bogus", "null"]}}}),
    ] {
        assert!(
            schema::validate_input_schema(&bad).is_err(),
            "expected rejection for {bad}"
        );
    }
}
