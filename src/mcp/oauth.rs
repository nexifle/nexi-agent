//! Native OAuth client for remote HTTPS MCP servers (no environment secrets).
//!
//! Implements the MCP authorization profile for a public native client:
//!
//! 1. One unauthenticated read-only probe of the MCP endpoint; a Bearer
//!    `WWW-Authenticate` challenge yields `resource_metadata` and `scope`.
//! 2. Protected-resource metadata discovery (RFC 9728) at the MCP server's
//!    well-known URL, validated against the configured endpoint.
//! 3. Authorization-server metadata discovery (RFC 8414, with OpenID Connect
//!    discovery fallbacks) with byte-exact issuer validation, PKCE S256 and
//!    public-client support required.
//! 4. Dynamic client registration (RFC 7591) when no preconfigured
//!    `client_id` is given. Registration secrets are discarded.
//! 5. Authorization code flow with PKCE S256 (RFC 7636), an unguessable
//!    single-use `state`, an RFC 8707 `resource` indicator, RFC 9207 `iss`
//!    validation and a loopback redirect (RFC 8252). The authorization URL is
//!    presented to the caller and handed to the system browser through a
//!    non-shell opener using trusted absolute paths.
//! 6. Token exchange, refresh with rotation, and revocation (RFC 7009).
//!
//! Persistence, key binding, refresh locking, record revisions and
//! cross-process coordination belong to the auth worker; this module is
//! stateless apart from the loopback listener and the per-server active-attempt
//! registry during `login`. No secret (access token, refresh token,
//! authorization code, PKCE verifier, `state`) ever appears in an error,
//! `Debug` or `Display` value.

pub(crate) mod browser;
pub(crate) mod callback;
pub(crate) mod crypto;
pub(crate) mod discovery;
pub(crate) mod http;
pub(crate) mod register;
#[cfg(test)]
mod tests;
pub(crate) mod urls;

pub(crate) use urls::resource_of;

use crate::mcp::store::{Endpoint, Scheme};
use crypto::{usable_access_token, usable_client_id, usable_refresh_token};
use register::Registration;
use reqwest::Url;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Total wall-clock deadline for an interactive sign-in (callback window).
pub(crate) const LOGIN_DEADLINE: Duration = Duration::from_secs(300);
/// Whole-discovery deadline (probe, protected resource and AS metadata).
pub(crate) const DISCOVERY_DEADLINE: Duration = Duration::from_secs(12);
/// Deadline for a single token exchange or refresh request.
const REQUEST_DEADLINE: Duration = Duration::from_secs(15);
/// Deadline for a single revocation request.
const REVOKE_DEADLINE: Duration = Duration::from_secs(10);
/// Upper bound for an accepted `expires_in` value (10 years).
const MAX_TOKEN_LIFETIME: u64 = 10 * 365 * 24 * 60 * 60;
/// Tolerated clock skew for stored `issued_at` values.
const CLOCK_SKEW: u64 = 300;

/// Active login attempts keyed by resource URL. Starting a new attempt for the
/// same server cancels the previous one.
static ACTIVE_LOGINS: Mutex<BTreeMap<String, Arc<AtomicBool>>> = Mutex::new(BTreeMap::new());

/// A completed OAuth session. Persisted opaquely by the auth worker.
///
/// `access_token` and `refresh_token` are secrets; `Debug` and `Display` never
/// print them.
#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct Session {
    /// Bearer access token (secret). Header-safe.
    pub(crate) access_token: String,
    /// Refresh token when the authorization server granted one (secret).
    #[serde(default)]
    pub(crate) refresh_token: Option<String>,
    /// Always `Bearer` for sessions this module returns.
    pub(crate) token_type: String,
    /// Access token expiry as Unix seconds; `None` when the server gave no
    /// lifetime.
    #[serde(default)]
    pub(crate) expires_at: Option<u64>,
    /// Local Unix time when the session was issued.
    pub(crate) issued_at: u64,
    /// Validated authorization server issuer identifier.
    pub(crate) issuer: String,
    /// RFC 8707 resource indicator; equal to the configured MCP endpoint URL.
    pub(crate) resource: String,
    /// Public client identifier (dynamic registration or preconfigured).
    pub(crate) client_id: String,
    /// Token endpoint used for refresh.
    pub(crate) token_endpoint: String,
    /// Granted scopes reported by the server (may be empty).
    #[serde(default)]
    pub(crate) scopes: Vec<String>,
    /// Dynamic client registration details, when one was performed.
    #[serde(default)]
    pub(crate) registration: Option<Registration>,
    /// Revocation endpoint advertised by the server, when any.
    #[serde(default)]
    pub(crate) revocation_endpoint: Option<String>,
    /// Loopback redirect URI the client was registered with, when known.
    #[serde(default)]
    pub(crate) redirect_uri: Option<String>,
}

impl fmt::Debug for Session {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Session")
            .field("access_token", &"<redacted>")
            .field(
                "refresh_token",
                &self.refresh_token.as_ref().map(|_| "<redacted>"),
            )
            .field("token_type", &self.token_type)
            .field("expires_at", &self.expires_at)
            .field("issued_at", &self.issued_at)
            .field("issuer", &self.issuer)
            .field("resource", &self.resource)
            .field("client_id", &self.client_id)
            .field("token_endpoint", &self.token_endpoint)
            .field("scopes", &self.scopes)
            .field("registration", &self.registration)
            .field("revocation_endpoint", &self.revocation_endpoint)
            .field("redirect_uri", &self.redirect_uri)
            .finish()
    }
}

impl fmt::Display for Session {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "OAuth session for {} (issuer {})",
            self.resource, self.issuer
        )
    }
}

/// Everything the operator should see before a browser opens.
///
/// Rendered by the caller (CLI/TUI) as summary lines plus the authorization
/// URL. The URL carries `state` and the PKCE challenge, so treat it as secret
/// in logs, journals and transcripts; `Debug` never prints it.
#[derive(Clone)]
pub(crate) struct LoginPrompt {
    /// Normalized RFC 8707 resource identifier of the MCP server.
    pub resource: String,
    /// Validated authorization server issuer.
    pub issuer: String,
    /// Requested scopes; empty means no `scope` parameter is sent.
    pub scopes: Vec<String>,
    /// Full authorization URL to open or hand to the user.
    pub url: String,
}

impl fmt::Debug for LoginPrompt {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("LoginPrompt")
            .field("resource", &self.resource)
            .field("issuer", &self.issuer)
            .field("scopes", &self.scopes)
            .field("url", &"<redacted>")
            .finish()
    }
}

/// Interactive sign-in for an MCP server URL.
///
/// `present` is called once with the discovered resource, issuer, requested
/// scopes and authorization URL before the browser opener runs and before the
/// loopback listener waits. Returning `Err` aborts the login and is propagated
/// unchanged. The system browser is then opened through a non-shell opener;
/// failure is ignored so the presented URL is the fallback. `cancel` is polled
/// while waiting for the loopback callback and between HTTP steps. Starting a
/// new login for the same server cancels this one. Blocking; run it on a
/// worker thread.
pub(crate) fn login(
    url: &str,
    client_id: Option<&str>,
    present: &mut dyn FnMut(&LoginPrompt) -> Result<(), String>,
    cancel: &AtomicBool,
) -> Result<Session, String> {
    login_inner(
        url,
        client_id,
        present,
        cancel,
        true,
        LOGIN_DEADLINE,
        register::register,
    )
}

/// Refresh an existing session. Returns a new session; the caller persists it.
pub(crate) fn refresh(session: &Session) -> Result<Session, String> {
    refresh_before(session, Instant::now() + REQUEST_DEADLINE)
}

/// Revoke the session's tokens at the server's revocation endpoint.
///
/// Idempotent and best effort: an already-invalid token, an `unsupported_token_type`
/// answer or a missing revocation endpoint counts as success, because deleting
/// the local record is the security boundary. Network and other server errors
/// are reported so the caller can note them, but never keep the local tokens.
pub(crate) fn revoke(session: &Session) -> Result<(), String> {
    revoke_before(session, Instant::now() + REVOKE_DEADLINE)
}

/// Validate a stored session against the configured MCP server URL. Offline;
/// fails closed on any binding or format mismatch.
pub(crate) fn validate(session: &Session, url: &str) -> Result<(), String> {
    let endpoint = Endpoint::parse(url).map_err(|_| "invalid MCP server URL".to_string())?;
    validate_fields(session)?;
    if !urls::same_resource(&session.resource, &resource_of(&endpoint)) {
        return Err("stored OAuth session is bound to a different resource".into());
    }
    Ok(())
}

/// Production OAuth traffic requires HTTPS, including for metadata and token
/// endpoints. Plain HTTP loopback is permitted only in in-crate mock tests.
fn require_secure_endpoint(endpoint: &Endpoint) -> Result<(), String> {
    if endpoint.scheme == Scheme::Https || cfg!(test) {
        Ok(())
    } else {
        Err("MCP server URL must use https for OAuth".into())
    }
}

/// One active login attempt for a resource URL; supersedes the previous one.
struct Attempt {
    key: String,
    flag: Arc<AtomicBool>,
}

impl Attempt {
    fn begin(key: &str) -> Self {
        let flag = Arc::new(AtomicBool::new(false));
        {
            let mut map = ACTIVE_LOGINS
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            if let Some(previous) = map.insert(key.to_owned(), flag.clone()) {
                previous.store(true, Ordering::Release);
            }
        }
        Self {
            key: key.to_owned(),
            flag,
        }
    }

    fn cancelled(&self) -> bool {
        self.flag.load(Ordering::Acquire)
    }
}

impl Drop for Attempt {
    fn drop(&mut self) {
        let mut map = ACTIVE_LOGINS
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if let Some(current) = map.get(&self.key)
            && Arc::ptr_eq(current, &self.flag)
        {
            map.remove(&self.key);
        }
    }
}

fn login_inner(
    url: &str,
    client_id: Option<&str>,
    present: &mut dyn FnMut(&LoginPrompt) -> Result<(), String>,
    cancel: &AtomicBool,
    open_browser: bool,
    limit: Duration,
    register_client: fn(&Url, &str, Instant, &AtomicBool) -> Result<Registration, String>,
) -> Result<Session, String> {
    if cancelled(cancel) {
        return Err("login cancelled".into());
    }
    let endpoint = Endpoint::parse(url).map_err(|_| "invalid MCP server URL".to_string())?;
    require_secure_endpoint(&endpoint)?;
    let resource = resource_of(&endpoint);
    let resource_url = Url::parse(&resource).map_err(|_| "invalid MCP server URL".to_string())?;
    let attempt = Attempt::begin(&resource);
    let login_deadline = Instant::now() + limit;
    let discovery_deadline = Instant::now() + DISCOVERY_DEADLINE.min(limit);
    let stopped = || cancelled(cancel) || attempt.cancelled();

    let mut budget = discovery::Budget::new(discovery_deadline);
    let (challenge, probe_error) =
        match discovery::probe(&resource_url, discovery_deadline, cancel)? {
            discovery::Probe::Public => {
                return Err("MCP server did not request authentication".into());
            }
            discovery::Probe::Challenge(challenge) => (challenge, None),
            discovery::Probe::Unavailable(error) => (discovery::Challenge::default(), Some(error)),
        };
    if stopped() {
        return Err("login cancelled".into());
    }
    let prm = match discovery::resource_metadata(
        &endpoint,
        &resource_url,
        &challenge,
        &mut budget,
        cancel,
    ) {
        Ok(prm) => prm,
        Err(error) if error == "protected resource metadata unavailable" => {
            return Err(probe_error.unwrap_or(error));
        }
        Err(error) => return Err(error),
    };
    let issuer = prm
        .authorization_servers
        .first()
        .ok_or_else(|| "protected resource metadata omitted authorization servers".to_string())?
        .clone();
    let metadata = discovery::server_metadata(&issuer, &mut budget, cancel)?;
    if stopped() {
        return Err("login cancelled".into());
    }
    let requested_scopes = requested_scopes(&challenge, &prm, &metadata);

    let pending = callback::bind()?;
    let redirect_uri = pending.redirect_uri().to_owned();

    let configured_client = match client_id {
        Some(id) => {
            if !usable_client_id(id) {
                return Err("configured OAuth client_id is unusable".into());
            }
            Some(id.to_owned())
        }
        None => None,
    };
    let registration = match &configured_client {
        Some(_) => None,
        None => {
            let Some(registration_endpoint) = metadata.registration_endpoint.as_ref() else {
                return Err(
                    "authorization server does not support dynamic client registration; configure a client_id"
                        .into(),
                );
            };
            Some(register_client(
                registration_endpoint,
                &redirect_uri,
                discovery_deadline.min(Instant::now() + Duration::from_secs(5)),
                cancel,
            )?)
        }
    };
    let client_id_value = match (&registration, &configured_client) {
        (Some(registration), _) => registration.client_id.clone(),
        (None, Some(id)) => id.clone(),
        (None, None) => return Err("no OAuth client_id available".into()),
    };

    let verifier = crypto::pkce_verifier()?;
    let challenge_value = crypto::pkce_challenge(&verifier);
    let state = crypto::state_value()?;
    let scope_text = requested_scopes.join(" ");
    let authorization_url = build_authorization_url(
        &metadata.authorization_endpoint,
        &client_id_value,
        &redirect_uri,
        &state,
        &challenge_value,
        &resource,
        &scope_text,
    )?;

    if stopped() {
        return Err("login cancelled".into());
    }
    let prompt = LoginPrompt {
        resource: resource.clone(),
        issuer: metadata.issuer.clone(),
        scopes: requested_scopes.clone(),
        url: authorization_url.clone(),
    };
    present(&prompt)?;
    if open_browser {
        let _ = browser::open(&authorization_url);
    }

    let callback_cancelled = || cancelled(cancel) || attempt.cancelled();
    let code = callback::wait(
        pending,
        &state,
        &metadata.issuer,
        metadata.iss_parameter_supported,
        login_deadline,
        &callback_cancelled,
    )?;
    if stopped() {
        return Err("login cancelled".into());
    }

    let form = [
        ("grant_type", "authorization_code"),
        ("code", code.as_str()),
        ("redirect_uri", redirect_uri.as_str()),
        ("client_id", client_id_value.as_str()),
        ("code_verifier", verifier.as_str()),
        ("resource", resource.as_str()),
    ];
    let call_deadline = login_deadline.min(Instant::now() + REQUEST_DEADLINE);
    let response = http::post_form(&metadata.token_endpoint, &form, call_deadline, cancel)
        .map_err(|error| classify_exchange_error(&error, "token exchange"))?;
    if !response.is_success() {
        return Err(rejection(
            "token endpoint rejected the code exchange",
            response.status,
            &response.body,
        ));
    }
    let issued_at = unix_now()?;
    let grant = parse_token_response(&response.body, issued_at)
        .map_err(|failure| token_failure(failure, "token endpoint rejected the code exchange"))?;
    if !requested_scopes.is_empty()
        && let Some(granted) = &grant.scopes
        && granted
            .iter()
            .any(|scope| !requested_scopes.contains(scope))
    {
        return Err("authorization server granted scopes that were not requested".into());
    }
    let scopes = grant.scopes.unwrap_or_else(|| requested_scopes.clone());

    let session = Session {
        access_token: grant.access_token,
        refresh_token: grant.refresh_token,
        token_type: "Bearer".to_owned(),
        expires_at: grant.expires_at,
        issued_at,
        issuer: metadata.issuer,
        resource,
        client_id: client_id_value,
        token_endpoint: metadata.token_endpoint.to_string(),
        scopes,
        registration,
        revocation_endpoint: metadata.revocation_endpoint.map(|url| url.to_string()),
        redirect_uri: Some(redirect_uri),
    };
    Ok(session)
}

/// Initial scope request: the 401 challenge scope when present, otherwise the
/// protected resource's `scopes_supported`, otherwise none. `offline_access`
/// is added only when the authorization server advertises it and a scope set
/// is already being requested.
fn requested_scopes(
    challenge: &discovery::Challenge,
    prm: &discovery::ResourceMetadata,
    metadata: &discovery::ServerMetadata,
) -> Vec<String> {
    let mut scopes = match &challenge.scope {
        Some(list) => list.clone(),
        None => prm.scopes_supported.clone(),
    };
    if !scopes.is_empty()
        && scopes.len() < 64
        && metadata
            .scopes_supported
            .iter()
            .any(|scope| scope == "offline_access")
        && !scopes.iter().any(|scope| scope == "offline_access")
    {
        scopes.push("offline_access".to_owned());
    }
    scopes
}

fn refresh_before(session: &Session, deadline: Instant) -> Result<Session, String> {
    validate_fields(session)?;
    let bound = Endpoint::parse(&session.resource)
        .map_err(|_| "stored OAuth session has an invalid resource".to_string())?;
    if !urls::same_resource(&session.resource, &resource_of(&bound)) {
        return Err("stored OAuth session is bound to a different resource".into());
    }
    let Some(refresh_token) = session.refresh_token.as_deref() else {
        return Err("OAuth session has no refresh token".into());
    };
    let token_endpoint = urls::endpoint_url(&session.token_endpoint)
        .map_err(|_| "stored OAuth session has an invalid token endpoint".to_string())?;
    let cancel = AtomicBool::new(false);
    let form = [
        ("grant_type", "refresh_token"),
        ("refresh_token", refresh_token),
        ("client_id", session.client_id.as_str()),
        ("resource", session.resource.as_str()),
    ];
    let response = http::post_form(&token_endpoint, &form, deadline, &cancel)
        .map_err(|error| classify_exchange_error(&error, "refresh"))?;
    if !response.is_success() {
        return Err(rejection(
            "refresh rejected",
            response.status,
            &response.body,
        ));
    }
    let issued_at = unix_now()?;
    let grant = parse_token_response(&response.body, issued_at)
        .map_err(|failure| token_failure(failure, "refresh rejected"))?;
    if let Some(scopes) = &grant.scopes
        && !session.scopes.is_empty()
        && scopes.iter().any(|scope| !session.scopes.contains(scope))
    {
        return Err("refresh granted scopes beyond the stored session".into());
    }
    let next = Session {
        access_token: grant.access_token,
        refresh_token: grant
            .refresh_token
            .or_else(|| session.refresh_token.clone()),
        token_type: "Bearer".to_owned(),
        expires_at: grant.expires_at,
        issued_at,
        issuer: session.issuer.clone(),
        resource: session.resource.clone(),
        client_id: session.client_id.clone(),
        token_endpoint: session.token_endpoint.clone(),
        scopes: grant.scopes.unwrap_or_else(|| session.scopes.clone()),
        registration: session.registration.clone(),
        revocation_endpoint: session.revocation_endpoint.clone(),
        redirect_uri: session.redirect_uri.clone(),
    };
    validate_fields(&next)?;
    Ok(next)
}

fn revoke_before(session: &Session, deadline: Instant) -> Result<(), String> {
    validate_fields(session)?;
    let Some(revocation_endpoint) = session.revocation_endpoint.as_deref() else {
        return Ok(());
    };
    let url = urls::endpoint_url(revocation_endpoint)
        .map_err(|_| "stored OAuth session has an invalid revocation endpoint".to_string())?;
    let cancel = AtomicBool::new(false);
    if let Some(refresh_token) = session.refresh_token.as_deref() {
        revoke_one(
            &url,
            &session.client_id,
            refresh_token,
            "refresh_token",
            deadline,
            &cancel,
        )?;
    }
    revoke_one(
        &url,
        &session.client_id,
        &session.access_token,
        "access_token",
        deadline,
        &cancel,
    )
}

fn revoke_one(
    url: &Url,
    client_id: &str,
    token: &str,
    hint: &str,
    deadline: Instant,
    cancel: &AtomicBool,
) -> Result<(), String> {
    let form = [
        ("token", token),
        ("token_type_hint", hint),
        ("client_id", client_id),
    ];
    match http::post_form(url, &form, deadline, cancel) {
        Ok(response) if response.is_success() => Ok(()),
        // 404 is not an OAuth error answer; treat the token as already gone.
        Ok(response) if response.status == 404 => Ok(()),
        Ok(response) => {
            let code = register::oauth_error_code(&response.body);
            match code.as_deref() {
                // Already-invalid or unsupported token types are idempotent
                // success for a best-effort logout.
                Some("invalid_grant") | Some("unsupported_token_type") => Ok(()),
                Some(code) => Err(format!("revocation rejected: {code}")),
                None => Err(format!("revocation rejected: HTTP {}", response.status)),
            }
        }
        Err(error) => Err(classify_exchange_error(&error, "revocation")),
    }
}

fn cancelled(cancel: &AtomicBool) -> bool {
    cancel.load(Ordering::Acquire)
}

fn unix_now() -> Result<u64, String> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .map_err(|_| "system clock is before the Unix epoch".to_string())
}

fn build_authorization_url(
    base: &Url,
    client_id: &str,
    redirect_uri: &str,
    state: &str,
    challenge: &str,
    resource: &str,
    scope: &str,
) -> Result<String, String> {
    let mut url = base.clone();
    {
        let mut pairs = url.query_pairs_mut();
        pairs.append_pair("response_type", "code");
        pairs.append_pair("client_id", client_id);
        pairs.append_pair("redirect_uri", redirect_uri);
        pairs.append_pair("state", state);
        pairs.append_pair("code_challenge", challenge);
        pairs.append_pair("code_challenge_method", "S256");
        pairs.append_pair("resource", resource);
        if !scope.is_empty() {
            pairs.append_pair("scope", scope);
        }
    }
    let text = url.to_string();
    if text.is_empty() || text.len() > 8192 || !text.bytes().all(|b| (0x21..=0x7e).contains(&b)) {
        return Err("could not build a displayable authorization URL".into());
    }
    Ok(text)
}

fn classify_exchange_error(error: &str, what: &str) -> String {
    match error {
        "operation cancelled" => "login cancelled".to_string(),
        "request timed out" => format!("{what} timed out"),
        _ => format!("{what} request failed"),
    }
}

fn rejection(prefix: &str, status: u16, body: &[u8]) -> String {
    match register::oauth_error_code(body) {
        Some(code) => format!("{prefix}: {code}"),
        None => format!("{prefix}: HTTP {status}"),
    }
}

#[derive(Debug)]
enum TokenFailure {
    Rejected(Option<String>),
    Invalid(&'static str),
}

fn token_failure(failure: TokenFailure, prefix: &str) -> String {
    match failure {
        TokenFailure::Rejected(Some(code)) => format!("{prefix}: {code}"),
        TokenFailure::Rejected(None) => prefix.to_owned(),
        TokenFailure::Invalid(message) => message.to_owned(),
    }
}

struct TokenGrant {
    access_token: String,
    refresh_token: Option<String>,
    expires_at: Option<u64>,
    scopes: Option<Vec<String>>,
}

impl fmt::Debug for TokenGrant {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("TokenGrant")
            .field("access_token", &"<redacted>")
            .field(
                "refresh_token",
                &self.refresh_token.as_ref().map(|_| "<redacted>"),
            )
            .field("expires_at", &self.expires_at)
            .field("scopes", &self.scopes)
            .finish()
    }
}

fn parse_token_response(body: &[u8], issued_at: u64) -> Result<TokenGrant, TokenFailure> {
    let value: serde_json::Value = serde_json::from_slice(body)
        .map_err(|_| TokenFailure::Invalid("OAuth token response was not valid JSON"))?;
    let object = value.as_object().ok_or(TokenFailure::Invalid(
        "OAuth token response was not a JSON object",
    ))?;
    if let Some(error) = object.get("error") {
        let code = error.as_str().map(crypto::error_code);
        return Err(TokenFailure::Rejected(code));
    }
    let access_token = object
        .get("access_token")
        .and_then(serde_json::Value::as_str)
        .ok_or(TokenFailure::Invalid(
            "OAuth token response omitted an access token",
        ))?;
    if !usable_access_token(access_token) {
        return Err(TokenFailure::Invalid(
            "OAuth token response contained an unusable access token",
        ));
    }
    let token_type = object
        .get("token_type")
        .and_then(serde_json::Value::as_str)
        .ok_or(TokenFailure::Invalid(
            "OAuth token response omitted the token type",
        ))?;
    if !token_type.eq_ignore_ascii_case("bearer") {
        return Err(TokenFailure::Invalid(
            "OAuth token response did not declare Bearer tokens",
        ));
    }
    let expires_at = match object.get("expires_in") {
        None | Some(serde_json::Value::Null) => None,
        Some(value) => {
            let seconds = value.as_u64().ok_or(TokenFailure::Invalid(
                "OAuth token response had an invalid lifetime",
            ))?;
            if seconds > MAX_TOKEN_LIFETIME {
                return Err(TokenFailure::Invalid(
                    "OAuth token response had an implausible lifetime",
                ));
            }
            Some(issued_at.saturating_add(seconds))
        }
    };
    let refresh_token = match object.get("refresh_token") {
        None | Some(serde_json::Value::Null) => None,
        Some(value) => {
            let text = value.as_str().ok_or(TokenFailure::Invalid(
                "OAuth token response contained an invalid refresh token",
            ))?;
            if !usable_refresh_token(text) {
                return Err(TokenFailure::Invalid(
                    "OAuth token response contained an unusable refresh token",
                ));
            }
            Some(text.to_owned())
        }
    };
    let scopes = match object.get("scope") {
        None | Some(serde_json::Value::Null) => None,
        Some(value) => {
            let text = value.as_str().ok_or(TokenFailure::Invalid(
                "OAuth token response contained an invalid scope",
            ))?;
            Some(parse_scopes(text)?)
        }
    };
    Ok(TokenGrant {
        access_token: access_token.to_owned(),
        refresh_token,
        expires_at,
        scopes,
    })
}

fn parse_scopes(text: &str) -> Result<Vec<String>, TokenFailure> {
    let mut scopes = Vec::new();
    for token in text.split_whitespace() {
        if token.is_empty() || token.len() > 256 {
            return Err(TokenFailure::Invalid(
                "OAuth token response contained an invalid scope",
            ));
        }
        if !scopes.iter().any(|existing| existing == token) {
            if scopes.len() >= 64 {
                return Err(TokenFailure::Invalid(
                    "OAuth token response contained too many scopes",
                ));
            }
            scopes.push(token.to_owned());
        }
    }
    Ok(scopes)
}
/// True when `text` is exactly the loopback redirect URI shape this client
/// registers: `http://127.0.0.1:<port>/callback`.
fn valid_loopback_redirect(text: &str) -> bool {
    let Some(rest) = text.strip_prefix("http://127.0.0.1:") else {
        return false;
    };
    let Some(port) = rest.strip_suffix("/callback") else {
        return false;
    };
    port.parse::<u16>().is_ok_and(|port| port != 0)
}

fn validate_fields(session: &Session) -> Result<(), String> {
    if !usable_access_token(&session.access_token) {
        return Err("stored OAuth session has an unusable access token".into());
    }
    if let Some(refresh_token) = &session.refresh_token
        && !usable_refresh_token(refresh_token)
    {
        return Err("stored OAuth session has an unusable refresh token".into());
    }
    if session.token_type != "Bearer" {
        return Err("stored OAuth session is not a Bearer token".into());
    }
    if !usable_client_id(&session.client_id) {
        return Err("stored OAuth session has an unusable client identifier".into());
    }
    if session.issued_at == 0 {
        return Err("stored OAuth session is missing an issue time".into());
    }
    if let Ok(now) = unix_now()
        && session.issued_at > now.saturating_add(CLOCK_SKEW)
    {
        return Err("stored OAuth session has an implausible issue time".into());
    }
    if let Some(expires_at) = session.expires_at {
        if expires_at < session.issued_at {
            return Err("stored OAuth session has an invalid expiry".into());
        }
        if expires_at
            > session
                .issued_at
                .saturating_add(MAX_TOKEN_LIFETIME + CLOCK_SKEW)
        {
            return Err("stored OAuth session has an implausible expiry".into());
        }
    }
    urls::endpoint_url(&session.issuer)
        .map_err(|_| "stored OAuth session has an invalid issuer".to_string())?;
    let resource_endpoint = Endpoint::parse(&session.resource)
        .map_err(|_| "stored OAuth session has an invalid resource".to_string())?;
    if !urls::same_resource(&session.resource, &resource_of(&resource_endpoint)) {
        return Err("stored OAuth session has an invalid resource".into());
    }
    urls::endpoint_url(&session.token_endpoint)
        .map_err(|_| "stored OAuth session has an invalid token endpoint".to_string())?;
    if let Some(revocation_endpoint) = &session.revocation_endpoint
        && urls::endpoint_url(revocation_endpoint).is_err()
    {
        return Err("stored OAuth session has an invalid revocation endpoint".into());
    }
    if let Some(redirect_uri) = &session.redirect_uri
        && !valid_loopback_redirect(redirect_uri)
    {
        return Err("stored OAuth session has an invalid redirect URI".into());
    }
    if session.scopes.len() > 64 {
        return Err("stored OAuth session has too many scopes".into());
    }
    for scope in &session.scopes {
        if scope.is_empty()
            || scope.len() > 256
            || !scope.bytes().all(|b| (0x21..=0x7e).contains(&b))
        {
            return Err("stored OAuth session has an invalid scope".into());
        }
    }
    if let Some(registration) = &session.registration {
        if !usable_client_id(&registration.client_id) {
            return Err("stored OAuth session has an invalid registration".into());
        }
        if registration.client_id != session.client_id {
            return Err("stored OAuth session registration does not match its client".into());
        }
        if let Some(endpoint) = &registration.registration_endpoint
            && urls::endpoint_url(endpoint).is_err()
        {
            return Err("stored OAuth session has an invalid registration endpoint".into());
        }
        if let Some(token) = &registration.registration_access_token
            && !usable_access_token(token)
        {
            return Err("stored OAuth session has an invalid registration token".into());
        }
        if let Some(secret) = &registration.client_secret
            && !usable_access_token(secret)
        {
            return Err("stored OAuth session has an invalid registration secret".into());
        }
    }
    Ok(())
}
