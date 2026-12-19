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
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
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
        McpError::Refused(_) => {
            "OAuth request was refused (redirect, proxy or non-public address)".into()
        }
        McpError::Budget(_) => "OAuth server response was too large".into(),
        McpError::Config(_) => "OAuth endpoint URL is not allowed".into(),
        McpError::Transport(_) | McpError::Unavailable(_) | McpError::UnknownOutcome(_) => {
            "could not connect to the OAuth server".into()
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

/// POST `application/x-www-form-urlencoded`.
pub(crate) fn post_form(
    url: &Url,
    form: &[(&str, &str)],
    deadline: Instant,
    cancel: &AtomicBool,
) -> Result<Response, String> {
    let client = guarded(url)?;
    let body = form_encode(form);
    client
        .blocking_post(
            "application/x-www-form-urlencoded",
            body,
            HeaderMap::new(),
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
    let client = guarded(url)?;
    client
        .blocking_post(
            "application/json",
            body.as_bytes().to_vec(),
            HeaderMap::new(),
            deadline,
            MAX_BODY_BYTES,
            cancel,
        )
        .map(convert)
        .map_err(|error| map_error(&error))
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
