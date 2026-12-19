//! Protected-resource and authorization-server metadata discovery.
//!
//! Follows the MCP authorization profile:
//!
//! 1. One unauthenticated read-only probe of the MCP endpoint captures a 401
//!    `WWW-Authenticate` Bearer challenge (`resource_metadata`, `scope`). A
//!    2xx answer means the server is public and no sign-in is needed.
//! 2. OAuth Protected Resource Metadata (RFC 9728): the challenge's
//!    `resource_metadata` URL, then the path-inserted well-known URL, then the
//!    root well-known URL. The first successful document is final; the
//!    `resource` must match the configured endpoint.
//! 3. Authorization server metadata (RFC 8414, with OpenID Connect discovery
//!    fallbacks): the first successful document is final; its `issuer` must be
//!    byte-identical to the issuer used, both endpoints are required, PKCE
//!    S256 must be advertised and public clients must be allowed.
//!
//! Discovery is bounded: at most four metadata fetches, five seconds per
//! fetch and one overall discovery deadline.

use super::crypto::header_safe;
use super::http::{self, MAX_BODY_BYTES};
use super::urls;
use crate::mcp::protocol::MODERN_VERSION;
use crate::mcp::store::{Endpoint, Scheme};
use reqwest::Url;
use reqwest::header::{ACCEPT, HeaderMap, HeaderName, HeaderValue};
use serde_json::Value;
use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// Maximum metadata GETs per discovery (protected resource + AS metadata).
pub(crate) const MAX_DISCOVERY_FETCHES: usize = 8;
/// Per-fetch deadline for metadata requests.
const FETCH_DEADLINE: Duration = Duration::from_secs(5);

/// Minimal modern `server/discover` probe body. Read-only; never `tools/call`.
const DISCOVER_BODY: &str = concat!(
    r#"{"jsonrpc":"2.0","id":1,"method":"server/discover","params":{"_meta":{"#,
    r#""io.modelcontextprotocol/protocolVersion":"2026-07-28","#,
    r#""io.modelcontextprotocol/clientCapabilities":{},"#,
    r#""io.modelcontextprotocol/clientInfo":{"name":"nexi","version":""#,
    env!("CARGO_PKG_VERSION"),
    r#""}}}}"#
);

/// Parsed `WWW-Authenticate: Bearer` challenge details.
#[derive(Clone, Default)]
pub(crate) struct Challenge {
    /// `resource_metadata` URL from the challenge, when present and safe.
    pub resource_metadata: Option<Url>,
    /// `scope` from the challenge, when present.
    pub scope: Option<Vec<String>>,
}

/// Outcome of the unauthenticated endpoint probe.
pub(crate) enum Probe {
    /// The MCP endpoint answered with a JSON-RPC result without authentication.
    Public,
    /// The endpoint asked for (or did not refuse) authentication.
    Challenge(Challenge),
    /// The probe itself failed at the transport layer; metadata discovery still
    /// proceeds, and this error is reported if nothing else succeeds.
    Unavailable(String),
}

/// Protected resource metadata (RFC 9728) fields this client uses.
#[derive(Debug)]
pub(crate) struct ResourceMetadata {
    pub authorization_servers: Vec<String>,
    pub scopes_supported: Vec<String>,
}

/// Authorization server metadata (RFC 8414) fields this client uses.
#[derive(Debug)]
pub(crate) struct ServerMetadata {
    pub issuer: String,
    pub authorization_endpoint: Url,
    pub token_endpoint: Url,
    pub registration_endpoint: Option<Url>,
    pub revocation_endpoint: Option<Url>,
    pub token_endpoint_auth_methods: Option<Vec<String>>,
    pub grant_types_supported: Option<Vec<String>>,
    pub scopes_supported: Vec<String>,
    pub iss_parameter_supported: bool,
}

impl ServerMetadata {
    /// Pick the token-endpoint client authentication method compatible with
    /// this server's metadata and whether a `client_secret` was provided.
    pub(crate) fn select_auth_method(&self, has_secret: bool) -> Result<&'static str, String> {
        match (has_secret, self.token_endpoint_auth_methods.as_deref()) {
            (true, None) => Ok("client_secret_basic"),
            (true, Some(list)) => {
                if list.iter().any(|method| method == "client_secret_basic") {
                    Ok("client_secret_basic")
                } else if list.iter().any(|method| method == "client_secret_post") {
                    Ok("client_secret_post")
                } else {
                    Err("authorization server metadata does not support client secret authentication"
                        .into())
                }
            }
            (false, None) => Ok("none"),
            (false, Some(list)) => {
                if list.iter().any(|method| method == "none") {
                    Ok("none")
                } else {
                    Err("authorization server metadata does not allow public clients".into())
                }
            }
        }
    }

    /// True when the server advertises `refresh_token` or omits `grant_types_supported`.
    pub(crate) fn supports_refresh_token(&self) -> bool {
        self.grant_types_supported
            .as_ref()
            .is_none_or(|list| list.iter().any(|grant| grant == "refresh_token"))
    }
}

/// Protected-resource metadata failure classification.
#[derive(Debug)]
pub(crate) enum DiscoveryError {
    /// No candidate returned a document (404, non-2xx, or transport error);
    /// callers may fall back to origin authorization-server discovery.
    Unavailable(String),
    /// A document was received and failed validation (or discovery was
    /// cancelled / timed out); callers must not fall back.
    Invalid(String),
}

/// Bounded discovery fetch budget.
pub(crate) struct Budget {
    remaining: usize,
    deadline: Instant,
    last_transport_error: Option<String>,
}

impl Budget {
    pub(crate) fn new(deadline: Instant) -> Self {
        Self {
            remaining: MAX_DISCOVERY_FETCHES,
            deadline,
            last_transport_error: None,
        }
    }

    fn get(&mut self, url: &Url, cancel: &AtomicBool) -> Result<Option<http::Response>, String> {
        if cancelled(cancel) {
            return Err("login cancelled".into());
        }
        if self.remaining == 0 {
            return Ok(None);
        }
        let now = Instant::now();
        if now >= self.deadline {
            return Err("discovery timed out".into());
        }
        self.remaining -= 1;
        let fetch_deadline = self.deadline.min(now + FETCH_DEADLINE);
        match http::get(url, fetch_deadline, cancel) {
            Ok(response) => Ok(Some(response)),
            Err(error) if error == "operation cancelled" => Err("login cancelled".into()),
            Err(error) => {
                self.last_transport_error = Some(error);
                Ok(None)
            }
        }
    }

    /// Error to report when no candidate produced a usable document: a
    /// transport/TLS/address failure is more informative than "unavailable".
    fn failure(&mut self, fallback: String) -> String {
        self.last_transport_error.take().unwrap_or(fallback)
    }
}

fn cancelled(cancel: &AtomicBool) -> bool {
    cancel.load(Ordering::Acquire)
}

/// Probe the MCP endpoint once without credentials.
///
/// Only a 2xx answer whose body is a valid JSON-RPC *result* proves the server
/// is anonymous. A 2xx with a JSON-RPC error or an unparseable body is "no
/// information" and falls through to metadata discovery, as does a 401/403
/// challenge or any other status. A transport failure is reported separately
/// so it can never be mistaken for an anonymous server.
pub(crate) fn probe(
    resource: &Url,
    deadline: Instant,
    cancel: &AtomicBool,
) -> Result<Probe, String> {
    if cancelled(cancel) {
        return Err("login cancelled".into());
    }
    let fetch_deadline = deadline.min(Instant::now() + FETCH_DEADLINE);
    let mut headers = HeaderMap::new();
    let _ = headers.insert(
        ACCEPT,
        HeaderValue::from_static("application/json, text/event-stream"),
    );
    let _ = headers.insert(
        HeaderName::from_static("mcp-protocol-version"),
        HeaderValue::from_static(MODERN_VERSION),
    );
    let response = match http::post_json_with_headers(
        resource,
        DISCOVER_BODY,
        headers,
        fetch_deadline,
        cancel,
    ) {
        Ok(response) => response,
        Err(error) if error == "operation cancelled" => return Err("login cancelled".into()),
        Err(error) => return Ok(Probe::Unavailable(error)),
    };
    if response.is_success() {
        if is_jsonrpc_result(&response.body) {
            return Ok(Probe::Public);
        }
        return Ok(Probe::Challenge(Challenge::default()));
    }
    if response.status == 401 || response.status == 403 {
        let all = response.headers("www-authenticate");
        return Ok(Probe::Challenge(parse_bearer_challenges(
            &all,
            Some(resource),
        )));
    }
    Ok(Probe::Challenge(Challenge::default()))
}

/// True when `body` is a JSON-RPC 2.0 result envelope (no `error` member).
fn is_jsonrpc_result(body: &[u8]) -> bool {
    let Ok(value) = serde_json::from_slice::<Value>(body) else {
        return false;
    };
    let Some(object) = value.as_object() else {
        return false;
    };
    object.get("jsonrpc").and_then(Value::as_str) == Some("2.0")
        && object.get("error").is_none()
        && object.get("result").is_some()
}

/// Parse all `WWW-Authenticate` header values for a Bearer challenge.
pub(crate) fn parse_bearer_challenges(headers: &[&str], resource: Option<&Url>) -> Challenge {
    let mut merged = Challenge::default();
    for header in headers {
        let parsed = parse_bearer_challenge_for(header, resource);
        if merged.resource_metadata.is_none() {
            merged.resource_metadata = parsed.resource_metadata;
        }
        if merged.scope.is_none() {
            merged.scope = parsed.scope;
        }
        if merged.resource_metadata.is_some() && merged.scope.is_some() {
            break;
        }
    }
    merged
}

#[cfg(test)]
fn parse_bearer_challenge(header: &str) -> Challenge {
    parse_bearer_challenge_for(header, None)
}

fn parse_bearer_challenge_for(header: &str, resource: Option<&Url>) -> Challenge {
    let mut challenge = Challenge::default();
    let lower = header.to_ascii_lowercase();
    let Some(start) = find_scheme(&lower, "bearer") else {
        return challenge;
    };
    let mut rest = &header[start + "bearer".len()..];
    loop {
        rest = rest.trim_start_matches([' ', '\t', ',']);
        if rest.is_empty() {
            break;
        }
        let key_end = rest.find(['=', ' ', '\t', ',']).unwrap_or(rest.len());
        let key = &rest[..key_end];
        let after = rest[key_end..].trim_start_matches([' ', '\t']);
        if !after.starts_with('=') {
            // A different authentication scheme starts here; stop.
            break;
        }
        let after = after[1..].trim_start_matches([' ', '\t']);
        let (value, remainder): (String, &str) = if let Some(stripped) = after.strip_prefix('"') {
            let mut out = String::new();
            let mut chars = stripped.char_indices();
            let mut close = None;
            while let Some((index, ch)) = chars.next() {
                match ch {
                    '\\' => {
                        if let Some((_, escaped)) = chars.next() {
                            out.push(escaped);
                        }
                    }
                    '"' => {
                        close = Some(index);
                        break;
                    }
                    other => out.push(other),
                }
            }
            match close {
                Some(index) => (out, &stripped[index + 1..]),
                None => (out, ""),
            }
        } else {
            let end = after.find(',').unwrap_or(after.len());
            (after[..end].trim_end().to_owned(), &after[end..])
        };
        match key.to_ascii_lowercase().as_str() {
            "resource_metadata" => {
                if let Ok(url) = urls::endpoint_url(&value) {
                    let scheme_ok = url.scheme() == "https"
                        || resource.is_none_or(|res| res.scheme() == "http");
                    let query_ok = url.query().is_none()
                        || resource.is_none_or(|res| urls::same_origin(&url, res));
                    if scheme_ok && query_ok {
                        challenge.resource_metadata = Some(url);
                    }
                }
            }
            "scope" => {
                let scopes = parse_scope_list(&value);
                if !scopes.is_empty() {
                    challenge.scope = Some(scopes);
                }
            }
            _ => {}
        }
        rest = remainder;
    }
    challenge
}

/// Find an auth scheme token at a token boundary in a lowercased header,
/// skipping quoted-string parameter values (RFC 9110 §5.6.4).
fn find_scheme(lower: &str, scheme: &str) -> Option<usize> {
    let bytes = lower.as_bytes();
    let scheme_bytes = scheme.as_bytes();
    let mut in_quotes = false;
    let mut escaped = false;
    let mut index = 0;
    while index < bytes.len() {
        if in_quotes {
            if escaped {
                escaped = false;
            } else if bytes[index] == b'\\' {
                escaped = true;
            } else if bytes[index] == b'"' {
                in_quotes = false;
            }
            index += 1;
            continue;
        }
        if bytes[index] == b'"' {
            in_quotes = true;
            index += 1;
            continue;
        }
        if index + scheme_bytes.len() <= bytes.len()
            && &bytes[index..index + scheme_bytes.len()] == scheme_bytes
        {
            let before_ok = index == 0
                || !(bytes[index - 1].is_ascii_alphanumeric()
                    || bytes[index - 1] == b'_'
                    || bytes[index - 1] == b'-');
            let after = index + scheme_bytes.len();
            let after_ok = after >= bytes.len()
                || bytes[after] == b' '
                || bytes[after] == b'\t'
                || bytes[after] == b',';
            if before_ok && after_ok {
                return Some(index);
            }
        }
        index += 1;
    }
    None
}

fn parse_scope_list(text: &str) -> Vec<String> {
    let mut scopes = Vec::new();
    for token in text.split_whitespace() {
        if token.is_empty()
            || token.len() > 256
            || !token.bytes().all(|b| (0x21..=0x7e).contains(&b))
        {
            return Vec::new();
        }
        if !scopes.iter().any(|existing| existing == token) {
            if scopes.len() >= 64 {
                return Vec::new();
            }
            scopes.push(token.to_owned());
        }
    }
    scopes
}

fn dedup_urls(candidates: Vec<Url>) -> Vec<Url> {
    let mut seen: HashSet<String> = HashSet::with_capacity(candidates.len());
    candidates
        .into_iter()
        .filter(|url| seen.insert(url.as_str().to_owned()))
        .collect()
}

/// Fetch and validate protected-resource metadata for the configured endpoint.
pub(crate) fn resource_metadata(
    endpoint: &Endpoint,
    resource_url: &Url,
    challenge: &Challenge,
    budget: &mut Budget,
    cancel: &AtomicBool,
) -> Result<ResourceMetadata, DiscoveryError> {
    let mut candidates: Vec<Url> = Vec::new();
    if let Some(url) = &challenge.resource_metadata {
        candidates.push(url.clone());
    }
    if !endpoint.path.trim_end_matches('/').is_empty()
        && let Ok(url) = urls::resource_metadata_url(resource_url)
    {
        candidates.push(url);
    }
    if let Ok(url) = urls::resource_metadata_root(resource_url) {
        candidates.push(url);
    }
    let candidates = dedup_urls(candidates);
    let mut last_error = "protected resource metadata unavailable".to_string();
    for candidate in candidates {
        let Some(response) = budget
            .get(&candidate, cancel)
            .map_err(DiscoveryError::Invalid)?
        else {
            continue;
        };
        if response.status == 404 {
            continue;
        }
        if !response.is_success() {
            last_error = format!(
                "protected resource metadata request returned HTTP {}",
                response.status
            );
            continue;
        }
        return parse_resource_metadata(&response.body, endpoint).map_err(DiscoveryError::Invalid);
    }
    Err(DiscoveryError::Unavailable(budget.failure(last_error)))
}

fn parse_resource_metadata(body: &[u8], endpoint: &Endpoint) -> Result<ResourceMetadata, String> {
    if body.len() > MAX_BODY_BYTES {
        return Err("protected resource metadata was too large".into());
    }
    let value: Value = serde_json::from_slice(body)
        .map_err(|_| "protected resource metadata was not valid JSON".to_string())?;
    let object = value
        .as_object()
        .ok_or_else(|| "protected resource metadata was not a JSON object".to_string())?;
    let resource = object
        .get("resource")
        .and_then(Value::as_str)
        .ok_or_else(|| "protected resource metadata omitted the resource identifier".to_string())?;
    if !header_safe(resource, 2048) {
        return Err("protected resource metadata had an invalid resource identifier".into());
    }
    let expected = urls::resource_of(endpoint);
    if !urls::same_resource(resource, &expected) {
        return Err("protected resource metadata does not match the MCP server URL".into());
    }
    let servers = object
        .get("authorization_servers")
        .and_then(Value::as_array)
        .ok_or_else(|| "protected resource metadata omitted authorization servers".to_string())?;
    if servers.is_empty() || servers.len() > 16 {
        return Err("protected resource metadata had an invalid authorization server list".into());
    }
    let allow_loopback_http = endpoint.scheme == Scheme::Http && endpoint.loopback;
    let mut authorization_servers = Vec::with_capacity(servers.len());
    for server in servers {
        let text = server
            .as_str()
            .ok_or_else(|| "protected resource metadata had an invalid issuer entry".to_string())?;
        let parsed = issuer_url(text)
            .map_err(|_| "protected resource metadata had an invalid issuer entry".to_string())?;
        if parsed.scheme() == "http" && !allow_loopback_http {
            return Err("protected resource metadata had an invalid issuer entry".into());
        }
        authorization_servers.push(text.to_owned());
    }
    let mut scopes_supported = Vec::new();
    match object.get("scopes_supported") {
        None | Some(Value::Null) => {}
        Some(scopes) => {
            let list = scopes.as_array().ok_or_else(|| {
                "protected resource metadata had an invalid scope list".to_string()
            })?;
            if list.len() > 64 {
                return Err("protected resource metadata had too many scopes".into());
            }
            for scope in list {
                let text = scope.as_str().ok_or_else(|| {
                    "protected resource metadata had an invalid scope entry".to_string()
                })?;
                if !scope_token_ok(text) {
                    return Err("protected resource metadata had an invalid scope entry".into());
                }
                scopes_supported.push(text.to_owned());
            }
        }
    }
    Ok(ResourceMetadata {
        authorization_servers,
        scopes_supported,
    })
}

/// Validate an issuer identifier: absolute HTTPS (or explicit numeric loopback
/// HTTP), no userinfo, fragment or query.
pub(crate) fn issuer_url(text: &str) -> Result<Url, String> {
    let url = urls::endpoint_url(text)
        .map_err(|_| "authorization server issuer is not a valid URL".to_string())?;
    if url.query().is_some() {
        return Err("authorization server issuer must not contain a query".into());
    }
    Ok(url)
}

/// Fetch and validate authorization server metadata for `issuer`.
pub(crate) fn server_metadata(
    issuer: &str,
    allow_loopback_http: bool,
    budget: &mut Budget,
    cancel: &AtomicBool,
) -> Result<ServerMetadata, String> {
    let issuer_url = issuer_url(issuer)?;
    if issuer_url.scheme() == "http" && !allow_loopback_http {
        return Err("authorization server issuer must use https".into());
    }
    let has_path = !issuer_url.path().trim_end_matches('/').is_empty();
    let mut candidates: Vec<Url> = Vec::new();
    if let Ok(url) = urls::authorization_server_metadata_url(&issuer_url) {
        candidates.push(url);
    }
    if has_path {
        if let Ok(url) = urls::openid_configuration_inserted_url(&issuer_url) {
            candidates.push(url);
        }
        if let Ok(url) = urls::openid_configuration_url(&issuer_url) {
            candidates.push(url);
        }
    } else if let Ok(url) = urls::openid_configuration_url(&issuer_url) {
        candidates.push(url);
    }
    let candidates = dedup_urls(candidates);
    let mut last_error = "authorization server metadata unavailable".to_string();
    for candidate in candidates {
        let Some(response) = budget.get(&candidate, cancel)? else {
            continue;
        };
        if response.status == 404 {
            continue;
        }
        if !response.is_success() {
            last_error = format!(
                "authorization server metadata request returned HTTP {}",
                response.status
            );
            continue;
        }
        return parse_server_metadata(&response.body, issuer, allow_loopback_http);
    }
    Err(budget.failure(last_error))
}

fn parse_optional_string_list(
    object: &serde_json::Map<String, Value>,
    key: &str,
    max: usize,
    label: &str,
) -> Result<Option<Vec<String>>, String> {
    match object.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => {
            let list = value
                .as_array()
                .ok_or_else(|| format!("authorization server metadata had an invalid {label}"))?;
            if list.len() > max {
                return Err(format!(
                    "authorization server metadata had an invalid {label}"
                ));
            }
            let mut out = Vec::with_capacity(list.len());
            for entry in list {
                let text = entry.as_str().ok_or_else(|| {
                    format!("authorization server metadata had an invalid {label}")
                })?;
                if !header_safe(text, 256) {
                    return Err(format!(
                        "authorization server metadata had an invalid {label}"
                    ));
                }
                out.push(text.to_owned());
            }
            Ok(Some(out))
        }
    }
}

fn parse_server_metadata(
    body: &[u8],
    issuer: &str,
    allow_loopback_http: bool,
) -> Result<ServerMetadata, String> {
    let value: Value = serde_json::from_slice(body)
        .map_err(|_| "authorization server metadata was not valid JSON".to_string())?;
    let object = value
        .as_object()
        .ok_or_else(|| "authorization server metadata was not a JSON object".to_string())?;
    let declared_issuer = object
        .get("issuer")
        .and_then(Value::as_str)
        .ok_or_else(|| "authorization server metadata omitted the issuer".to_string())?;
    if !header_safe(declared_issuer, 2048) {
        return Err("authorization server metadata had an invalid issuer".into());
    }
    if declared_issuer != issuer {
        return Err("issuer mismatch in authorization server metadata".into());
    }
    let authorization_endpoint =
        metadata_endpoint(object, "authorization_endpoint", allow_loopback_http)?.ok_or_else(
            || "authorization server metadata omitted the authorization endpoint".to_string(),
        )?;
    let token_endpoint = metadata_endpoint(object, "token_endpoint", allow_loopback_http)?
        .ok_or_else(|| "authorization server metadata omitted the token endpoint".to_string())?;
    let registration_endpoint =
        metadata_endpoint(object, "registration_endpoint", allow_loopback_http)?;
    let revocation_endpoint =
        metadata_endpoint(object, "revocation_endpoint", allow_loopback_http)?;
    let methods = object
        .get("code_challenge_methods_supported")
        .and_then(Value::as_array)
        .ok_or_else(|| "authorization server metadata omitted PKCE support".to_string())?;
    if methods.len() > 16 {
        return Err("authorization server metadata had an invalid PKCE list".into());
    }
    let mut supports_s256 = false;
    for method in methods {
        let text = method
            .as_str()
            .ok_or_else(|| "authorization server metadata had an invalid PKCE entry".to_string())?;
        if text == "S256" {
            supports_s256 = true;
        }
    }
    if !supports_s256 {
        return Err("authorization server does not advertise PKCE S256".into());
    }
    let token_endpoint_auth_methods = parse_optional_string_list(
        object,
        "token_endpoint_auth_methods_supported",
        32,
        "auth method list",
    )?;
    let grant_types_supported =
        parse_optional_string_list(object, "grant_types_supported", 32, "grant type list")?;
    let scopes_supported = match object.get("scopes_supported") {
        None | Some(Value::Null) => Vec::new(),
        Some(value) => {
            let list = value.as_array().ok_or_else(|| {
                "authorization server metadata had an invalid scope list".to_string()
            })?;
            if list.len() > 64 {
                return Err("authorization server metadata had too many scopes".into());
            }
            let mut scopes = Vec::new();
            for scope in list {
                let text = scope.as_str().ok_or_else(|| {
                    "authorization server metadata had an invalid scope entry".to_string()
                })?;
                if !scope_token_ok(text) {
                    return Err("authorization server metadata had an invalid scope entry".into());
                }
                scopes.push(text.to_owned());
            }
            scopes
        }
    };
    let iss_parameter_supported = object
        .get("authorization_response_iss_parameter_supported")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    Ok(ServerMetadata {
        issuer: declared_issuer.to_owned(),
        authorization_endpoint,
        token_endpoint,
        registration_endpoint,
        revocation_endpoint,
        token_endpoint_auth_methods,
        grant_types_supported,
        scopes_supported,
        iss_parameter_supported,
    })
}

fn metadata_endpoint(
    object: &serde_json::Map<String, Value>,
    key: &str,
    allow_loopback_http: bool,
) -> Result<Option<Url>, String> {
    let value = match object.get(key) {
        None | Some(Value::Null) => return Ok(None),
        Some(value) => value,
    };
    let text = value
        .as_str()
        .ok_or_else(|| format!("authorization server metadata had an invalid {key}"))?;
    let url = urls::endpoint_url(text)
        .map_err(|_| format!("authorization server metadata had an invalid {key}"))?;
    if url.scheme() == "http" && !allow_loopback_http {
        return Err(format!(
            "authorization server metadata had an invalid {key}"
        ));
    }
    Ok(Some(url))
}

fn scope_token_ok(text: &str) -> bool {
    !text.is_empty() && text.len() <= 256 && text.bytes().all(|byte| (0x21..=0x7e).contains(&byte))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn endpoint() -> Endpoint {
        Endpoint::parse("https://mcp.example.com/mcp").unwrap()
    }

    #[test]
    fn resource_metadata_validation() {
        let body = br#"{"resource":"https://mcp.example.com/mcp","authorization_servers":["https://auth.example.com"],"scopes_supported":["read"]}"#;
        let parsed = parse_resource_metadata(body, &endpoint()).unwrap();
        assert_eq!(
            parsed.authorization_servers,
            vec!["https://auth.example.com"]
        );
        assert_eq!(parsed.scopes_supported, vec!["read"]);

        // Default port and trailing slash differences are accepted.
        let explicit_port = br#"{"resource":"https://mcp.example.com:443/mcp","authorization_servers":["https://auth.example.com"]}"#;
        assert!(parse_resource_metadata(explicit_port, &endpoint()).is_ok());

        let mismatch = br#"{"resource":"https://evil.example.com/mcp","authorization_servers":["https://auth.example.com"]}"#;
        assert!(
            parse_resource_metadata(mismatch, &endpoint())
                .unwrap_err()
                .contains("does not match")
        );

        let other_path = br#"{"resource":"https://mcp.example.com/other","authorization_servers":["https://auth.example.com"]}"#;
        assert!(parse_resource_metadata(other_path, &endpoint()).is_err());

        let with_query = br#"{"resource":"https://mcp.example.com/mcp?x=1","authorization_servers":["https://auth.example.com"]}"#;
        assert!(parse_resource_metadata(with_query, &endpoint()).is_err());

        let missing = br#"{"authorization_servers":["https://auth.example.com"]}"#;
        assert!(parse_resource_metadata(missing, &endpoint()).is_err());

        let empty = br#"{"resource":"https://mcp.example.com/mcp","authorization_servers":[]}"#;
        assert!(parse_resource_metadata(empty, &endpoint()).is_err());

        let plain_http = br#"{"resource":"https://mcp.example.com/mcp","authorization_servers":["http://auth.example.com"]}"#;
        assert!(parse_resource_metadata(plain_http, &endpoint()).is_err());

        let issuer_query = br#"{"resource":"https://mcp.example.com/mcp","authorization_servers":["https://auth.example.com?x=1"]}"#;
        assert!(parse_resource_metadata(issuer_query, &endpoint()).is_err());

        let null_scopes = br#"{"resource":"https://mcp.example.com/mcp","authorization_servers":["https://auth.example.com"],"scopes_supported":null}"#;
        let parsed_null = parse_resource_metadata(null_scopes, &endpoint()).unwrap();
        assert!(parsed_null.scopes_supported.is_empty());

        let not_json = b"not json";
        assert!(parse_resource_metadata(not_json, &endpoint()).is_err());
    }

    #[test]
    fn server_metadata_validation() {
        let body = br#"{
            "issuer":"https://auth.example.com",
            "authorization_endpoint":"https://auth.example.com/authorize",
            "token_endpoint":"https://auth.example.com/token",
            "registration_endpoint":"https://auth.example.com/register",
            "revocation_endpoint":"https://auth.example.com/revoke",
            "code_challenge_methods_supported":["S256"]
        }"#;
        let parsed = parse_server_metadata(body, "https://auth.example.com", false).unwrap();
        assert_eq!(parsed.issuer, "https://auth.example.com");
        assert_eq!(
            parsed.authorization_endpoint.as_str(),
            "https://auth.example.com/authorize"
        );
        assert_eq!(
            parsed.token_endpoint.as_str(),
            "https://auth.example.com/token"
        );
        assert_eq!(
            parsed.registration_endpoint.as_ref().unwrap().as_str(),
            "https://auth.example.com/register"
        );
        assert_eq!(
            parsed.revocation_endpoint.as_ref().unwrap().as_str(),
            "https://auth.example.com/revoke"
        );
        assert!(!parsed.iss_parameter_supported);
        assert_eq!(parsed.select_auth_method(false).unwrap(), "none");
        assert_eq!(
            parsed.select_auth_method(true).unwrap(),
            "client_secret_basic"
        );

        let with_nulls = br#"{
            "issuer":"https://auth.example.com",
            "authorization_endpoint":"https://auth.example.com/authorize",
            "token_endpoint":"https://auth.example.com/token",
            "registration_endpoint":null,
            "revocation_endpoint":null,
            "token_endpoint_auth_methods_supported":null,
            "grant_types_supported":null,
            "scopes_supported":null,
            "code_challenge_methods_supported":["S256"]
        }"#;
        let parsed_nulls =
            parse_server_metadata(with_nulls, "https://auth.example.com", false).unwrap();
        assert!(parsed_nulls.registration_endpoint.is_none());
        assert!(parsed_nulls.revocation_endpoint.is_none());
        assert!(parsed_nulls.token_endpoint_auth_methods.is_none());
        assert!(parsed_nulls.supports_refresh_token());

        let wrong_issuer = br#"{
            "issuer":"https://evil.example.com",
            "authorization_endpoint":"https://auth.example.com/authorize",
            "token_endpoint":"https://auth.example.com/token",
            "code_challenge_methods_supported":["S256"]
        }"#;
        assert!(
            parse_server_metadata(wrong_issuer, "https://auth.example.com", false)
                .unwrap_err()
                .contains("issuer mismatch")
        );

        // Trailing-slash issuer is not the same issuer.
        let slash_issuer = br#"{
            "issuer":"https://auth.example.com/",
            "authorization_endpoint":"https://auth.example.com/authorize",
            "token_endpoint":"https://auth.example.com/token",
            "code_challenge_methods_supported":["S256"]
        }"#;
        assert!(parse_server_metadata(slash_issuer, "https://auth.example.com", false).is_err());

        let no_s256 = br#"{
            "issuer":"https://auth.example.com",
            "authorization_endpoint":"https://auth.example.com/authorize",
            "token_endpoint":"https://auth.example.com/token",
            "code_challenge_methods_supported":["plain"]
        }"#;
        assert!(
            parse_server_metadata(no_s256, "https://auth.example.com", false)
                .unwrap_err()
                .contains("PKCE S256")
        );

        let missing_methods = br#"{
            "issuer":"https://auth.example.com",
            "authorization_endpoint":"https://auth.example.com/authorize",
            "token_endpoint":"https://auth.example.com/token"
        }"#;
        assert!(parse_server_metadata(missing_methods, "https://auth.example.com", false).is_err());

        let no_token = br#"{
            "issuer":"https://auth.example.com",
            "authorization_endpoint":"https://auth.example.com/authorize",
            "code_challenge_methods_supported":["S256"]
        }"#;
        assert!(parse_server_metadata(no_token, "https://auth.example.com", false).is_err());

        let bad_endpoint = br#"{
            "issuer":"https://auth.example.com",
            "authorization_endpoint":"http://auth.example.com/authorize",
            "token_endpoint":"https://auth.example.com/token",
            "code_challenge_methods_supported":["S256"]
        }"#;
        assert!(parse_server_metadata(bad_endpoint, "https://auth.example.com", false).is_err());

        let confidential_only = br#"{
            "issuer":"https://auth.example.com",
            "authorization_endpoint":"https://auth.example.com/authorize",
            "token_endpoint":"https://auth.example.com/token",
            "code_challenge_methods_supported":["S256"],
            "token_endpoint_auth_methods_supported":["client_secret_basic"]
        }"#;
        let conf =
            parse_server_metadata(confidential_only, "https://auth.example.com", false).unwrap();
        assert!(
            conf.select_auth_method(false)
                .unwrap_err()
                .contains("public clients")
        );
        assert_eq!(
            conf.select_auth_method(true).unwrap(),
            "client_secret_basic"
        );

        let public_allowed = br#"{
            "issuer":"https://auth.example.com",
            "authorization_endpoint":"https://auth.example.com/authorize",
            "token_endpoint":"https://auth.example.com/token",
            "code_challenge_methods_supported":["S256"],
            "token_endpoint_auth_methods_supported":["client_secret_post","none"],
            "authorization_response_iss_parameter_supported":true,
            "scopes_supported":["read","offline_access"]
        }"#;
        let parsed =
            parse_server_metadata(public_allowed, "https://auth.example.com", false).unwrap();
        assert!(parsed.iss_parameter_supported);
        assert_eq!(parsed.scopes_supported, vec!["read", "offline_access"]);
        assert_eq!(parsed.select_auth_method(false).unwrap(), "none");
        assert_eq!(
            parsed.select_auth_method(true).unwrap(),
            "client_secret_post"
        );
    }

    #[test]
    fn bearer_challenge_parsing() {
        let challenge = parse_bearer_challenge(
            r#"Bearer resource_metadata="https://mcp.example.com/.well-known/oauth-protected-resource", scope="read write", error="invalid_token""#,
        );
        assert_eq!(
            challenge.resource_metadata.as_ref().map(|url| url.as_str()),
            Some("https://mcp.example.com/.well-known/oauth-protected-resource")
        );
        assert_eq!(
            challenge.scope,
            Some(vec!["read".to_owned(), "write".to_owned()])
        );

        let other_scheme = parse_bearer_challenge(r#"Basic realm="x""#);
        assert!(other_scheme.resource_metadata.is_none());
        assert!(other_scheme.scope.is_none());

        let mixed = parse_bearer_challenge(
            r#"Basic realm="x", Bearer scope="read", resource_metadata="https://auth.example.com/meta""#,
        );
        assert_eq!(
            mixed.resource_metadata.as_ref().map(|url| url.as_str()),
            Some("https://auth.example.com/meta")
        );
        assert_eq!(mixed.scope, Some(vec!["read".to_owned()]));

        let unsafe_metadata =
            parse_bearer_challenge(r#"Bearer resource_metadata="http://evil.example.com/meta""#);
        assert!(unsafe_metadata.resource_metadata.is_none());

        let quoted = parse_bearer_challenge(
            r#"Basic realm="use Bearer here", Bearer scope="read", resource_metadata="https://auth.example.com/meta""#,
        );
        assert_eq!(
            quoted.resource_metadata.as_ref().map(|url| url.as_str()),
            Some("https://auth.example.com/meta")
        );
        assert_eq!(quoted.scope, Some(vec!["read".to_owned()]));

        let res = Url::parse("https://mcp.example.com/mcp").unwrap();
        let multi = parse_bearer_challenges(
            &[
                r#"Basic realm="fallback""#,
                r#"Bearer resource_metadata="https://mcp.example.com/meta?x=1", scope="read""#,
            ],
            Some(&res),
        );
        assert_eq!(
            multi.resource_metadata.as_ref().map(|url| url.as_str()),
            Some("https://mcp.example.com/meta?x=1")
        );
        assert_eq!(multi.scope, Some(vec!["read".to_owned()]));

        let cross_origin_query = parse_bearer_challenges(
            &[r#"Bearer resource_metadata="https://other.example.com/meta?x=1""#],
            Some(&res),
        );
        assert!(cross_origin_query.resource_metadata.is_none());

        let loopback_on_https = parse_bearer_challenges(
            &[r#"Bearer resource_metadata="http://127.0.0.1:8080/meta""#],
            Some(&res),
        );
        assert!(loopback_on_https.resource_metadata.is_none());

        let empty = parse_bearer_challenge("");
        assert!(empty.resource_metadata.is_none());
    }
}
