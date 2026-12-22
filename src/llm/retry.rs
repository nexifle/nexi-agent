//! Retry a single provider request, never a completed tool round.
use serde_json::Value;
use std::time::{Duration, SystemTime};

#[derive(Debug)]
pub(super) struct Transient {
    message: String,
    after: Option<Duration>,
}

impl std::fmt::Display for Transient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

pub(super) fn failure(message: String, header: Option<&str>) -> anyhow::Error {
    let after = header.and_then(|value| {
        value.parse().ok().map(Duration::from_secs).or_else(|| {
            httpdate::parse_http_date(value)
                .ok()?
                .duration_since(SystemTime::now())
                .ok()
        })
    });
    anyhow::Error::msg(Transient { message, after })
}

pub(super) fn status(code: u16) -> bool {
    matches!(code, 408 | 429 | 500..=599)
}

pub(super) fn provider_error(error: &Value) -> bool {
    ["code", "type", "status"].iter().any(|key| {
        let value = &error[key];
        let name = value.as_str().unwrap_or_default();
        matches!(
            name,
            "server_error"
                | "internal_server_error"
                | "rate_limit_exceeded"
                | "overloaded_error"
                | "service_unavailable"
                | "timeout"
        ) || name
            .parse()
            .ok()
            .or_else(|| value.as_u64()?.try_into().ok())
            .is_some_and(status)
    })
}

// Gateways may report an interrupted stream as a short message instead of a code.
// Match whole markers only, and never let one override an explicit client error.
pub(super) fn stream_error(chunk: &Value, reason: &str) -> bool {
    let mut transient = false;
    for error in [&chunk["error"], &chunk["response"]["error"], chunk] {
        transient |= provider_error(error);
        for key in ["code", "type", "status"] {
            let value = &error[key];
            let name = value.as_str().unwrap_or_default();
            if matches!(
                name,
                "invalid_api_key"
                    | "authentication_error"
                    | "permission_error"
                    | "invalid_request_error"
                    | "context_length_exceeded"
                    | "max_output_tokens"
                    | "insufficient_quota"
                    | "content_filter"
            ) || name
                .parse()
                .ok()
                .or_else(|| value.as_u64()?.try_into().ok())
                .is_some_and(|code| (400..500).contains(&code) && !status(code))
            {
                return false;
            }
            transient |= interrupted(name);
        }
    }
    transient || interrupted(reason)
}

fn interrupted(name: &str) -> bool {
    matches!(
        name.trim(),
        "after_output"
            | "broke_after_output"
            | "upstream_broke"
            | "idle_timeout"
            | "idle timeout"
            | "upstream_timeout"
    )
}

pub(super) fn delay(error: &anyhow::Error, retries: u32) -> Option<Duration> {
    // Spread concurrent agents across a half-second window without shortening backoff.
    let backoff = Duration::from_secs(1 << retries.min(4))
        + Duration::from_millis((uuid::Uuid::new_v4().as_u128() % 500) as u64);
    if let Some(transient) = error.downcast_ref::<Transient>() {
        return Some(
            transient
                .after
                .unwrap_or_default()
                .max(backoff)
                .min(Duration::from_secs(120)),
        );
    }
    if let Some(e) = error.downcast_ref::<reqwest::Error>() {
        return (e.is_timeout() || e.is_connect() || e.is_body() || e.is_request())
            .then_some(backoff);
    }
    if let Some(e) = error.downcast_ref::<serde_json::Error>() {
        return (e.is_eof() || e.is_io()).then_some(backoff);
    }
    error.downcast_ref::<std::io::Error>().map(|_| backoff)
}

/// A well-formed reply that carried neither text nor tool calls. Unlike a
/// malformed response, the turn can continue by asking the model once more.
pub(super) fn empty_reply(error: &anyhow::Error) -> bool {
    format!("{error:#}") == super::EMPTY_REPLY
}
