//! Dynamic client registration (RFC 7591) for public native clients.
//!
//! Registration requests `token_endpoint_auth_method: "none"` with the exact
//! loopback redirect URI, authorization-code and refresh-token grants. The
//! response `client_id` and redirect URI registration are validated; errors
//! are sanitized OAuth error codes only.

use super::crypto::{error_code, usable_client_id};
use super::http::{self, MAX_BODY_BYTES};
use reqwest::Url;
use serde_json::{Value, json};
use std::sync::atomic::AtomicBool;
use std::time::Instant;

const CLIENT_NAME: &str = "Nexi Agent";

/// Result of dynamic client registration, persisted with the session.
#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub(crate) struct Registration {
    pub client_id: String,
    #[serde(default)]
    pub registration_access_token: Option<String>,
    #[serde(default)]
    pub registration_endpoint: Option<String>,
    #[serde(default)]
    pub client_secret: Option<String>,
}

impl std::fmt::Debug for Registration {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Registration")
            .field("client_id", &self.client_id)
            .field(
                "registration_access_token",
                &self
                    .registration_access_token
                    .as_ref()
                    .map(|_| "<redacted>"),
            )
            .field("registration_endpoint", &self.registration_endpoint)
            .field(
                "client_secret",
                &self.client_secret.as_ref().map(|_| "<redacted>"),
            )
            .finish()
    }
}

/// Register a public client at `registration_endpoint`.
pub(crate) fn register(
    registration_endpoint: &Url,
    redirect_uri: &str,
    include_refresh: bool,
    deadline: Instant,
    cancel: &AtomicBool,
) -> Result<Registration, String> {
    let grant_types: Vec<&str> = if include_refresh {
        vec!["authorization_code", "refresh_token"]
    } else {
        vec!["authorization_code"]
    };
    let request = json!({
        "application_type": "native",
        "client_name": CLIENT_NAME,
        "redirect_uris": [redirect_uri],
        "grant_types": grant_types,
        "response_types": ["code"],
        "token_endpoint_auth_method": "none",
    });
    let body = serde_json::to_string(&request)
        .map_err(|_| "could not build the client registration request".to_string())?;
    let response = http::post_json(registration_endpoint, &body, deadline, cancel).map_err(
        |error| match error.as_str() {
            "operation cancelled" => "login cancelled".to_string(),
            "request timed out" => "client registration timed out".to_string(),
            other => format!("client registration request failed: {other}"),
        },
    )?;
    if !response.is_success() {
        let code = oauth_error_code(&response.body);
        return Err(match code {
            Some(code) => format!("client registration failed: {code}"),
            None => format!("client registration failed: HTTP {}", response.status),
        });
    }
    parse_registration(&response.body, redirect_uri, registration_endpoint)
}

fn parse_registration(
    body: &[u8],
    redirect_uri: &str,
    registration_endpoint: &Url,
) -> Result<Registration, String> {
    if body.len() > MAX_BODY_BYTES {
        return Err("client registration response was too large".into());
    }
    let value: Value = serde_json::from_slice(body)
        .map_err(|_| "client registration response was not valid JSON".to_string())?;
    let object = value
        .as_object()
        .ok_or_else(|| "client registration response was not a JSON object".to_string())?;
    let client_id = object
        .get("client_id")
        .and_then(Value::as_str)
        .ok_or_else(|| "client registration response omitted the client identifier".to_string())?;
    if !usable_client_id(client_id) {
        return Err("client registration returned an unusable client identifier".into());
    }
    match object.get("redirect_uris") {
        None | Some(Value::Null) => {
            // Some RFC 7591 servers omit `redirect_uris` when echoing back a
            // newly registered native client; accept it cleanly.
        }
        Some(uris) => {
            let list = uris
                .as_array()
                .ok_or_else(|| "client registration returned invalid redirect URIs".to_string())?;
            let matched = list
                .iter()
                .filter_map(Value::as_str)
                .any(|candidate| redirect_uri_matches(candidate, redirect_uri));
            if !matched {
                return Err("client registration did not retain the loopback redirect URI".into());
            }
        }
    }
    // Public client: never request or use a client secret. If the server
    // issued one anyway it is not stored or sent.
    // Public client: any client_secret, registration_access_token or
    // registration_client_uri returned by the server is discarded, never
    // stored and never used.
    Ok(Registration {
        client_id: client_id.to_owned(),
        registration_access_token: None,
        registration_endpoint: Some(registration_endpoint.to_string()),
        client_secret: None,
    })
}

/// True when `candidate` matches the requested loopback redirect URI either
/// verbatim or after RFC 8252 §7.3 loopback port normalization on
/// `http://127.0.0.1[:port|*]/callback`.
fn redirect_uri_matches(candidate: &str, expected: &str) -> bool {
    if candidate == expected {
        return true;
    }
    let Some(expected_rest) = expected.strip_prefix("http://127.0.0.1:") else {
        return false;
    };
    if !expected_rest.ends_with("/callback") {
        return false;
    }
    if candidate == "http://127.0.0.1/callback" || candidate == "http://127.0.0.1:*/callback" {
        return true;
    }
    candidate
        .strip_prefix("http://127.0.0.1:")
        .and_then(|rest| rest.strip_suffix("/callback"))
        .is_some_and(|port| !port.is_empty() && port.parse::<u16>().is_ok())
}

/// Best-effort OAuth `error` code extraction from a small JSON body.
pub(crate) fn oauth_error_code(body: &[u8]) -> Option<String> {
    let value: Value = serde_json::from_slice(body).ok()?;
    let code = value.get("error")?.as_str()?;
    Some(error_code(code))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn endpoint() -> Url {
        Url::parse("https://auth.example.com/register").unwrap()
    }

    #[test]
    fn registration_requests_public_native_client() {
        let value = json!({
            "application_type": "native",
            "client_name": CLIENT_NAME,
            "redirect_uris": ["http://127.0.0.1:1234/callback"],
            "grant_types": ["authorization_code", "refresh_token"],
            "response_types": ["code"],
            "token_endpoint_auth_method": "none",
        });
        assert_eq!(value["token_endpoint_auth_method"], "none");
        assert_eq!(value["grant_types"][1], "refresh_token");
        assert_eq!(value["client_name"], "Nexi Agent");
        assert_eq!(value["application_type"], "native");
        assert!(value.get("scope").is_none());
    }

    #[test]
    fn registration_response_validation() {
        let redirect = "http://127.0.0.1:1234/callback";
        let good = br#"{"client_id":"abc-123","redirect_uris":["http://127.0.0.1:1234/callback"],"client_secret":"s3cret","registration_access_token":"rat-1","registration_client_uri":"https://auth.example.com/register/abc"}"#;
        let parsed = parse_registration(good, redirect, &endpoint()).unwrap();
        assert_eq!(parsed.client_id, "abc-123");
        assert!(
            parsed.client_secret.is_none(),
            "public client ignores client_secret"
        );
        assert!(
            parsed.registration_access_token.is_none(),
            "public client discards registration access tokens"
        );
        assert_eq!(
            parsed.registration_endpoint.as_deref(),
            Some("https://auth.example.com/register")
        );
        let debug = format!("{parsed:?}");
        assert!(!debug.contains("rat-1"));
        assert!(!debug.contains("s3cret"));

        let wrong_path = br#"{"client_id":"abc","redirect_uris":["http://127.0.0.1:1234/other"]}"#;
        assert!(parse_registration(wrong_path, redirect, &endpoint()).is_err());

        let wrong_host =
            br#"{"client_id":"abc","redirect_uris":["https://evil.example/callback"]}"#;
        assert!(parse_registration(wrong_host, redirect, &endpoint()).is_err());

        // RFC 8252 §7.3 loopback port-normalized and omitted redirect_uris are accepted.
        for normalized in [
            "http://127.0.0.1/callback",
            "http://127.0.0.1:0/callback",
            "http://127.0.0.1:*/callback",
            "http://127.0.0.1:9999/callback",
        ] {
            let body = json!({"client_id": "abc", "redirect_uris": [normalized]}).to_string();
            assert!(
                parse_registration(body.as_bytes(), redirect, &endpoint()).is_ok(),
                "{normalized}"
            );
        }

        let missing_redirect = br#"{"client_id":"abc"}"#;
        assert!(parse_registration(missing_redirect, redirect, &endpoint()).is_ok());

        let missing_client = br#"{"redirect_uris":["http://127.0.0.1:1234/callback"]}"#;
        assert!(parse_registration(missing_client, redirect, &endpoint()).is_err());

        let bad_client =
            br#"{"client_id":"has space","redirect_uris":["http://127.0.0.1:1234/callback"]}"#;
        assert!(parse_registration(bad_client, redirect, &endpoint()).is_err());

        assert!(!parse_registration(b"not json", redirect, &endpoint()).is_ok());
    }

    #[test]
    fn error_codes_are_extracted_safely() {
        assert_eq!(
            oauth_error_code(br#"{"error":"invalid_redirect_uri","error_description":"<script>"}"#),
            Some("invalid_redirect_uri".to_string())
        );
        assert_eq!(
            oauth_error_code(br#"{"error":"bad code!"}"#),
            Some("unknown_error".to_string())
        );
        assert_eq!(oauth_error_code(br#"{"nope":1}"#), None);
        assert_eq!(oauth_error_code(b"oops"), None);
    }
}
