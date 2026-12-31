//! Local mock OAuth server tests for the native MCP OAuth client.
//!
//! Everything runs against a loopback mock authorization server: discovery
//! documents, dynamic registration, authorization redirect, token exchange,
//! refresh and revocation. No external network or real accounts are used.

use super::*;
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde_json::json;
use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

// ---------------------------------------------------------------------------
// Mock OAuth server
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
enum TokenMode {
    Normal,
    MissingType,
    Redirect,
    Error(String),
    Delay(u64),
    Scope(String),
    Status(u16, String),
}

#[derive(Clone, Debug)]
enum RevokeMode {
    Ok,
    Error(String),
    Status(u16),
    RefreshInvalidGrant,
}

#[derive(Clone, Debug)]
enum ProbeMode {
    NotFound,
    Unauthorized(Option<String>),
    UnauthorizedHeaders(Vec<String>),
    /// 2xx with a valid JSON-RPC result: the server is anonymous.
    Public,
    /// 2xx with JSON-RPC error or a non-JSON body: no information.
    JsonRpcError,
}

#[derive(Clone)]
struct Scenario {
    base: String,
    probe_mode: ProbeMode,
    custom_metadata_path: Option<String>,
    prm_path_available: bool,
    prm_root_available: bool,
    prm_resource: Option<String>,
    prm_scopes: Vec<String>,
    prm_null_scopes: bool,
    prm_authorization_servers: Option<Vec<String>>,
    metadata_rfc8414_404: bool,
    metadata_issuer: Option<String>,
    metadata_methods: Vec<String>,
    metadata_auth_methods: Option<Vec<String>>,
    metadata_grant_types: Option<Vec<String>>,
    metadata_scopes: Vec<String>,
    metadata_iss_supported: bool,
    metadata_no_registration: bool,
    metadata_no_revocation: bool,
    metadata_null_optionals: bool,
    allow_no_refresh_register: bool,
    registration_error: Option<String>,
    token_mode: TokenMode,
    refresh_mode: TokenMode,
    revoke_mode: RevokeMode,
    refresh_counter: u64,
    authorize_challenge: Option<String>,
    authorize_redirect: Option<String>,
    requests: Vec<Recorded>,
}

#[derive(Clone, Debug)]
struct Recorded {
    method: String,
    path: String,
    query: String,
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

    fn form(&self) -> HashMap<String, String> {
        form_decode(&String::from_utf8_lossy(&self.body))
    }

    fn query_params(&self) -> HashMap<String, String> {
        form_decode(&self.query)
    }
}

impl Scenario {
    fn new(base: &str) -> Self {
        Self {
            base: base.to_owned(),
            probe_mode: ProbeMode::NotFound,
            custom_metadata_path: None,
            prm_path_available: true,
            prm_root_available: true,
            prm_resource: Some(format!("{base}/mcp")),
            prm_scopes: vec!["read".to_owned()],
            prm_null_scopes: false,
            prm_authorization_servers: None,
            metadata_rfc8414_404: false,
            metadata_issuer: None,
            metadata_methods: vec!["S256".to_owned()],
            metadata_auth_methods: None,
            metadata_grant_types: None,
            metadata_scopes: Vec::new(),
            metadata_iss_supported: false,
            metadata_no_registration: false,
            metadata_no_revocation: false,
            metadata_null_optionals: false,
            allow_no_refresh_register: false,
            registration_error: None,
            token_mode: TokenMode::Normal,
            refresh_mode: TokenMode::Normal,
            revoke_mode: RevokeMode::Ok,
            refresh_counter: 0,
            authorize_challenge: None,
            authorize_redirect: None,
            requests: Vec::new(),
        }
    }
}

struct Mock {
    base: String,
    state: Arc<Mutex<Scenario>>,
    stop: Arc<AtomicBool>,
    thread: Option<thread::JoinHandle<()>>,
}

impl Mock {
    fn start(configure: impl FnOnce(&mut Scenario)) -> Self {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let base = format!("http://127.0.0.1:{port}");
        let mut scenario = Scenario::new(&base);
        configure(&mut scenario);
        let state = Arc::new(Mutex::new(scenario));
        let stop = Arc::new(AtomicBool::new(false));
        let loop_state = state.clone();
        let loop_stop = stop.clone();
        listener.set_nonblocking(true).unwrap();
        let handle = thread::spawn(move || {
            while !loop_stop.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        handle_connection(stream, &loop_state);
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });
        Self {
            base,
            state,
            stop,
            thread: Some(handle),
        }
    }

    fn endpoint(&self) -> String {
        format!("{}/mcp", self.base)
    }

    fn requests(&self) -> Vec<Recorded> {
        self.state.lock().unwrap().requests.clone()
    }

    fn requests_to(&self, path: &str) -> Vec<Recorded> {
        self.requests()
            .into_iter()
            .filter(|request| request.path == path)
            .collect()
    }

    fn set(&self, change: impl FnOnce(&mut Scenario)) {
        change(&mut self.state.lock().unwrap());
    }
}

impl Drop for Mock {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

fn handle_connection(mut stream: TcpStream, state: &Arc<Mutex<Scenario>>) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let Some(request) = read_request(&mut stream) else {
        return;
    };
    let mut scenario = state.lock().unwrap();
    scenario.requests.push(request.clone());
    let base = scenario.base.clone();
    let method = request.method.as_str();
    let path = request.path.as_str();
    if method == "GET" && scenario.custom_metadata_path.as_deref() == Some(path) {
        let body = prm_body(&scenario);
        respond(&mut stream, 200, "application/json", &[], &body);
        return;
    }
    match (method, path) {
        ("POST", "/mcp") => match &scenario.probe_mode {
            ProbeMode::NotFound => respond(&mut stream, 404, "application/json", &[], "{}"),
            ProbeMode::Unauthorized(header) => {
                let extra: Vec<(&str, String)> = header
                    .iter()
                    .map(|value| ("WWW-Authenticate", value.clone()))
                    .collect();
                respond(&mut stream, 401, "application/json", &extra, "{}");
            }
            ProbeMode::UnauthorizedHeaders(headers) => {
                let extra: Vec<(&str, String)> = headers
                    .iter()
                    .map(|value| ("WWW-Authenticate", value.clone()))
                    .collect();
                respond(&mut stream, 401, "application/json", &extra, "{}");
            }
            ProbeMode::Public => respond(
                &mut stream,
                200,
                "application/json",
                &[],
                r#"{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":"2026-07-28"}}"#,
            ),
            ProbeMode::JsonRpcError => respond(
                &mut stream,
                200,
                "application/json",
                &[],
                r#"{"jsonrpc":"2.0","id":1,"error":{"code":-32601,"message":"method not found"}}"#,
            ),
        },
        ("GET", "/.well-known/oauth-protected-resource/mcp") => {
            if scenario.prm_path_available {
                let body = prm_body(&scenario);
                respond(&mut stream, 200, "application/json", &[], &body);
            } else {
                respond(&mut stream, 404, "application/json", &[], "{}");
            }
        }
        ("GET", "/.well-known/oauth-protected-resource") => {
            if scenario.prm_root_available {
                let body = prm_body(&scenario);
                respond(&mut stream, 200, "application/json", &[], &body);
            } else {
                respond(&mut stream, 404, "application/json", &[], "{}");
            }
        }
        ("GET", "/.well-known/oauth-authorization-server") => {
            if scenario.metadata_rfc8414_404 {
                respond(&mut stream, 404, "application/json", &[], "{}");
            } else {
                let body = metadata_body(&scenario);
                respond(&mut stream, 200, "application/json", &[], &body);
            }
        }
        ("GET", "/.well-known/openid-configuration") => {
            let body = metadata_body(&scenario);
            respond(&mut stream, 200, "application/json", &[], &body);
        }
        ("POST", "/register") => {
            if let Some(error) = scenario.registration_error.clone() {
                let body =
                    json!({"error": error, "error_description": "canary-registration-description"})
                        .to_string();
                respond(&mut stream, 400, "application/json", &[], &body);
            } else {
                let parsed: serde_json::Value =
                    serde_json::from_slice(&request.body).unwrap_or(serde_json::Value::Null);
                let redirect = parsed["redirect_uris"][0]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned();
                let public = parsed["token_endpoint_auth_method"] == "none";
                let refresh = parsed["grant_types"]
                    .as_array()
                    .map(|list| list.iter().any(|value| value == "refresh_token"))
                    .unwrap_or(false);
                let refresh_ok = scenario.allow_no_refresh_register || refresh;
                if !public || !refresh_ok || redirect.is_empty() {
                    let body = json!({"error": "invalid_client_metadata"}).to_string();
                    respond(&mut stream, 400, "application/json", &[], &body);
                } else {
                    let body = json!({
                        "client_id": "nexi-test-client",
                        "redirect_uris": [redirect],
                        "registration_access_token": "reg-token-1",
                        "registration_client_uri": "http://127.0.0.1/register/nexi-test-client",
                        "client_secret": "must-not-be-used",
                    })
                    .to_string();
                    respond(&mut stream, 201, "application/json", &[], &body);
                }
            }
        }
        ("GET", "/authorize") => {
            let params = request.query_params();
            scenario.authorize_challenge = params.get("code_challenge").cloned();
            scenario.authorize_redirect = params.get("redirect_uri").cloned();
            let redirect = params.get("redirect_uri").cloned().unwrap_or_default();
            let state_value = params.get("state").cloned().unwrap_or_default();
            let location = format!("{redirect}?code=test-code-1&state={state_value}&iss={base}");
            respond(
                &mut stream,
                302,
                "text/plain",
                &[("Location", location)],
                "",
            );
        }
        ("POST", "/token") => {
            let form = request.form();
            let grant = form.get("grant_type").map(String::as_str).unwrap_or("");
            let mode = if grant == "refresh_token" {
                scenario.refresh_mode.clone()
            } else {
                scenario.token_mode.clone()
            };
            let has_client = form.get("client_id").is_some_and(|id| !id.is_empty())
                || request
                    .header("authorization")
                    .is_some_and(|value| value.starts_with("Basic "));
            let valid = match grant {
                "authorization_code" => {
                    form.get("code").map(String::as_str) == Some("test-code-1")
                        && form.get("redirect_uri") == scenario.authorize_redirect.as_ref()
                        && form.get("resource") == Some(&format!("{base}/mcp"))
                        && has_client
                        && match (
                            form.get("code_verifier"),
                            scenario.authorize_challenge.as_deref(),
                        ) {
                            (Some(verifier), Some(challenge)) => {
                                URL_SAFE_NO_PAD.encode(crypto::sha256(verifier.as_bytes()))
                                    == challenge
                            }
                            _ => false,
                        }
                }
                "refresh_token" => {
                    form.get("refresh_token")
                        .is_some_and(|token| !token.is_empty())
                        && form.get("resource") == Some(&format!("{base}/mcp"))
                        && has_client
                }
                _ => false,
            };
            if !valid {
                let body = json!({"error": "invalid_grant"}).to_string();
                respond(&mut stream, 400, "application/json", &[], &body);
                return;
            }
            if let TokenMode::Delay(millis) = mode {
                thread::sleep(Duration::from_millis(millis));
            }
            let mode = match mode {
                TokenMode::Delay(_) => TokenMode::Normal,
                other => other,
            };
            match mode {
                TokenMode::Normal | TokenMode::Delay(_) => {
                    let (body, status) = normal_token_body(&mut scenario, grant);
                    respond(&mut stream, status, "application/json", &[], &body);
                }
                TokenMode::MissingType => {
                    let body = json!({
                        "access_token": "canary-access-token-123",
                        "refresh_token": "canary-refresh-token-456",
                        "expires_in": 3600
                    })
                    .to_string();
                    respond(&mut stream, 200, "application/json", &[], &body);
                }
                TokenMode::Redirect => {
                    let location = format!("{base}/evil");
                    respond(
                        &mut stream,
                        302,
                        "text/plain",
                        &[("Location", location)],
                        "",
                    );
                }
                TokenMode::Error(code) => {
                    let body = json!({
                        "error": code,
                        "error_description": "canary-error-description test-code-1"
                    })
                    .to_string();
                    respond(&mut stream, 400, "application/json", &[], &body);
                }
                TokenMode::Scope(scope) => {
                    let body = json!({
                        "access_token": "access-scoped",
                        "refresh_token": "refresh-scoped",
                        "token_type": "Bearer",
                        "expires_in": 900,
                        "scope": scope,
                    })
                    .to_string();
                    respond(&mut stream, 200, "application/json", &[], &body);
                }
                TokenMode::Status(status, body) => {
                    respond(&mut stream, status, "application/json", &[], &body);
                }
            }
        }
        ("POST", "/revoke") => {
            let mode = scenario.revoke_mode.clone();
            match mode {
                RevokeMode::Ok => respond(&mut stream, 200, "text/plain", &[], ""),
                RevokeMode::Error(code) => {
                    let body =
                        json!({"error": code, "error_description": "canary-revoke"}).to_string();
                    respond(&mut stream, 400, "application/json", &[], &body);
                }
                RevokeMode::Status(status) => {
                    respond(&mut stream, status, "text/plain", &[], "no");
                }
                RevokeMode::RefreshInvalidGrant => {
                    let form = request.form();
                    let token = form.get("token").cloned().unwrap_or_default();
                    if token.starts_with("refresh") {
                        let body = json!({"error": "invalid_grant"}).to_string();
                        respond(&mut stream, 400, "application/json", &[], &body);
                    } else {
                        respond(&mut stream, 200, "text/plain", &[], "");
                    }
                }
            }
        }
        _ => respond(&mut stream, 404, "text/plain", &[], "not found"),
    }
}

fn prm_body(scenario: &Scenario) -> String {
    let base = &scenario.base;
    let resource = scenario.prm_resource.clone().unwrap_or_default();
    let servers = scenario
        .prm_authorization_servers
        .clone()
        .unwrap_or_else(|| vec![base.clone()]);
    let mut body = json!({
        "resource": resource,
        "authorization_servers": servers,
    });
    if scenario.prm_null_scopes {
        body["scopes_supported"] = serde_json::Value::Null;
    } else if !scenario.prm_scopes.is_empty() {
        body["scopes_supported"] = json!(scenario.prm_scopes);
    }
    body.to_string()
}

fn metadata_body(scenario: &Scenario) -> String {
    let base = &scenario.base;
    let issuer = scenario
        .metadata_issuer
        .clone()
        .unwrap_or_else(|| base.clone());
    let mut metadata = json!({
        "issuer": issuer,
        "authorization_endpoint": format!("{base}/authorize"),
        "token_endpoint": format!("{base}/token"),
        "code_challenge_methods_supported": scenario.metadata_methods,
    });
    if scenario.metadata_null_optionals {
        metadata["registration_endpoint"] = serde_json::Value::Null;
        metadata["revocation_endpoint"] = serde_json::Value::Null;
        metadata["token_endpoint_auth_methods_supported"] = serde_json::Value::Null;
        metadata["scopes_supported"] = serde_json::Value::Null;
    } else {
        if !scenario.metadata_no_registration {
            metadata["registration_endpoint"] = json!(format!("{base}/register"));
        }
        if !scenario.metadata_no_revocation {
            metadata["revocation_endpoint"] = json!(format!("{base}/revoke"));
        }
        if let Some(methods) = &scenario.metadata_auth_methods {
            metadata["token_endpoint_auth_methods_supported"] = json!(methods);
        }
        if !scenario.metadata_scopes.is_empty() {
            metadata["scopes_supported"] = json!(scenario.metadata_scopes);
        }
    }
    if let Some(grants) = &scenario.metadata_grant_types {
        metadata["grant_types_supported"] = json!(grants);
    }
    if scenario.metadata_iss_supported {
        metadata["authorization_response_iss_parameter_supported"] = json!(true);
    }
    metadata.to_string()
}

fn normal_token_body(scenario: &mut Scenario, grant: &str) -> (String, u16) {
    if grant == "refresh_token" {
        scenario.refresh_counter += 1;
        if scenario.refresh_counter == 1 {
            let body = json!({
                "access_token": "access-2",
                "refresh_token": "refresh-2",
                "token_type": "Bearer",
                "expires_in": 1800,
                "scope": "read",
            })
            .to_string();
            return (body, 200);
        }
        // Later refreshes omit refresh_token: the client must keep the old one.
        let body = json!({
            "access_token": "access-3",
            "token_type": "Bearer",
            "expires_in": 1800,
            "scope": "read",
        })
        .to_string();
        return (body, 200);
    }
    let body = json!({
        "access_token": "access-1",
        "refresh_token": "refresh-1",
        "token_type": "Bearer",
        "expires_in": 3600,
        "scope": "read",
    })
    .to_string();
    (body, 200)
}

fn read_request(stream: &mut TcpStream) -> Option<Recorded> {
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 2048];
    let header_end = loop {
        let read = stream.read(&mut chunk).ok()?;
        if read == 0 {
            return None;
        }
        buffer.extend_from_slice(&chunk[..read]);
        if let Some(index) = buffer.windows(4).position(|window| window == b"\r\n\r\n") {
            break index + 4;
        }
        if buffer.len() > 64 * 1024 {
            return None;
        }
    };
    let head = String::from_utf8_lossy(&buffer[..header_end]).to_string();
    let mut lines = head.split("\r\n");
    let request_line = lines.next()?;
    let mut parts = request_line.split_whitespace();
    let method = parts.next()?.to_owned();
    let target = parts.next()?.to_owned();
    let (path, query) = match target.split_once('?') {
        Some((path, query)) => (path.to_owned(), query.to_owned()),
        None => (target, String::new()),
    };
    let mut headers = Vec::new();
    let mut content_length = 0usize;
    for line in lines {
        if let Some((key, value)) = line.split_once(':') {
            let key = key.trim().to_ascii_lowercase();
            let value = value.trim().to_owned();
            if key == "content-length" {
                content_length = value.parse().unwrap_or(0);
            }
            headers.push((key, value));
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
        query,
        headers,
        body,
    })
}

fn respond(
    stream: &mut TcpStream,
    status: u16,
    content_type: &str,
    extra: &[(&str, String)],
    body: &str,
) {
    let reason = match status {
        200 => "OK",
        201 => "Created",
        302 => "Found",
        400 => "Bad Request",
        404 => "Not Found",
        500 => "Internal Server Error",
        _ => "Status",
    };
    let mut head = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n",
        body.len()
    );
    for (key, value) in extra {
        head.push_str(&format!("{key}: {value}\r\n"));
    }
    head.push_str("\r\n");
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(body.as_bytes());
    let _ = stream.flush();
}

fn form_decode(text: &str) -> HashMap<String, String> {
    let mut out = HashMap::new();
    for pair in text.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        out.insert(percent_decode(key), percent_decode(value));
    }
    out
}

fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'+' => {
                out.push(b' ');
                index += 1;
            }
            b'%' if index + 2 < bytes.len() => {
                let high = u8::from_str_radix(&text[index + 1..index + 3], 16).unwrap_or(0);
                out.push(high);
                index += 3;
            }
            byte => {
                out.push(byte);
                index += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

// ---------------------------------------------------------------------------
// Login test helpers
// ---------------------------------------------------------------------------

fn query_param(url: &str, key: &str) -> Option<String> {
    let parsed = Url::parse(url).ok()?;
    parsed
        .query_pairs()
        .find(|(name, _)| name == key)
        .map(|(_, value)| value.into_owned())
}

fn browser_client() -> reqwest::blocking::Client {
    reqwest::blocking::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .build()
        .unwrap()
}

/// Simulate a browser: fetch the authorization URL, follow the server's 302
/// to the loopback redirect URI, and complete the callback request.
fn drive_browser(authorization_url: &str) -> Result<(), String> {
    let client = browser_client();
    let response = client
        .get(authorization_url)
        .send()
        .map_err(|_| "browser could not load the authorization URL".to_string())?;
    if response.status().as_u16() != 302 {
        return Err(format!("authorize returned {}", response.status()));
    }
    let location = response
        .headers()
        .get("location")
        .and_then(|value| value.to_str().ok())
        .ok_or_else(|| "authorize returned no redirect".to_string())?
        .to_owned();
    let callback = client
        .get(&location)
        .send()
        .map_err(|_| "browser could not reach the loopback callback".to_string())?;
    if callback.status().as_u16() != 200 {
        return Err(format!("callback returned {}", callback.status()));
    }
    Ok(())
}

fn login_with(
    mock: &Mock,
    client_id: Option<&str>,
    limit: Duration,
    mut present: impl FnMut(&LoginPrompt) -> Result<(), String>,
) -> Result<Session, String> {
    let cancel = AtomicBool::new(false);
    let options = LoginOptions {
        client_id: client_id.map(str::to_owned),
        login_timeout: limit,
        open_browser: false,
        ..LoginOptions::default()
    };
    let mut on_event = |event: LoginEvent| match event {
        LoginEvent::Prompt(prompt) => present(&prompt),
        LoginEvent::Browser { .. } => Ok(()),
    };
    login_inner(
        &mock.endpoint(),
        options,
        &mut on_event,
        &cancel,
        register::register,
    )
}

fn login_auto(mock: &Mock, client_id: Option<&str>) -> Result<Session, String> {
    login_with(
        mock,
        client_id,
        Duration::from_secs(10),
        |prompt: &LoginPrompt| {
            let url = prompt.url.clone();
            thread::spawn(move || {
                let _ = drive_browser(&url);
            });
            Ok(())
        },
    )
}

fn login_capturing(mock: &Mock, client_id: Option<&str>) -> (Result<Session, String>, Vec<String>) {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let sink = seen.clone();
    let result = login_with(
        mock,
        client_id,
        Duration::from_secs(10),
        move |prompt: &LoginPrompt| {
            sink.lock().unwrap().push(prompt.url.clone());
            let url = prompt.url.clone();
            thread::spawn(move || {
                let _ = drive_browser(&url);
            });
            Ok(())
        },
    );
    let urls = seen.lock().unwrap().clone();
    (result, urls)
}

/// Login where the presented URL is answered with an arbitrary callback query.
fn login_with_callback(
    mock: &Mock,
    build_callback: impl Fn(&str) -> String + Send + 'static,
) -> Result<Session, String> {
    login_with(
        mock,
        None,
        Duration::from_secs(10),
        move |prompt: &LoginPrompt| {
            let target = build_callback(&prompt.url);
            thread::spawn(move || {
                let client = browser_client();
                let _ = client.get(&target).send();
            });
            Ok(())
        },
    )
}

fn successful_session(mock: &Mock) -> Session {
    login_auto(mock, None).expect("mock login should succeed")
}

// ---------------------------------------------------------------------------
// Login, discovery and registration tests
// ---------------------------------------------------------------------------

#[test]
fn login_with_dynamic_registration_completes_a_session() {
    let mock = Mock::start(|_| {});
    let (result, seen) = login_capturing(&mock, None);
    let session = result.expect("login should succeed");

    assert_eq!(session.access_token, "access-1");
    assert_eq!(session.refresh_token.as_deref(), Some("refresh-1"));
    assert_eq!(session.token_type, "Bearer");
    assert_eq!(session.expires_at, Some(session.issued_at + 3600));
    assert_eq!(session.issuer, mock.base);
    assert_eq!(session.resource, mock.endpoint());
    assert_eq!(session.client_id, "nexi-test-client");
    assert_eq!(session.token_endpoint, format!("{}/token", mock.base));
    assert_eq!(session.scopes, vec!["read"]);
    assert_eq!(
        session.revocation_endpoint.as_deref(),
        Some(format!("{}/revoke", mock.base).as_str())
    );
    let registration = session
        .registration
        .as_ref()
        .expect("registration recorded");
    assert_eq!(registration.client_id, "nexi-test-client");
    assert_eq!(
        registration.registration_endpoint.as_deref(),
        Some(format!("{}/register", mock.base).as_str())
    );
    assert!(
        registration.registration_access_token.is_none(),
        "registration tokens are discarded for a public client"
    );
    assert!(registration.client_secret.is_none());
    assert!(validate(&session, &mock.endpoint()).is_ok());
    let redirect_uri = session.redirect_uri.clone().expect("redirect URI recorded");
    assert!(redirect_uri.starts_with("http://127.0.0.1:"));
    assert!(redirect_uri.ends_with("/callback"));

    // The presented authorization URL carries PKCE S256, state and resource.
    assert_eq!(seen.len(), 1);
    let url = &seen[0];
    assert!(
        url.starts_with(&format!("{}/authorize?", mock.base)),
        "{url}"
    );
    assert_eq!(query_param(url, "response_type").as_deref(), Some("code"));
    assert_eq!(
        query_param(url, "client_id").as_deref(),
        Some("nexi-test-client")
    );
    assert_eq!(
        query_param(url, "code_challenge_method").as_deref(),
        Some("S256")
    );
    assert_eq!(
        query_param(url, "resource").as_deref(),
        Some(mock.endpoint().as_str())
    );
    // Scope defaults to the protected resource's scopes_supported.
    assert_eq!(query_param(url, "scope").as_deref(), Some("read"));
    let challenge = query_param(url, "code_challenge").unwrap();
    let state = query_param(url, "state").unwrap();
    assert_eq!(challenge.len(), 43);
    assert_eq!(state.len(), 43);
    assert!(
        query_param(url, "redirect_uri")
            .unwrap()
            .starts_with("http://127.0.0.1:")
    );

    // The endpoint was probed once, read-only and without credentials.
    let probes = mock.requests_to("/mcp");
    assert_eq!(probes.len(), 1);
    assert_eq!(probes[0].method, "POST");
    assert!(probes[0].header("authorization").is_none());

    // Registration asked for a public native client and the token request
    // carried PKCE.
    let registrations = mock.requests_to("/register");
    assert_eq!(registrations.len(), 1);
    let registration_body: serde_json::Value =
        serde_json::from_slice(&registrations[0].body).unwrap();
    assert_eq!(registration_body["token_endpoint_auth_method"], "none");
    assert_eq!(registration_body["application_type"], "native");
    assert_eq!(registration_body["client_name"], "Nexi Agent");
    assert_eq!(registration_body["grant_types"][1], "refresh_token");
    assert_eq!(registration_body["response_types"][0], "code");
    assert!(registration_body.get("scope").is_none());
    let token_requests = mock.requests_to("/token");
    assert_eq!(token_requests.len(), 1);
    let form = token_requests[0].form();
    assert_eq!(
        form.get("grant_type").map(String::as_str),
        Some("authorization_code")
    );
    assert_eq!(form.get("code").map(String::as_str), Some("test-code-1"));
    assert_eq!(
        form.get("resource").map(String::as_str),
        Some(mock.endpoint().as_str())
    );
    assert_eq!(
        form.get("client_id").map(String::as_str),
        Some("nexi-test-client")
    );
    assert!(form.contains_key("code_verifier"));

    // No secret material in Debug or Display.
    let debug = format!("{session:?}");
    for secret in ["access-1", "refresh-1", "reg-token-1", "must-not-be-used"] {
        assert!(!debug.contains(secret), "Debug leaked {secret}: {debug}");
    }
    let display = format!("{session}");
    assert!(display.contains(&mock.endpoint()));
    assert!(!display.contains("access-1"));
    assert!(!display.contains("refresh-1"));

    // Stored-session binding validation.
    assert!(validate(&session, &mock.endpoint()).is_ok());
    assert!(validate(&session, &format!("{}/other", mock.base)).is_err());
}

#[test]
fn login_with_preconfigured_client_id_skips_registration() {
    let mock = Mock::start(|_| {});
    let session = login_auto(&mock, Some("preconfigured-client")).expect("login should succeed");
    assert_eq!(session.client_id, "preconfigured-client");
    assert!(session.registration.is_none());
    assert!(mock.requests_to("/register").is_empty());
    let token_requests = mock.requests_to("/token");
    assert_eq!(
        form_of(&token_requests[0])
            .get("client_id")
            .map(String::as_str),
        Some("preconfigured-client")
    );
}

fn form_of(request: &Recorded) -> HashMap<String, String> {
    request.form()
}

#[test]
fn login_rejects_unusable_configured_client_id() {
    let mock = Mock::start(|_| {});
    let error = login_auto(&mock, Some("bad client")).unwrap_err();
    assert_eq!(error, "configured OAuth client_id is unusable");
}

#[test]
fn login_requires_registration_or_a_configured_client() {
    let mock = Mock::start(|scenario| scenario.metadata_no_registration = true);
    let error = login_auto(&mock, None).unwrap_err();
    assert!(error.contains("dynamic client registration"), "{error}");
    assert_eq!(mock.requests_to("/token").len(), 0);
}

#[test]
fn login_falls_back_to_root_protected_resource_metadata() {
    let mock = Mock::start(|scenario| scenario.prm_path_available = false);
    let session = login_auto(&mock, None).expect("root metadata fallback should work");
    assert_eq!(session.access_token, "access-1");
    assert_eq!(
        mock.requests_to("/.well-known/oauth-protected-resource")
            .len(),
        1
    );
}

#[test]
fn login_rejects_protected_resource_mismatch() {
    let mock =
        Mock::start(|scenario| scenario.prm_resource = Some("http://127.0.0.1:9/other".to_owned()));
    let error = login_auto(&mock, None).unwrap_err();
    assert!(
        error.contains("does not match the MCP server URL"),
        "{error}"
    );
    assert_eq!(mock.requests_to("/register").len(), 0);
    assert_eq!(mock.requests_to("/token").len(), 0);
}

#[test]
fn login_rejects_authorization_server_issuer_mismatch() {
    let mock = Mock::start(|scenario| {
        scenario.metadata_issuer = Some("https://evil.example.com".to_owned())
    });
    let error = login_auto(&mock, None).unwrap_err();
    assert!(error.contains("issuer mismatch"), "{error}");
    assert_eq!(mock.requests_to("/token").len(), 0);
}

#[test]
fn login_requires_pkce_s256() {
    let mock = Mock::start(|scenario| scenario.metadata_methods = vec!["plain".to_owned()]);
    let error = login_auto(&mock, None).unwrap_err();
    assert!(error.contains("PKCE S256"), "{error}");
    assert_eq!(mock.requests_to("/token").len(), 0);
}

#[test]
fn login_requires_metadata_pkce_list() {
    let mock = Mock::start(|scenario| scenario.metadata_methods = Vec::new());
    let error = login_auto(&mock, None).unwrap_err();
    assert!(error.contains("PKCE S256"), "{error}");
}

#[test]
fn login_uses_openid_discovery_fallback() {
    let mock = Mock::start(|scenario| scenario.metadata_rfc8414_404 = true);
    let session = login_auto(&mock, None).expect("OIDC discovery fallback should work");
    assert_eq!(session.access_token, "access-1");
    assert_eq!(
        mock.requests_to("/.well-known/openid-configuration").len(),
        1
    );
}

#[test]
fn login_registration_error_is_sanitized() {
    let mock = Mock::start(|scenario| {
        scenario.registration_error = Some("invalid_redirect_uri".to_owned())
    });
    let error = login_auto(&mock, None).unwrap_err();
    assert_eq!(error, "client registration failed: invalid_redirect_uri");
    assert!(!error.contains("canary"));
}

#[test]
fn login_registration_malformed_error_code_is_sanitized() {
    let mock = Mock::start(|scenario| {
        scenario.registration_error = Some("bad code with space".to_owned())
    });
    let error = login_auto(&mock, None).unwrap_err();
    assert_eq!(error, "client registration failed: unknown_error");
}

// ---------------------------------------------------------------------------
// Callback validation, cancellation and deadlines
// ---------------------------------------------------------------------------

#[test]
fn login_reports_authorization_denied_without_description() {
    let mock = Mock::start(|_| {});
    let error = login_with_callback(&mock, |url| {
        let redirect = query_param(url, "redirect_uri").unwrap();
        let state = query_param(url, "state").unwrap();
        format!("{redirect}?error=access_denied&error_description=canary-description&state={state}")
    })
    .unwrap_err();
    assert_eq!(error, "authorization failed: access_denied");
    assert!(!error.contains("canary"));
}

#[test]
fn login_ignores_stray_callback_state_mismatch_and_continues_waiting() {
    let mock = Mock::start(|_| {});
    let bad_statuses = Arc::new(Mutex::new(Vec::new()));
    let captured = bad_statuses.clone();
    let session = login_with(&mock, None, Duration::from_secs(5), move |prompt| {
        let url = prompt.url.clone();
        let captured = captured.clone();
        thread::spawn(move || {
            let client = browser_client();
            let redirect = query_param(&url, "redirect_uri").unwrap();
            // Stray callback with wrong state and missing state get 400 and do not abort login.
            let wrong = client
                .get(format!("{redirect}?code=stale&state=wrong-state"))
                .send()
                .unwrap();
            captured.lock().unwrap().push(wrong.status().as_u16());
            let missing = client.get(format!("{redirect}?code=stale")).send().unwrap();
            captured.lock().unwrap().push(missing.status().as_u16());
            // The legitimate callback still completes login.
            let _ = drive_browser(&url);
        });
        Ok(())
    })
    .expect("stray bad-state callbacks must not abort a live login");
    assert_eq!(session.access_token, "access-1");
    assert_eq!(*bad_statuses.lock().unwrap(), vec![400, 400]);
    assert_eq!(mock.requests_to("/token").len(), 1);
}

#[test]
fn login_rejects_callback_issuer_mismatch() {
    let mock = Mock::start(|_| {});
    let error = login_with_callback(&mock, |url| {
        let redirect = query_param(url, "redirect_uri").unwrap();
        let state = query_param(url, "state").unwrap();
        format!("{redirect}?code=test-code-1&state={state}&iss=https://evil.example.com")
    })
    .unwrap_err();
    assert_eq!(error, "callback issuer mismatch");
    assert_eq!(mock.requests_to("/token").len(), 0);
}

#[test]
fn login_rejects_repeated_callback_parameters() {
    let mock = Mock::start(|_| {});
    let error = login_with_callback(&mock, |url| {
        let redirect = query_param(url, "redirect_uri").unwrap();
        let state = query_param(url, "state").unwrap();
        format!("{redirect}?code=one&code=two&state={state}")
    })
    .unwrap_err();
    assert_eq!(error, "callback repeated a parameter");
}

#[test]
fn login_rejects_callback_without_code() {
    let mock = Mock::start(|_| {});
    let error = login_with_callback(&mock, |url| {
        let redirect = query_param(url, "redirect_uri").unwrap();
        let state = query_param(url, "state").unwrap();
        format!("{redirect}?state={state}")
    })
    .unwrap_err();
    assert_eq!(error, "callback omitted the authorization code");
}

#[test]
fn login_times_out_without_callback() {
    let mock = Mock::start(|_| {});
    let seen = Arc::new(Mutex::new(Vec::new()));
    let sink = seen.clone();
    let started = Instant::now();
    let error = login_with(
        &mock,
        None,
        Duration::from_millis(150),
        move |prompt: &LoginPrompt| {
            sink.lock().unwrap().push(prompt.url.clone());
            Ok(())
        },
    )
    .unwrap_err();
    assert_eq!(error, "login timed out");
    assert!(started.elapsed() < Duration::from_secs(5));
    assert_eq!(seen.lock().unwrap().len(), 1);
    assert_eq!(mock.requests_to("/token").len(), 0);
}

#[test]
fn login_can_be_cancelled_while_waiting() {
    let mock = Mock::start(|_| {});
    let cancel = Arc::new(AtomicBool::new(false));
    let trigger = cancel.clone();
    thread::spawn(move || {
        thread::sleep(Duration::from_millis(120));
        trigger.store(true, Ordering::Release);
    });
    let started = Instant::now();
    let mut on_event = |_event: LoginEvent| Ok(());
    let options = LoginOptions {
        login_timeout: Duration::from_secs(10),
        open_browser: false,
        ..LoginOptions::default()
    };
    let error = login_inner(
        &mock.endpoint(),
        options,
        &mut on_event,
        &cancel,
        register::register,
    )
    .unwrap_err();
    assert_eq!(error, "login cancelled");
    assert!(started.elapsed() < Duration::from_secs(3));
    assert_eq!(mock.requests_to("/token").len(), 0);
}

#[test]
fn login_cancelled_before_start_makes_no_requests() {
    let mock = Mock::start(|_| {});
    let cancel = AtomicBool::new(true);
    let mut on_event = |_event: LoginEvent| -> Result<(), String> {
        panic!("present must not be called after cancellation")
    };
    let options = LoginOptions {
        login_timeout: Duration::from_secs(10),
        open_browser: false,
        ..LoginOptions::default()
    };
    let error = login_inner(
        &mock.endpoint(),
        options,
        &mut on_event,
        &cancel,
        register::register,
    )
    .unwrap_err();
    assert_eq!(error, "login cancelled");
    assert!(mock.requests().is_empty());
}

// ---------------------------------------------------------------------------
// Token endpoint failure handling
// ---------------------------------------------------------------------------

#[test]
fn token_error_is_sanitized() {
    let mock =
        Mock::start(|scenario| scenario.token_mode = TokenMode::Error("invalid_grant".to_owned()));
    let error = login_auto(&mock, None).unwrap_err();
    assert_eq!(
        error,
        "token endpoint rejected the code exchange: invalid_grant"
    );
    for canary in ["canary", "test-code-1"] {
        assert!(!error.contains(canary), "{error}");
    }
}

#[test]
fn token_response_without_bearer_type_is_rejected_without_leaks() {
    let mock = Mock::start(|scenario| scenario.token_mode = TokenMode::MissingType);
    let error = login_auto(&mock, None).unwrap_err();
    assert!(
        error.contains("token type") || error.contains("Bearer"),
        "{error}"
    );
    for canary in ["canary-access-token-123", "canary-refresh-token-456"] {
        assert!(!error.contains(canary), "{error}");
    }
}

#[test]
fn token_endpoint_redirects_are_not_followed() {
    let mock = Mock::start(|scenario| scenario.token_mode = TokenMode::Redirect);
    let error = login_auto(&mock, None).unwrap_err();
    assert!(
        error.contains("token exchange request failed") && error.contains("redirect"),
        "{error}"
    );
    assert_eq!(mock.requests_to("/token").len(), 1);
    assert!(mock.requests_to("/evil").is_empty());
}

#[test]
fn token_exchange_respects_the_login_deadline() {
    let mock = Mock::start(|scenario| scenario.token_mode = TokenMode::Delay(1500));
    let started = Instant::now();
    let error = login_with(
        &mock,
        None,
        Duration::from_millis(400),
        |prompt: &LoginPrompt| {
            let url = prompt.url.clone();
            thread::spawn(move || {
                let _ = drive_browser(&url);
            });
            Ok(())
        },
    )
    .unwrap_err();
    assert_eq!(error, "token exchange timed out");
    assert!(started.elapsed() < Duration::from_secs(3));
}

// ---------------------------------------------------------------------------
// Refresh
// ---------------------------------------------------------------------------

#[test]
fn refresh_rotates_tokens_and_preserves_binding() {
    let mock = Mock::start(|_| {});
    let session = successful_session(&mock);
    let refreshed = refresh(&session).expect("refresh should succeed");
    assert_eq!(refreshed.access_token, "access-2");
    assert_eq!(refreshed.refresh_token.as_deref(), Some("refresh-2"));
    assert_eq!(refreshed.expires_at, Some(refreshed.issued_at + 1800));
    assert_eq!(refreshed.issuer, session.issuer);
    assert_eq!(refreshed.resource, session.resource);
    assert_eq!(refreshed.client_id, session.client_id);
    assert_eq!(refreshed.token_endpoint, session.token_endpoint);
    assert_eq!(refreshed.revocation_endpoint, session.revocation_endpoint);
    assert_eq!(refreshed.redirect_uri, session.redirect_uri);
    assert_eq!(refreshed.scopes, session.scopes);
    assert_eq!(
        refreshed
            .registration
            .as_ref()
            .map(|registration| &registration.client_id),
        session
            .registration
            .as_ref()
            .map(|registration| &registration.client_id)
    );
    assert!(refreshed.issued_at >= session.issued_at);

    // A second refresh without a new refresh token keeps the previous one.
    let again = refresh(&refreshed).expect("second refresh should succeed");
    assert_eq!(again.access_token, "access-3");
    assert_eq!(again.refresh_token.as_deref(), Some("refresh-2"));

    let token_requests = mock.requests_to("/token");
    assert_eq!(token_requests.len(), 3);
    let form = token_requests[1].form();
    assert_eq!(
        form.get("grant_type").map(String::as_str),
        Some("refresh_token")
    );
    assert_eq!(
        form.get("refresh_token").map(String::as_str),
        Some("refresh-1")
    );
    assert_eq!(
        form.get("client_id").map(String::as_str),
        Some("nexi-test-client")
    );
    assert_eq!(
        form.get("resource").map(String::as_str),
        Some(mock.endpoint().as_str())
    );

    let debug = format!("{refreshed:?}");
    assert!(!debug.contains("access-2"));
    assert!(!debug.contains("refresh-2"));
}

#[test]
fn refresh_rejection_is_safe() {
    let mock = Mock::start(|_| {});
    let session = successful_session(&mock);
    mock.set(|scenario| scenario.refresh_mode = TokenMode::Error("invalid_grant".to_owned()));
    let error = refresh(&session).unwrap_err();
    assert_eq!(error, "refresh rejected: invalid_grant");
    for secret in ["access-1", "refresh-1", "canary"] {
        assert!(!error.contains(secret), "{error}");
    }
}

#[test]
fn refresh_requires_a_refresh_token() {
    let mock = Mock::start(|_| {});
    let mut session = successful_session(&mock);
    let before = mock.requests_to("/token").len();
    session.refresh_token = None;
    let error = refresh(&session).unwrap_err();
    assert_eq!(error, "OAuth session has no refresh token");
    assert_eq!(mock.requests_to("/token").len(), before);
}

#[test]
fn refresh_rejects_scope_escalation() {
    let mock = Mock::start(|_| {});
    let session = successful_session(&mock);
    mock.set(|scenario| scenario.refresh_mode = TokenMode::Scope("read write admin".to_owned()));
    let error = refresh(&session).unwrap_err();
    assert_eq!(error, "refresh granted scopes beyond the stored session");
}

#[test]
fn refresh_tolerates_narrower_scope() {
    let mock = Mock::start(|_| {});
    let mut session = successful_session(&mock);
    session.scopes = vec!["read".to_owned(), "write".to_owned()];
    mock.set(|scenario| scenario.refresh_mode = TokenMode::Scope("read".to_owned()));
    let refreshed = refresh(&session).expect("narrower scope is acceptable");
    assert_eq!(refreshed.scopes, vec!["read"]);
}

#[test]
fn refresh_rejects_tampered_sessions() {
    let mock = Mock::start(|_| {});
    let session = successful_session(&mock);
    let before = mock.requests_to("/token").len();
    let mut tampered = session.clone();
    tampered.access_token = "bad\ntoken".to_owned();
    assert!(refresh(&tampered).is_err());
    let mut tampered = session.clone();
    tampered.token_endpoint = "http://auth.example.com/token".to_owned();
    assert!(refresh(&tampered).is_err());
    assert_eq!(mock.requests_to("/token").len(), before);
}

// ---------------------------------------------------------------------------
// Revocation
// ---------------------------------------------------------------------------

#[test]
fn revoke_revokes_refresh_and_access_tokens() {
    let mock = Mock::start(|_| {});
    let session = successful_session(&mock);
    revoke(&session).expect("revoke should succeed");
    let revocations = mock.requests_to("/revoke");
    assert_eq!(revocations.len(), 2);
    let first = revocations[0].form();
    assert_eq!(first.get("token").map(String::as_str), Some("refresh-1"));
    assert_eq!(
        first.get("token_type_hint").map(String::as_str),
        Some("refresh_token")
    );
    assert_eq!(
        first.get("client_id").map(String::as_str),
        Some("nexi-test-client")
    );
    let second = revocations[1].form();
    assert_eq!(second.get("token").map(String::as_str), Some("access-1"));
    assert_eq!(
        second.get("token_type_hint").map(String::as_str),
        Some("access_token")
    );
}

#[test]
fn revoke_treats_invalid_grant_as_success() {
    let mock = Mock::start(|_| {});
    let session = successful_session(&mock);
    mock.set(|scenario| scenario.revoke_mode = RevokeMode::RefreshInvalidGrant);
    revoke(&session).expect("already-invalid refresh token is idempotent success");
    assert_eq!(mock.requests_to("/revoke").len(), 2);
}

#[test]
fn revoke_without_endpoint_is_ok() {
    let mock = Mock::start(|scenario| scenario.metadata_no_revocation = true);
    let session = successful_session(&mock);
    assert!(session.revocation_endpoint.is_none());
    revoke(&session).expect("nothing to revoke server-side");
    assert!(mock.requests_to("/revoke").is_empty());
}

#[test]
fn revoke_reports_server_failure_safely() {
    let mock = Mock::start(|_| {});
    let session = successful_session(&mock);
    mock.set(|scenario| scenario.revoke_mode = RevokeMode::Status(500));
    let error = revoke(&session).unwrap_err();
    assert_eq!(error, "revocation rejected: HTTP 500");
    assert!(!error.contains("refresh-1"));
    assert!(!error.contains("access-1"));
}

#[test]
fn revoke_sanitizes_error_codes() {
    let mock = Mock::start(|_| {});
    let session = successful_session(&mock);
    mock.set(|scenario| scenario.revoke_mode = RevokeMode::Error("bad code with space".to_owned()));
    let error = revoke(&session).unwrap_err();
    assert_eq!(error, "revocation rejected: unknown_error");
    assert!(!error.contains("canary"));
}

// ---------------------------------------------------------------------------
// Stored session validation and serialization
// ---------------------------------------------------------------------------

#[test]
fn validate_rejects_tampered_sessions() {
    let mock = Mock::start(|_| {});
    let session = successful_session(&mock);
    let url = mock.endpoint();

    let mut tampered = session.clone();
    tampered.access_token = "bad token".to_owned();
    assert!(validate(&tampered, &url).is_err());

    let mut tampered = session.clone();
    tampered.refresh_token = Some("bad\ntoken".to_owned());
    assert!(validate(&tampered, &url).is_err());

    let mut tampered = session.clone();
    tampered.token_type = "MAC".to_owned();
    assert!(validate(&tampered, &url).is_err());

    let mut tampered = session.clone();
    tampered.issued_at = 0;
    assert!(validate(&tampered, &url).is_err());

    let mut tampered = session.clone();
    tampered.expires_at = Some(tampered.issued_at.saturating_sub(1));
    assert!(validate(&tampered, &url).is_err());

    let mut tampered = session.clone();
    tampered.expires_at = Some(tampered.issued_at + MAX_TOKEN_LIFETIME + 10_000);
    assert!(validate(&tampered, &url).is_err());

    let mut tampered = session.clone();
    tampered.client_id = "bad client".to_owned();
    assert!(validate(&tampered, &url).is_err());

    let mut tampered = session.clone();
    tampered.issuer = "not a url".to_owned();
    assert!(validate(&tampered, &url).is_err());

    let mut tampered = session.clone();
    tampered.resource = format!("{}/other", mock.base);
    assert!(validate(&tampered, &url).is_err());

    let mut tampered = session.clone();
    tampered.token_endpoint = "http://auth.example.com/token".to_owned();
    assert!(validate(&tampered, &url).is_err());

    let mut tampered = session.clone();
    tampered.revocation_endpoint = Some("not a url".to_owned());
    assert!(validate(&tampered, &url).is_err());

    let mut tampered = session.clone();
    tampered.redirect_uri = Some("https://evil.example/callback".to_owned());
    assert!(validate(&tampered, &url).is_err());

    let mut tampered = session.clone();
    tampered.redirect_uri = Some("http://127.0.0.1:99999/callback".to_owned());
    assert!(validate(&tampered, &url).is_err());

    let mut tampered = session.clone();
    tampered.scopes = vec!["has space".to_owned()];
    assert!(validate(&tampered, &url).is_err());

    let mut tampered = session.clone();
    tampered.registration = Some(Registration {
        client_id: "other-client".to_owned(),
        registration_access_token: None,
        registration_endpoint: None,
        client_secret: None,
    });
    assert!(validate(&tampered, &url).is_err());

    let mut tampered = session.clone();
    tampered.registration = Some(Registration {
        client_id: tampered.client_id.clone(),
        registration_access_token: Some("bad token".to_owned()),
        registration_endpoint: None,
        client_secret: None,
    });
    assert!(validate(&tampered, &url).is_err());

    // The original session still validates.
    assert!(validate(&session, &url).is_ok());
}

#[test]
fn session_serde_round_trip_and_defaults() {
    let mock = Mock::start(|_| {});
    let session = successful_session(&mock);
    let encoded = serde_json::to_string(&session).unwrap();
    let decoded: Session = serde_json::from_str(&encoded).unwrap();
    assert!(validate(&decoded, &mock.endpoint()).is_ok());
    assert_eq!(decoded.access_token, session.access_token);
    assert_eq!(decoded.resource, session.resource);

    // Records written before optional fields existed still parse.
    let legacy = json!({
        "access_token": "legacy-access",
        "token_type": "Bearer",
        "issued_at": session.issued_at,
        "issuer": session.issuer,
        "resource": session.resource,
        "client_id": session.client_id,
        "token_endpoint": session.token_endpoint,
    });
    let decoded: Session = serde_json::from_value(legacy).unwrap();
    assert!(decoded.refresh_token.is_none());
    assert!(decoded.expires_at.is_none());
    assert!(decoded.scopes.is_empty());
    assert!(decoded.registration.is_none());
    assert!(decoded.revocation_endpoint.is_none());
    assert!(decoded.redirect_uri.is_none());
    assert!(validate(&decoded, &mock.endpoint()).is_ok());
}

// ---------------------------------------------------------------------------
// Token response parsing rules
// ---------------------------------------------------------------------------

#[test]
fn token_response_parsing_rules() {
    let base = 1_700_000_000u64;
    let good = json!({
        "access_token": "abc",
        "token_type": "bearer",
        "expires_in": 60,
        "refresh_token": "r-1",
        "scope": "read read write",
    });
    let grant = parse_token_response(good.to_string().as_bytes(), base).unwrap();
    assert_eq!(grant.access_token, "abc");
    assert_eq!(grant.expires_at, Some(base + 60));
    assert_eq!(grant.refresh_token.as_deref(), Some("r-1"));
    assert_eq!(
        grant.scopes,
        Some(vec!["read".to_owned(), "write".to_owned()])
    );

    let no_expiry = json!({"access_token": "abc", "token_type": "Bearer"});
    let grant = parse_token_response(no_expiry.to_string().as_bytes(), base).unwrap();
    assert_eq!(grant.expires_at, None);
    assert!(grant.refresh_token.is_none());
    assert!(grant.scopes.is_none());

    let string_expiry =
        json!({"access_token": "abc", "token_type": "Bearer", "expires_in": "3600"});
    assert_eq!(
        parse_token_response(string_expiry.to_string().as_bytes(), base)
            .unwrap()
            .expires_at,
        Some(base + 3600)
    );
    let float_expiry = json!({"access_token": "abc", "token_type": "Bearer", "expires_in": 3600.0});
    assert_eq!(
        parse_token_response(float_expiry.to_string().as_bytes(), base)
            .unwrap()
            .expires_at,
        Some(base + 3600)
    );

    let cases: Vec<(serde_json::Value, &str)> = vec![
        (json!({"token_type": "Bearer"}), "access token"),
        (
            json!({"access_token": "a b", "token_type": "Bearer"}),
            "access token",
        ),
        (json!({"access_token": "abc"}), "token type"),
        (
            json!({"access_token": "abc", "token_type": "MAC"}),
            "Bearer",
        ),
        (
            json!({"access_token": "abc", "token_type": "Bearer", "expires_in": "soon"}),
            "lifetime",
        ),
        (
            json!({"access_token": "abc", "token_type": "Bearer", "expires_in": 36.5}),
            "lifetime",
        ),
        (
            json!({"access_token": "abc", "token_type": "Bearer", "expires_in": "+60"}),
            "lifetime",
        ),
        (
            json!({"access_token": "abc", "token_type": "Bearer", "expires_in": -5}),
            "lifetime",
        ),
        (
            json!({"access_token": "abc", "token_type": "Bearer", "expires_in": MAX_TOKEN_LIFETIME + 1}),
            "lifetime",
        ),
        (
            json!({"access_token": "abc", "token_type": "Bearer", "refresh_token": "bad token"}),
            "refresh token",
        ),
        (
            json!({"access_token": "abc", "token_type": "Bearer", "scope": 7}),
            "scope",
        ),
    ];
    for (body, needle) in cases {
        let failure = parse_token_response(body.to_string().as_bytes(), base).unwrap_err();
        let message = match failure {
            TokenFailure::Rejected(_) => panic!("unexpected rejection for {body}"),
            TokenFailure::Invalid(message) => message,
        };
        assert!(
            message.contains(needle),
            "{message} does not contain {needle}"
        );
    }

    let rejected = parse_token_response(
        br#"{"error":"invalid_grant","error_description":"canary"}"#,
        base,
    )
    .unwrap_err();
    match rejected {
        TokenFailure::Rejected(Some(code)) => assert_eq!(code, "invalid_grant"),
        _ => panic!("expected rejected error code"),
    }
    let bad_code = parse_token_response(br#"{"error":"bad code"}"#, base).unwrap_err();
    match bad_code {
        TokenFailure::Rejected(Some(code)) => assert_eq!(code, "unknown_error"),
        _ => panic!("expected sanitized error code"),
    }
    assert!(parse_token_response(b"not json", base).is_err());
    assert!(parse_token_response(b"[]", base).is_err());
}

#[test]
fn authorization_url_preserves_endpoint_query() {
    let base = Url::parse("https://auth.example.com/authorize?tenant=a%2Fb").unwrap();
    let url = build_authorization_url(
        &base,
        "client-1",
        "http://127.0.0.1:1234/callback",
        "state-1",
        "challenge-1",
        "https://mcp.example.com/mcp",
        "read write",
    )
    .unwrap();
    let parsed = Url::parse(&url).unwrap();
    let params: HashMap<String, String> = parsed
        .query_pairs()
        .map(|(key, value)| (key.into_owned(), value.into_owned()))
        .collect();
    assert_eq!(params.get("tenant").map(String::as_str), Some("a/b"));
    assert_eq!(
        params.get("response_type").map(String::as_str),
        Some("code")
    );
    assert_eq!(
        params.get("code_challenge_method").map(String::as_str),
        Some("S256")
    );
    assert_eq!(
        params.get("resource").map(String::as_str),
        Some("https://mcp.example.com/mcp")
    );
    assert_eq!(
        params.get("client_id").map(String::as_str),
        Some("client-1")
    );
    assert_eq!(params.get("state").map(String::as_str), Some("state-1"));
    assert_eq!(params.get("scope").map(String::as_str), Some("read write"));
}

// ---------------------------------------------------------------------------
// Probe, challenge, scope and discovery helper
// ---------------------------------------------------------------------------

#[test]
fn login_reports_public_server_without_starting_a_browser_flow() {
    let mock = Mock::start(|scenario| scenario.probe_mode = ProbeMode::Public);
    let mut presented = false;
    let error = login_with(&mock, None, Duration::from_secs(5), |_prompt| {
        presented = true;
        Ok(())
    })
    .unwrap_err();
    assert_eq!(error, "MCP server did not request authentication");
    assert!(!presented);
    assert!(mock.requests_to("/token").is_empty());
    assert!(
        mock.requests_to("/.well-known/oauth-protected-resource/mcp")
            .is_empty()
    );
}

#[test]
fn login_uses_challenge_resource_metadata_and_scope() {
    let mock = Mock::start(|scenario| {
        let base = scenario.base.clone();
        scenario.probe_mode = ProbeMode::Unauthorized(Some(format!(
            "Bearer resource_metadata=\"{base}/custom-prm\", scope=\"read write\""
        )));
        scenario.custom_metadata_path = Some("/custom-prm".to_owned());
        scenario.metadata_scopes = vec!["offline_access".to_owned()];
    });
    let (result, seen) = login_capturing(&mock, None);
    let session = result.expect("login through the challenge should succeed");
    assert_eq!(session.access_token, "access-1");

    // The challenge metadata URL was fetched first; well-known PRM was not.
    assert_eq!(mock.requests_to("/custom-prm").len(), 1);
    assert!(
        mock.requests_to("/.well-known/oauth-protected-resource/mcp")
            .is_empty()
    );

    // Scope comes from the challenge; offline_access is added because the
    // authorization server advertises it.
    let url = &seen[0];
    assert_eq!(
        query_param(url, "scope").as_deref(),
        Some("read write offline_access")
    );
    assert_eq!(session.scopes, vec!["read"]);
}

#[test]
fn granted_scope_comparison_is_a_token_set() {
    let mock = Mock::start(|scenario| {
        scenario.prm_scopes = vec!["read".to_owned(), "write".to_owned()];
        scenario.token_mode = TokenMode::Scope("write read read".to_owned());
    });
    let session = login_auto(&mock, None).expect("reordered and duplicate grants are the same set");
    assert_eq!(session.scopes, vec!["write".to_owned(), "read".to_owned()]);
    let url = mock.requests_to("/authorize");
    assert_eq!(url.len(), 1);
    assert_eq!(
        url[0].query_params().get("scope").map(String::as_str),
        Some("read write")
    );
}

#[test]
fn login_accepts_and_records_extra_granted_scopes() {
    let mock = Mock::start(|scenario| {
        scenario.prm_scopes = vec!["read".to_owned(), "write".to_owned()];
        scenario.token_mode = TokenMode::Scope("read write read admin".to_owned());
    });
    let session = login_auto(&mock, None).expect("extra granted scopes should be accepted");
    assert_eq!(session.scopes, vec!["read", "write", "admin"]);
}

#[test]
fn login_without_requested_scope_omits_the_scope_parameter() {
    let mock = Mock::start(|scenario| {
        scenario.prm_scopes = Vec::new();
        scenario.metadata_scopes = vec!["offline_access".to_owned()];
        scenario.token_mode = TokenMode::MissingType;
    });
    let seen = Arc::new(Mutex::new(Vec::new()));
    let sink = seen.clone();
    let _error = login_with(
        &mock,
        None,
        Duration::from_secs(5),
        move |prompt: &LoginPrompt| {
            sink.lock().unwrap().push(prompt.url.clone());
            let url = prompt.url.clone();
            thread::spawn(move || {
                let _ = drive_browser(&url);
            });
            Ok(())
        },
    )
    .unwrap_err();
    let urls = seen.lock().unwrap().clone();
    assert!(!urls.is_empty());
    assert!(query_param(&urls[0], "scope").is_none());
}

#[test]
fn login_rejects_issuer_parameter_omission_when_advertised_supported() {
    let mock = Mock::start(|scenario| scenario.metadata_iss_supported = true);
    let error = login_with_callback(&mock, |url| {
        let redirect = query_param(url, "redirect_uri").unwrap();
        let state = query_param(url, "state").unwrap();
        format!("{redirect}?code=test-code-1&state={state}")
    })
    .unwrap_err();
    assert_eq!(error, "callback omitted the issuer parameter");
    assert_eq!(mock.requests_to("/token").len(), 0);
}

#[test]
fn login_accepts_matching_issuer_parameter_when_advertised_supported() {
    let mock = Mock::start(|scenario| scenario.metadata_iss_supported = true);
    let session = login_auto(&mock, None).expect("matching iss parameter should succeed");
    assert_eq!(session.access_token, "access-1");
}

#[test]
fn login_rejects_authorization_server_without_public_client_support() {
    let mock = Mock::start(|scenario| {
        scenario.metadata_auth_methods = Some(vec!["client_secret_basic".to_owned()])
    });
    let error = login_auto(&mock, None).unwrap_err();
    assert!(error.contains("public clients"), "{error}");
    assert!(mock.requests_to("/register").is_empty());
}

// ---------------------------------------------------------------------------
// Normalized resource indicator and hardened probe
// ---------------------------------------------------------------------------

#[test]
fn resource_indicator_is_normalized_without_default_port() {
    use crate::mcp::store::Endpoint;

    let endpoint = Endpoint::parse("https://Docs.Example.org/mcp").unwrap();
    assert_eq!(resource_of(&endpoint), "https://docs.example.org/mcp");
    let root = Endpoint::parse("https://docs.example.org").unwrap();
    assert_eq!(resource_of(&root), "https://docs.example.org");
    let explicit = Endpoint::parse("https://docs.example.org:443/mcp").unwrap();
    assert_eq!(resource_of(&explicit), "https://docs.example.org/mcp");
    let custom = Endpoint::parse("https://docs.example.org:8443/mcp").unwrap();
    assert_eq!(resource_of(&custom), "https://docs.example.org:8443/mcp");
    let v6 = Endpoint::parse("https://[::1]:8443/x").unwrap();
    assert_eq!(resource_of(&v6), "https://[::1]:8443/x");

    // The authorization URL and the normalization agree.
    let authorize = Url::parse("https://docs.example.org/authorize").unwrap();
    let url = build_authorization_url(
        &authorize,
        "client-1",
        "http://127.0.0.1:1234/callback",
        "state-1",
        "challenge-1",
        &resource_of(&endpoint),
        "",
    )
    .unwrap();
    assert_eq!(
        query_param(&url, "resource").as_deref(),
        Some("https://docs.example.org/mcp")
    );
    assert!(!url.contains("%3A443"));
}

#[test]
fn stored_session_with_explicit_default_port_is_still_accepted() {
    let mock = Mock::start(|_| {});
    let mut session = successful_session(&mock);
    session.resource = "https://docs.example.org:443/mcp".to_owned();
    session.issuer = "https://docs.example.org".to_owned();
    session.token_endpoint = "https://docs.example.org/token".to_owned();
    session.revocation_endpoint = None;
    session.registration = None;
    assert!(validate(&session, "https://docs.example.org/mcp").is_ok());
    assert!(validate(&session, "https://docs.example.org/mcp").is_ok());
    assert!(validate(&session, "https://docs.example.org/other").is_err());
}

#[test]
fn mock_ab_flows_use_the_normalized_resource() {
    let mock = Mock::start(|_| {});
    let session = successful_session(&mock);
    // Loopback mocks use an explicit non-default port, which is preserved.
    assert_eq!(session.resource, format!("{}/mcp", mock.base));
    for request in mock.requests_to("/token") {
        assert_eq!(
            request.form().get("resource").map(String::as_str),
            Some(session.resource.as_str())
        );
    }
    let refreshed = refresh(&session).expect("refresh should succeed");
    assert_eq!(refreshed.resource, session.resource);
    let token_requests = mock.requests_to("/token");
    assert_eq!(
        token_requests[1].form().get("resource").map(String::as_str),
        Some(session.resource.as_str())
    );
}

#[test]
fn probe_jsonrpc_error_still_runs_metadata_discovery() {
    let mock = Mock::start(|scenario| scenario.probe_mode = ProbeMode::JsonRpcError);
    let session = login_auto(&mock, None).expect("legacy JSON-RPC error must not be anonymous");
    assert_eq!(session.access_token, "access-1");
    assert_eq!(
        mock.requests_to("/.well-known/oauth-protected-resource/mcp")
            .len(),
        1
    );
}

#[test]
fn probe_transport_failure_is_reported_instead_of_missing_metadata() {
    // Reserve a loopback port and close it so every request is refused.
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    let url = format!("http://127.0.0.1:{port}/mcp");
    let cancel = AtomicBool::new(false);
    let mut on_event = |_event: LoginEvent| Ok(());
    let options = LoginOptions {
        // Allow Windows TCP to finish retrying refused connections during discovery.
        login_timeout: Duration::from_secs(15),
        open_browser: false,
        ..LoginOptions::default()
    };
    let error = login_inner(&url, options, &mut on_event, &cancel, register::register).unwrap_err();
    assert!(!error.contains("metadata unavailable"), "{error}");
    assert!(error.contains("connect"), "{error}");
    assert!(!error.contains("authentication"), "{error}");
}

#[test]
fn login_prompt_carries_resource_issuer_scopes_and_url() {
    let mock = Mock::start(|_| {});
    let seen = Arc::new(Mutex::new(Vec::new()));
    let sink = seen.clone();
    let result = login_with(
        &mock,
        None,
        Duration::from_secs(10),
        move |prompt: &LoginPrompt| {
            sink.lock().unwrap().push((
                prompt.resource.clone(),
                prompt.issuer.clone(),
                prompt.scopes.clone(),
                prompt.url.clone(),
            ));
            let url = prompt.url.clone();
            thread::spawn(move || {
                let _ = drive_browser(&url);
            });
            Ok(())
        },
    );
    assert!(result.is_ok());
    let prompts = seen.lock().unwrap();
    assert_eq!(prompts.len(), 1);
    let (resource, issuer, scopes, url) = &prompts[0];
    assert_eq!(resource, &mock.endpoint());
    assert_eq!(issuer, &mock.base);
    assert_eq!(scopes, &vec!["read".to_owned()]);
    assert!(url.starts_with(&format!("{}/authorize?", mock.base)));
    let debug = format!(
        "{:?}",
        LoginPrompt {
            resource: resource.clone(),
            issuer: issuer.clone(),
            scopes: scopes.clone(),
            url: url.clone(),
        }
    );
    assert!(!debug.contains("code_challenge"), "{debug}");
    assert!(debug.contains("<redacted>"));
}

#[test]
fn presenter_failure_aborts_login_before_the_browser() {
    let mock = Mock::start(|_| {});
    let error = login_with(
        &mock,
        None,
        Duration::from_secs(10),
        |_prompt: &LoginPrompt| Err("could not show the sign-in prompt".to_owned()),
    )
    .unwrap_err();
    assert_eq!(error, "could not show the sign-in prompt");
    assert_eq!(mock.requests_to("/token").len(), 0);
}

#[test]
fn probe_sends_accept_and_protocol_headers_and_parses_multiple_challenges() {
    let mock = Mock::start(|scenario| {
        let base = scenario.base.clone();
        scenario.probe_mode = ProbeMode::UnauthorizedHeaders(vec![
            r#"Basic realm="use Bearer token""#.to_owned(),
            format!(r#"Bearer resource_metadata="{base}/custom-prm?v=2", scope="custom""#),
        ]);
        scenario.custom_metadata_path = Some("/custom-prm".to_owned());
        scenario.token_mode = TokenMode::Scope("custom".to_owned());
    });
    let session = login_auto(&mock, None).expect("multi-header challenge should succeed");
    assert_eq!(session.scopes, vec!["custom"]);
    let probe = &mock.requests_to("/mcp")[0];
    assert_eq!(
        probe.header("accept"),
        Some("application/json, text/event-stream")
    );
    assert_eq!(
        probe.header("mcp-protocol-version"),
        Some(crate::mcp::protocol::MODERN_VERSION)
    );
    assert_eq!(mock.requests_to("/custom-prm").len(), 1);
}

#[test]
fn login_falls_back_to_origin_metadata_when_prm_is_absent() {
    let mock = Mock::start(|scenario| {
        scenario.prm_path_available = false;
        scenario.prm_root_available = false;
        scenario.token_mode = TokenMode::Scope("read".to_owned());
    });
    let session = login_auto(&mock, None).expect("PRM-less origin fallback should succeed");
    assert_eq!(session.access_token, "access-scoped");
    assert_eq!(
        mock.requests_to("/.well-known/oauth-authorization-server")
            .len(),
        1
    );
}

#[test]
fn login_accepts_json_null_optional_metadata_fields_and_root_resource_prefix() {
    let mock = Mock::start(|scenario| {
        scenario.prm_resource = Some(scenario.base.clone());
        scenario.prm_null_scopes = true;
        scenario.metadata_null_optionals = true;
        scenario.token_mode = TokenMode::Scope("read".to_owned());
    });
    let session = login_auto(&mock, Some("pre-reg")).expect("null optionals should be ignored");
    assert_eq!(session.client_id, "pre-reg");
}

#[test]
fn login_supports_manual_callback_and_rejects_mismatched_manual_state() {
    let mock = Mock::start(|_| {});
    let (tx, rx) = std::sync::mpsc::channel();
    let cancel = AtomicBool::new(false);
    let events = Arc::new(Mutex::new(Vec::new()));
    let sink = events.clone();
    let options = LoginOptions {
        login_timeout: Duration::from_secs(5),
        open_browser: false,
        manual_callback: Some(rx),
        ..LoginOptions::default()
    };
    let mut on_event = move |event: LoginEvent| {
        match &event {
            LoginEvent::Prompt(prompt) => {
                sink.lock().unwrap().push("prompt");
                let url = prompt.url.clone();
                let tx = tx.clone();
                thread::spawn(move || {
                    let resp = browser_client().get(&url).send().unwrap();
                    let loc = resp.headers().get("location").unwrap().to_str().unwrap();
                    let _ = tx.send(loc.to_owned());
                });
            }
            LoginEvent::Browser { attempted, opened } => {
                assert!(!attempted);
                assert!(!opened);
                sink.lock().unwrap().push("browser");
            }
        }
        Ok(())
    };
    let session = login_with_options(&mock.endpoint(), options, &mut on_event, &cancel)
        .expect("manual callback should complete login");
    assert_eq!(session.access_token, "access-1");
    assert_eq!(*events.lock().unwrap(), vec!["prompt", "browser"]);

    // Bad manual state fails cleanly without hitting /token.
    let (tx, rx) = std::sync::mpsc::channel();
    let options = LoginOptions {
        login_timeout: Duration::from_secs(5),
        open_browser: false,
        manual_callback: Some(rx),
        ..LoginOptions::default()
    };
    let mut on_event = move |event: LoginEvent| {
        if let LoginEvent::Prompt(prompt) = event {
            let redirect = query_param(&prompt.url, "redirect_uri").unwrap();
            let _ = tx.send(format!("{redirect}?code=abc&state=wrong"));
        }
        Ok(())
    };
    let err = login_with_options(&mock.endpoint(), options, &mut on_event, &cancel).unwrap_err();
    assert_eq!(err, "callback state mismatch");
}

#[test]
fn login_supports_fixed_callback_port_and_merges_scopes() {
    let probe_listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let port = probe_listener.local_addr().unwrap().port();
    drop(probe_listener);

    let mock = Mock::start(|scenario| {
        scenario.probe_mode =
            ProbeMode::Unauthorized(Some(r#"Bearer scope="read tools""#.to_owned()));
        scenario.token_mode = TokenMode::Scope("custom read tools".to_owned());
    });
    let cancel = AtomicBool::new(false);
    let options = LoginOptions {
        scopes: vec!["custom".to_owned(), "read".to_owned()],
        callback_port: Some(port),
        login_timeout: Duration::from_secs(5),
        open_browser: false,
        ..LoginOptions::default()
    };
    let mut on_event = |event: LoginEvent| {
        if let LoginEvent::Prompt(prompt) = event {
            let url = prompt.url.clone();
            assert_eq!(
                query_param(&url, "redirect_uri").as_deref(),
                Some(format!("http://127.0.0.1:{port}/callback").as_str())
            );
            assert_eq!(
                query_param(&url, "scope").as_deref(),
                Some("custom read tools")
            );
            thread::spawn(move || {
                let _ = drive_browser(&url);
            });
        }
        Ok(())
    };
    let session = login_with_options(&mock.endpoint(), options, &mut on_event, &cancel).unwrap();
    assert_eq!(
        session.redirect_uri.as_deref(),
        Some(format!("http://127.0.0.1:{port}/callback").as_str())
    );
}

#[test]
fn login_and_refresh_support_client_secret_basic_and_post() {
    for (methods, expected_method) in [
        (vec!["client_secret_basic"], "client_secret_basic"),
        (vec!["client_secret_post"], "client_secret_post"),
    ] {
        let mock = Mock::start(|scenario| {
            scenario.metadata_auth_methods =
                Some(methods.iter().map(|s| (*s).to_owned()).collect());
        });
        let cancel = AtomicBool::new(false);
        let options = LoginOptions {
            client_id: Some("cid:1".to_owned()),
            client_secret: Some("csec-canary".to_owned()),
            login_timeout: Duration::from_secs(5),
            open_browser: false,
            ..LoginOptions::default()
        };
        let mut on_event = |event: LoginEvent| {
            if let LoginEvent::Prompt(prompt) = event {
                let url = prompt.url.clone();
                thread::spawn(move || {
                    let _ = drive_browser(&url);
                });
            }
            Ok(())
        };
        let session =
            login_with_options(&mock.endpoint(), options, &mut on_event, &cancel).unwrap();
        assert_eq!(session.auth_method.as_deref(), Some(expected_method));
        let serialized = serde_json::to_string(&session).unwrap();
        assert!(!serialized.contains("csec-canary"));
        let req = &mock.requests_to("/token")[0];
        if expected_method == "client_secret_basic" {
            assert!(
                req.header("authorization")
                    .is_some_and(|h| h.starts_with("Basic "))
            );
            assert!(!req.form().contains_key("client_secret"));
        } else {
            assert_eq!(
                req.form().get("client_secret").map(String::as_str),
                Some("csec-canary")
            );
        }
        let refreshed =
            refresh_classified(&session, Some("csec-canary"), &cancel).expect("refresh");
        assert_eq!(refreshed.access_token, "access-2");
        assert!(revoke_with_secret(&refreshed, Some("csec-canary"), &cancel).is_ok());
    }
}

#[test]
fn refresh_classified_separates_terminal_and_transient_errors() {
    let mock = Mock::start(|_| {});
    let session = successful_session(&mock);
    let cancel = AtomicBool::new(false);
    for code in [
        "invalid_grant",
        "invalid_client",
        "unauthorized_client",
        "invalid_refresh_token",
    ] {
        mock.set(|s| s.refresh_mode = TokenMode::Error(code.to_owned()));
        let err = refresh_classified(&session, None, &cancel).unwrap_err();
        assert!(
            matches!(err, RefreshError::Terminal(_)),
            "{code} should be terminal: {err:?}"
        );
    }
    for (status, body) in [
        (429, r#"{"error":"invalid_grant"}"#),
        (500, r#"{"error":"server_error"}"#),
        (503, "unavailable"),
        (400, r#"{"error":"temporarily_unavailable"}"#),
    ] {
        mock.set(|s| s.refresh_mode = TokenMode::Status(status, body.to_owned()));
        let err = refresh_classified(&session, None, &cancel).unwrap_err();
        assert!(
            matches!(err, RefreshError::Transient(_)),
            "{status} {body} should be transient: {err:?}"
        );
    }
    let cancelled = AtomicBool::new(true);
    let err = refresh_classified(&session, None, &cancelled).unwrap_err();
    assert!(matches!(err, RefreshError::Transient(_)));
}

#[test]
fn login_omits_refresh_token_grant_in_dcr_when_unsupported() {
    let mock = Mock::start(|scenario| {
        scenario.metadata_grant_types = Some(vec!["authorization_code".to_owned()]);
        scenario.allow_no_refresh_register = true;
    });
    let _ = login_auto(&mock, None).unwrap();
    let reg_req = &mock.requests_to("/register")[0];
    let body: serde_json::Value = serde_json::from_slice(&reg_req.body).unwrap();
    assert_eq!(body["grant_types"], json!(["authorization_code"]));
}

#[test]
fn callback_tolerates_non_utf8_cookie_header_and_returns_neutral_html() {
    let mock = Mock::start(|_| {});
    let html_body = Arc::new(Mutex::new(String::new()));
    let captured = html_body.clone();
    let session = login_with(&mock, None, Duration::from_secs(5), move |prompt| {
        let url = prompt.url.clone();
        let captured = captured.clone();
        thread::spawn(move || {
            let resp = browser_client().get(&url).send().unwrap();
            let loc = resp
                .headers()
                .get("location")
                .unwrap()
                .to_str()
                .unwrap()
                .to_owned();
            let parsed = reqwest::Url::parse(&loc).unwrap();
            let addr = format!("127.0.0.1:{}", parsed.port().unwrap());
            let mut stream = TcpStream::connect(addr).unwrap();
            let mut raw = format!(
                "GET {}?{} HTTP/1.1\r\nHost: 127.0.0.1\r\nCookie: raw=",
                parsed.path(),
                parsed.query().unwrap()
            )
            .into_bytes();
            raw.extend_from_slice(&[0xff, 0xfe]);
            raw.extend_from_slice(b"\r\nConnection: close\r\n\r\n");
            stream.write_all(&raw).unwrap();
            stream.flush().unwrap();
            let mut reply = String::new();
            let _ = stream.read_to_string(&mut reply);
            *captured.lock().unwrap() = reply;
        });
        Ok(())
    })
    .expect("non-UTF-8 cookie header should be tolerated");
    assert_eq!(session.access_token, "access-1");
    let reply = html_body.lock().unwrap().clone();
    assert!(reply.contains("200 OK"), "{reply}");
    assert!(
        reply.contains("Callback received. You can close this tab and return to Nexi Agent."),
        "{reply}"
    );
    assert!(!reply.contains("Sign-in complete"), "{reply}");
}
