//! Thin blocking adapter over the shared constrained HTTP primitive.
//!
//! All destination policy (HTTPS, no userinfo or fragment, no redirects, no
//! proxies, rustls TLS, resolved-address validation and DNS pinning, body
//! budgets, absolute deadlines, cancellation and sanitized errors) lives in
//! [`crate::mcp::http::GuardedHttp`]. This module only adds OAuth-specific
//! form/JSON encoding and maps errors to short safe strings that never contain
//! request parameters, headers, response bodies or URLs.

use super::urls;
use crate::mcp::http::GuardedHttp;
use crate::mcp::protocol::McpError;
use reqwest::Url;
use reqwest::header::HeaderMap;
use std::sync::atomic::AtomicBool;
use std::time::Instant;

/// Response body cap for metadata, token, registration and revocation replies.
pub(crate) const MAX_BODY_BYTES: usize = 512 * 1024;

/// A bounded HTTP response. `body` is parsed by callers, never displayed raw.
pub(crate) struct Response {
    pub status: u16,
    headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Response {
    pub fn is_success(&self) -> bool {
        (200..300).contains(&self.status)
    }

    /// First header value with a case-insensitive name match.
    #[allow(dead_code)]
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }

    /// All header values with a case-insensitive name match, in wire order.
    pub fn headers(&self, name: &str) -> Vec<&str> {
        self.headers
            .iter()
            .filter(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
            .collect()
    }
}

fn guarded(url: &Url) -> Result<GuardedHttp, String> {
    urls::validate_parsed(url)?;
    GuardedHttp::new(url.as_str()).map_err(|_| "OAuth endpoint URL is not allowed".to_string())
}

fn map_error(error: &McpError) -> String {
    match error {
        McpError::Cancelled => "operation cancelled".into(),
        McpError::Timeout => "request timed out".into(),
        McpError::Tls(_) => "TLS handshake with the OAuth server failed".into(),
        McpError::Refused(detail) => format!("OAuth request was refused: {detail}"),
        McpError::Budget(_) => "OAuth server response was too large".into(),
        McpError::Config(detail) => format!("OAuth endpoint URL is not allowed: {detail}"),
        McpError::Transport(detail)
        | McpError::Unavailable(detail)
        | McpError::UnknownOutcome(detail) => {
            format!("could not connect to the OAuth server: {detail}")
        }
        _ => "OAuth HTTP request failed".into(),
    }
}

fn convert(reply: crate::mcp::http::HttpReply) -> Response {
    let headers = reply
        .headers
        .iter()
        .map(|(name, value)| {
            (
                name.as_str().to_owned(),
                value.to_str().unwrap_or_default().to_owned(),
            )
        })
        .collect();
    Response {
        status: reply.status,
        headers,
        body: reply.body,
    }
}

/// GET with an empty body.
pub(crate) fn get(url: &Url, deadline: Instant, cancel: &AtomicBool) -> Result<Response, String> {
    let client = guarded(url)?;
    client
        .blocking_get(deadline, MAX_BODY_BYTES, cancel)
        .map(convert)
        .map_err(|error| map_error(&error))
}

/// POST `application/x-www-form-urlencoded` with optional extra safe headers.
pub(crate) fn post_form_with_headers(
    url: &Url,
    form: &[(&str, &str)],
    headers: HeaderMap,
    deadline: Instant,
    cancel: &AtomicBool,
) -> Result<Response, String> {
    let client = guarded(url)?;
    let body = form_encode(form);
    client
        .blocking_post(
            "application/x-www-form-urlencoded",
            body,
            headers,
            deadline,
            MAX_BODY_BYTES,
            cancel,
        )
        .map(convert)
        .map_err(|error| map_error(&error))
}

/// POST `application/x-www-form-urlencoded`.
#[allow(dead_code)]
pub(crate) fn post_form(
    url: &Url,
    form: &[(&str, &str)],
    deadline: Instant,
    cancel: &AtomicBool,
) -> Result<Response, String> {
    post_form_with_headers(url, form, HeaderMap::new(), deadline, cancel)
}

/// POST `application/json` with optional extra safe headers.
pub(crate) fn post_json_with_headers(
    url: &Url,
    body: &str,
    headers: HeaderMap,
    deadline: Instant,
    cancel: &AtomicBool,
) -> Result<Response, String> {
    let client = guarded(url)?;
    client
        .blocking_post(
            "application/json",
            body.as_bytes().to_vec(),
            headers,
            deadline,
            MAX_BODY_BYTES,
            cancel,
        )
        .map(convert)
        .map_err(|error| map_error(&error))
}

/// POST `application/json`.
pub(crate) fn post_json(
    url: &Url,
    body: &str,
    deadline: Instant,
    cancel: &AtomicBool,
) -> Result<Response, String> {
    post_json_with_headers(url, body, HeaderMap::new(), deadline, cancel)
}

/// `application/x-www-form-urlencoded` encoding of a single component
/// (RFC 6749 §2.3.1 / appendix B).
pub(crate) fn form_encode_component(text: &str) -> String {
    let mut out = String::new();
    percent_encode(text, &mut out);
    out
}

/// `application/x-www-form-urlencoded` serialization (RFC 6749 appendix B).
pub(crate) fn form_encode(pairs: &[(&str, &str)]) -> Vec<u8> {
    let mut out = String::new();
    for (index, (key, value)) in pairs.iter().enumerate() {
        if index > 0 {
            out.push('&');
        }
        percent_encode(key, &mut out);
        out.push('=');
        percent_encode(value, &mut out);
    }
    out.into_bytes()
}

fn percent_encode(text: &str, out: &mut String) {
    for &byte in text.as_bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(byte as char)
            }
            b' ' => out.push('+'),
            other => {
                out.push('%');
                out.push_str(&format!("{other:02X}"));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn form_encoding_round_trips_oauth_values() {
        let encoded = form_encode(&[
            ("grant_type", "authorization_code"),
            ("code", "abc+/=~ &"),
            ("redirect_uri", "http://127.0.0.1:1234/callback"),
            ("resource", "https://mcp.example.com/mcp"),
        ]);
        let text = String::from_utf8(encoded).unwrap();
        assert_eq!(
            text,
            "grant_type=authorization_code&code=abc%2B%2F%3D~+%26&redirect_uri=http%3A%2F%2F127.0.0.1%3A1234%2Fcallback&resource=https%3A%2F%2Fmcp.example.com%2Fmcp"
        );
    }

    #[test]
    fn form_encoding_handles_non_ascii_bytes() {
        let encoded = form_encode(&[("scope", "caf\u{e9}")]);
        assert_eq!(String::from_utf8(encoded).unwrap(), "scope=caf%C3%A9");
    }
}
