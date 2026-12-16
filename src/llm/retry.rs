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

pub(super) fn delay(error: &anyhow::Error, retries: u32) -> Option<Duration> {
    let backoff = Duration::from_secs(1 << retries.min(4));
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
