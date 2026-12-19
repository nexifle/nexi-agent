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
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use crypto::{usable_access_token, usable_client_id, usable_refresh_token};
use register::Registration;
use reqwest::Url;
use reqwest::header::{AUTHORIZATION, HeaderMap, HeaderValue};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Receiver;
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
    /// Token-endpoint client authentication method (`none`,
    /// `client_secret_basic`, or `client_secret_post`). Secrets are never stored.
    #[serde(default)]
    pub(crate) auth_method: Option<String>,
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
            .field("auth_method", &self.auth_method)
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

/// Events emitted during an interactive OAuth sign-in.
#[derive(Clone, Debug)]
pub(crate) enum LoginEvent {
    /// Discovered resource, issuer, scopes and authorization URL to display.
    Prompt(LoginPrompt),
    /// Outcome of attempting to launch the system browser.
    Browser { attempted: bool, opened: bool },
}

/// Options controlling an interactive OAuth sign-in.
pub(crate) struct LoginOptions {
    pub client_id: Option<String>,
    pub client_secret: Option<String>,
    pub scopes: Vec<String>,
    pub callback_port: Option<u16>,
    pub login_timeout: Duration,
    pub open_browser: bool,
    pub manual_callback: Option<Receiver<String>>,
}

impl Default for LoginOptions {
    fn default() -> Self {
        Self {
            client_id: None,
            client_secret: None,
            scopes: Vec::new(),
            callback_port: None,
            login_timeout: LOGIN_DEADLINE,
            open_browser: true,
            manual_callback: None,
        }
    }
}

impl fmt::Debug for LoginOptions {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("LoginOptions")
            .field("client_id", &self.client_id)
            .field(
                "client_secret",
                &self.client_secret.as_ref().map(|_| "<redacted>"),
            )
            .field("scopes", &self.scopes)
            .field("callback_port", &self.callback_port)
            .field("login_timeout", &self.login_timeout)
            .field("open_browser", &self.open_browser)
            .field("manual_callback", &self.manual_callback.is_some())
            .finish()
    }
}

/// Classification of a failed OAuth refresh request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum RefreshError {
    /// Explicit authorization-server refusal (`invalid_grant`, etc.) or invalid
    /// stored session: the stored grant should be cleared.
    Terminal(String),
    /// Network, timeout, 429, 5xx, cancellation, or unexpected failure: keep
    /// the stored grant so a transient hiccup does not force re-login.
    Transient(String),
}

impl RefreshError {
    pub(crate) fn message(&self) -> &str {
        match self {
            Self::Terminal(message) | Self::Transient(message) => message,
        }
    }
}

impl fmt::Display for RefreshError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.message())
    }
}

impl std::error::Error for RefreshError {}

/// Interactive sign-in for an MCP server URL using explicit [`LoginOptions`].
pub(crate) fn login_with_options(
    url: &str,
    options: LoginOptions,
    on_event: &mut dyn FnMut(LoginEvent) -> Result<(), String>,
    cancel: &AtomicBool,
) -> Result<Session, String> {
    login_inner(url, options, on_event, cancel, register::register)
}

/// Refresh an existing session and classify terminal vs transient failures.
pub(crate) fn refresh_classified(
    session: &Session,
    client_secret: Option<&str>,
    cancel: &AtomicBool,
) -> Result<Session, RefreshError> {
    refresh_before(
        session,
        client_secret,
        Instant::now() + REQUEST_DEADLINE,
        cancel,
    )
}

/// Refresh an existing session. Returns a new session; the caller persists it.
#[cfg(test)]
pub(crate) fn refresh(session: &Session) -> Result<Session, String> {
    refresh_classified(session, None, &AtomicBool::new(false))
        .map_err(|error| error.message().to_owned())
}

/// Revoke the session's tokens using an optional client secret and cancel flag.
pub(crate) fn revoke_with_secret(
    session: &Session,
    client_secret: Option<&str>,
    cancel: &AtomicBool,
) -> Result<(), String> {
    revoke_before(
        session,
        client_secret,
        Instant::now() + REVOKE_DEADLINE,
        cancel,
    )
}

/// Revoke the session's tokens at the server's revocation endpoint.
///
/// Idempotent and best effort: an already-invalid token, an `unsupported_token_type`
/// answer or a missing revocation endpoint counts as success, because deleting
/// the local record is the security boundary. Network and other server errors
/// are reported so the caller can note them, but never keep the local tokens.
#[cfg(test)]
pub(crate) fn revoke(session: &Session) -> Result<(), String> {
    revoke_with_secret(session, None, &AtomicBool::new(false))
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

/// Remote OAuth traffic requires HTTPS; explicit numeric loopback may use plain
/// HTTP for local development and loopback testing.
fn require_secure_endpoint(endpoint: &Endpoint) -> Result<(), String> {
    if endpoint.scheme == Scheme::Https || endpoint.loopback {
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

    fn flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.flag)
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

type RegisterFn = fn(&Url, &str, bool, Instant, &AtomicBool) -> Result<Registration, String>;

fn usable_client_secret(secret: &str) -> bool {
    !secret.is_empty()
        && secret.len() <= crypto::MAX_ACCESS_TOKEN_BYTES
        && secret.bytes().all(|byte| (0x20..=0x7e).contains(&byte))
}

type ClientAuth = (HeaderMap, Vec<(&'static str, String)>);

fn build_client_auth(
    auth_method: &str,
    client_id: &str,
    client_secret: Option<&str>,
) -> Result<ClientAuth, String> {
    match auth_method {
        "none" => Ok((HeaderMap::new(), vec![("client_id", client_id.to_owned())])),
        "client_secret_basic" => {
            let Some(secret) = client_secret else {
                return Err("OAuth client_secret is required for client_secret_basic".into());
            };
            if !usable_client_secret(secret) {
                return Err("configured OAuth client_secret is unusable".into());
            }
            let encoded_id = http::form_encode_component(client_id);
            let encoded_secret = http::form_encode_component(secret);
            let credentials = STANDARD.encode(format!("{encoded_id}:{encoded_secret}").as_bytes());
            let mut value =
                HeaderValue::from_str(&format!("Basic {credentials}")).map_err(|_| {
                    "configured OAuth client credentials are not header-safe".to_string()
                })?;
            value.set_sensitive(true);
            let mut headers = HeaderMap::new();
            let _ = headers.insert(AUTHORIZATION, value);
            Ok((headers, Vec::new()))
        }
        "client_secret_post" => {
            let Some(secret) = client_secret else {
                return Err("OAuth client_secret is required for client_secret_post".into());
            };
            if !usable_client_secret(secret) {
                return Err("configured OAuth client_secret is unusable".into());
            }
            Ok((
                HeaderMap::new(),
                vec![
                    ("client_id", client_id.to_owned()),
                    ("client_secret", secret.to_owned()),
                ],
            ))
        }
        _ => Err("unsupported OAuth token endpoint authentication method".into()),
    }
}

fn login_inner(
    url: &str,
    options: LoginOptions,
    on_event: &mut dyn FnMut(LoginEvent) -> Result<(), String>,
    cancel: &AtomicBool,
    register_client: RegisterFn,
) -> Result<Session, String> {
    if cancelled(cancel) {
        return Err("login cancelled".into());
    }
    let endpoint = Endpoint::parse(url).map_err(|_| "invalid MCP server URL".to_string())?;
    require_secure_endpoint(&endpoint)?;
    if options.client_secret.is_some() && options.client_id.is_none() {
        return Err("configured OAuth client_secret requires a client_id".into());
    }
    if let Some(secret) = options.client_secret.as_deref()
        && !usable_client_secret(secret)
    {
        return Err("configured OAuth client_secret is unusable".into());
    }
    let configured_client = match options.client_id.as_deref() {
        Some(id) => {
            if !usable_client_id(id) {
                return Err("configured OAuth client_id is unusable".into());
            }
            Some(id.to_owned())
        }
        None => None,
    };
    let resource = resource_of(&endpoint);
    let attempt = Attempt::begin(&resource);
    let combined = attempt.flag();
    if cancelled(cancel) {
        combined.store(true, Ordering::Release);
        return Err("login cancelled".into());
    }
    let done = AtomicBool::new(false);
    std::thread::scope(|scope| {
        let forward = Arc::clone(&combined);
        let done_ref = &done;
        scope.spawn(move || {
            while !done_ref.load(Ordering::Acquire) {
                if cancelled(cancel) {
                    forward.store(true, Ordering::Release);
                    break;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        });
        let result = login_body(
            &endpoint,
            resource,
            configured_client,
            options,
            on_event,
            combined.as_ref(),
            register_client,
        );
        done.store(true, Ordering::Release);
        result
    })
}

fn login_body(
    endpoint: &Endpoint,
    resource: String,
    configured_client: Option<String>,
    options: LoginOptions,
    on_event: &mut dyn FnMut(LoginEvent) -> Result<(), String>,
    cancel: &AtomicBool,
    register_client: RegisterFn,
) -> Result<Session, String> {
    let allow_loopback_http = endpoint.scheme == Scheme::Http && endpoint.loopback;
    let resource_url = Url::parse(&resource).map_err(|_| "invalid MCP server URL".to_string())?;
    let limit = options.login_timeout;
    let login_deadline = Instant::now() + limit;
    let discovery_deadline = Instant::now() + DISCOVERY_DEADLINE.min(limit);

    let mut budget = discovery::Budget::new(discovery_deadline);
    let (challenge, probe_error) =
        match discovery::probe(&resource_url, discovery_deadline, cancel)? {
            discovery::Probe::Public => {
                return Err("MCP server did not request authentication".into());
            }
            discovery::Probe::Challenge(challenge) => (challenge, None),
            discovery::Probe::Unavailable(error) => (discovery::Challenge::default(), Some(error)),
        };
    if cancelled(cancel) {
        return Err("login cancelled".into());
    }
    let (issuers, prm_scopes, used_origin_fallback, prm_error) = match discovery::resource_metadata(
        endpoint,
        &resource_url,
        &challenge,
        &mut budget,
        cancel,
    ) {
        Ok(prm) => (prm.authorization_servers, prm.scopes_supported, false, None),
        Err(discovery::DiscoveryError::Invalid(error)) => return Err(error),
        Err(discovery::DiscoveryError::Unavailable(error)) => (
            vec![urls::origin_issuer(endpoint)],
            Vec::new(),
            true,
            Some(error),
        ),
    };
    let has_secret = options.client_secret.is_some();
    let mut selected: Option<(discovery::ServerMetadata, &'static str)> = None;
    let mut last_as_error: Option<String> = None;
    for issuer in &issuers {
        if cancelled(cancel) {
            return Err("login cancelled".into());
        }
        match discovery::server_metadata(issuer, allow_loopback_http, &mut budget, cancel) {
            Ok(metadata) => match metadata.select_auth_method(has_secret) {
                Ok(method) => {
                    selected = Some((metadata, method));
                    break;
                }
                Err(error) => {
                    last_as_error = Some(error);
                }
            },
            Err(error) if error == "login cancelled" => return Err(error),
            Err(error) => {
                last_as_error = Some(error);
            }
        }
    }
    let Some((metadata, auth_method)) = selected else {
        if used_origin_fallback && let Some(error) = probe_error {
            return Err(error);
        }
        return Err(last_as_error
            .or(prm_error)
            .unwrap_or_else(|| "authorization server metadata unavailable".to_string()));
    };
    if cancelled(cancel) {
        return Err("login cancelled".into());
    }
    let requested_scopes = requested_scopes(&options.scopes, &challenge, &prm_scopes, &metadata);

    let pending = callback::bind_port(options.callback_port)?;
    let redirect_uri = pending.redirect_uri().to_owned();

    let registration = match &configured_client {
        Some(_) => None,
        None => {
            let Some(registration_endpoint) = metadata.registration_endpoint.as_ref() else {
                return Err(
                    "authorization server does not support dynamic client registration; configure a client_id"
                        .into(),
                );
            };
            let reg_deadline = login_deadline.min(Instant::now() + REQUEST_DEADLINE);
            Some(register_client(
                registration_endpoint,
                &redirect_uri,
                metadata.supports_refresh_token(),
                reg_deadline,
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

    if cancelled(cancel) {
        return Err("login cancelled".into());
    }
    let prompt = LoginPrompt {
        resource: resource.clone(),
        issuer: metadata.issuer.clone(),
        scopes: requested_scopes.clone(),
        url: authorization_url.clone(),
    };
    on_event(LoginEvent::Prompt(prompt))?;
    let attempted = browser::should_open(options.open_browser);
    let opened = if attempted {
        browser::open(&authorization_url)
    } else {
        false
    };
    on_event(LoginEvent::Browser { attempted, opened })?;

    let callback_cancelled = || cancelled(cancel);
    let code = callback::wait(
        pending,
        &state,
        &metadata.issuer,
        metadata.iss_parameter_supported,
        login_deadline,
        options.manual_callback.as_ref(),
        &callback_cancelled,
    )?;
    if cancelled(cancel) {
        return Err("login cancelled".into());
    }

    let (auth_headers, auth_form) = build_client_auth(
        auth_method,
        &client_id_value,
        options.client_secret.as_deref(),
    )?;
    let mut owned_form: Vec<(&str, String)> = vec![
        ("grant_type", "authorization_code".to_owned()),
        ("code", code),
        ("redirect_uri", redirect_uri.clone()),
        ("code_verifier", verifier),
        ("resource", resource.clone()),
    ];
    owned_form.extend(auth_form);
    let form: Vec<(&str, &str)> = owned_form.iter().map(|(k, v)| (*k, v.as_str())).collect();
    let call_deadline = login_deadline.min(Instant::now() + REQUEST_DEADLINE);
    let response = http::post_form_with_headers(
        &metadata.token_endpoint,
        &form,
        auth_headers,
        call_deadline,
        cancel,
    )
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
        auth_method: Some(auth_method.to_owned()),
    };
    Ok(session)
}

/// Initial scope request: when configured scopes and/or a 401 challenge scope
/// are present, merge them (configured first, deduplicated); otherwise use the
/// protected resource's `scopes_supported`; otherwise omit `scope`.
/// `offline_access` is appended only when the authorization server advertises
/// it and a scope set is already being requested.
fn requested_scopes(
    configured: &[String],
    challenge: &discovery::Challenge,
    prm_scopes: &[String],
    metadata: &discovery::ServerMetadata,
) -> Vec<String> {
    let mut scopes = Vec::new();
    let push_unique = |list: &mut Vec<String>, items: &[String]| {
        for item in items {
            if list.len() >= 64 {
                break;
            }
            if !item.is_empty() && !list.iter().any(|existing| existing == item) {
                list.push(item.clone());
            }
        }
    };
    let challenge_scopes = challenge.scope.as_deref().unwrap_or(&[]);
    if !configured.is_empty() || !challenge_scopes.is_empty() {
        push_unique(&mut scopes, configured);
        push_unique(&mut scopes, challenge_scopes);
    } else {
        push_unique(&mut scopes, prm_scopes);
    }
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

fn is_terminal_refresh_code(code: Option<&str>) -> bool {
    matches!(
        code,
        Some("invalid_grant" | "invalid_client" | "unauthorized_client" | "invalid_refresh_token")
    )
}

fn refresh_before(
    session: &Session,
    client_secret: Option<&str>,
    deadline: Instant,
    cancel: &AtomicBool,
) -> Result<Session, RefreshError> {
    if cancelled(cancel) {
        return Err(RefreshError::Transient("refresh cancelled".into()));
    }
    validate_fields(session).map_err(RefreshError::Terminal)?;
    let bound = Endpoint::parse(&session.resource).map_err(|_| {
        RefreshError::Terminal("stored OAuth session has an invalid resource".into())
    })?;
    if !urls::same_resource(&session.resource, &resource_of(&bound)) {
        return Err(RefreshError::Terminal(
            "stored OAuth session is bound to a different resource".into(),
        ));
    }
    let Some(refresh_token) = session.refresh_token.as_deref() else {
        return Err(RefreshError::Terminal(
            "OAuth session has no refresh token".into(),
        ));
    };
    let token_endpoint = urls::endpoint_url(&session.token_endpoint).map_err(|_| {
        RefreshError::Terminal("stored OAuth session has an invalid token endpoint".into())
    })?;
    let auth_method = session
        .auth_method
        .as_deref()
        .unwrap_or(if client_secret.is_some() {
            "client_secret_basic"
        } else {
            "none"
        });
    let (auth_headers, auth_form) =
        build_client_auth(auth_method, &session.client_id, client_secret)
            .map_err(RefreshError::Transient)?;
    let mut owned_form: Vec<(&str, String)> = vec![
        ("grant_type", "refresh_token".to_owned()),
        ("refresh_token", refresh_token.to_owned()),
        ("resource", session.resource.clone()),
    ];
    owned_form.extend(auth_form);
    let form: Vec<(&str, &str)> = owned_form.iter().map(|(k, v)| (*k, v.as_str())).collect();
    let response =
        http::post_form_with_headers(&token_endpoint, &form, auth_headers, deadline, cancel)
            .map_err(|error| {
                if error == "operation cancelled" {
                    RefreshError::Transient("refresh cancelled".into())
                } else {
                    RefreshError::Transient(classify_exchange_error(&error, "refresh"))
                }
            })?;
    if !response.is_success() {
        let code = register::oauth_error_code(&response.body);
        let message = rejection("refresh rejected", response.status, &response.body);
        if response.status != 429
            && (400..500).contains(&response.status)
            && is_terminal_refresh_code(code.as_deref())
        {
            return Err(RefreshError::Terminal(message));
        }
        return Err(RefreshError::Transient(message));
    }
    let issued_at = unix_now().map_err(RefreshError::Transient)?;
    let grant = parse_token_response(&response.body, issued_at).map_err(|failure| {
        let terminal = matches!(
            &failure,
            TokenFailure::Rejected(code) if is_terminal_refresh_code(code.as_deref())
        );
        let message = token_failure(failure, "refresh rejected");
        if terminal {
            RefreshError::Terminal(message)
        } else {
            RefreshError::Transient(message)
        }
    })?;
    if let Some(scopes) = &grant.scopes
        && !session.scopes.is_empty()
        && scopes.iter().any(|scope| !session.scopes.contains(scope))
    {
        return Err(RefreshError::Terminal(
            "refresh granted scopes beyond the stored session".into(),
        ));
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
        auth_method: session
            .auth_method
            .clone()
            .or_else(|| Some(auth_method.to_owned())),
    };
    validate_fields(&next).map_err(RefreshError::Transient)?;
    Ok(next)
}

fn revoke_before(
    session: &Session,
    client_secret: Option<&str>,
    deadline: Instant,
    cancel: &AtomicBool,
) -> Result<(), String> {
    if cancelled(cancel) {
        return Err("revocation cancelled".into());
    }
    validate_fields(session)?;
    let Some(revocation_endpoint) = session.revocation_endpoint.as_deref() else {
        return Ok(());
    };
    let url = urls::endpoint_url(revocation_endpoint)
        .map_err(|_| "stored OAuth session has an invalid revocation endpoint".to_string())?;
    let auth_method = session
        .auth_method
        .as_deref()
        .unwrap_or(if client_secret.is_some() {
            "client_secret_basic"
        } else {
            "none"
        });
    if let Some(refresh_token) = session.refresh_token.as_deref() {
        revoke_one(
            &url,
            auth_method,
            &session.client_id,
            client_secret,
            refresh_token,
            "refresh_token",
            deadline,
            cancel,
        )?;
    }
    revoke_one(
        &url,
        auth_method,
        &session.client_id,
        client_secret,
        &session.access_token,
        "access_token",
        deadline,
        cancel,
    )
}

#[allow(clippy::too_many_arguments)]
fn revoke_one(
    url: &Url,
    auth_method: &str,
    client_id: &str,
    client_secret: Option<&str>,
    token: &str,
    hint: &str,
    deadline: Instant,
    cancel: &AtomicBool,
) -> Result<(), String> {
    let (auth_headers, auth_form) = build_client_auth(auth_method, client_id, client_secret)?;
    let mut owned_form: Vec<(&str, String)> = vec![
        ("token", token.to_owned()),
        ("token_type_hint", hint.to_owned()),
    ];
    owned_form.extend(auth_form);
    let form: Vec<(&str, &str)> = owned_form.iter().map(|(k, v)| (*k, v.as_str())).collect();
    match http::post_form_with_headers(url, &form, auth_headers, deadline, cancel) {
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
        "operation cancelled" => {
            if what == "token exchange" {
                "login cancelled".to_string()
            } else {
                format!("{what} cancelled")
            }
        }
        "request timed out" => format!("{what} timed out"),
        other => format!("{what} request failed: {other}"),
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
        Some(value) => Some(issued_at.saturating_add(parse_expires_in(value)?)),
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

fn parse_expires_in(value: &serde_json::Value) -> Result<u64, TokenFailure> {
    let seconds = match value {
        serde_json::Value::Number(number) => {
            if let Some(secs) = number.as_u64() {
                secs
            } else if let Some(float) = number.as_f64() {
                if !float.is_finite() || float < 0.0 || float.fract() != 0.0 {
                    return Err(TokenFailure::Invalid(
                        "OAuth token response had an invalid lifetime",
                    ));
                }
                if float > MAX_TOKEN_LIFETIME as f64 {
                    return Err(TokenFailure::Invalid(
                        "OAuth token response had an implausible lifetime",
                    ));
                }
                float as u64
            } else {
                return Err(TokenFailure::Invalid(
                    "OAuth token response had an invalid lifetime",
                ));
            }
        }
        serde_json::Value::String(text) => {
            if text.is_empty() || !text.bytes().all(|byte| byte.is_ascii_digit()) {
                return Err(TokenFailure::Invalid(
                    "OAuth token response had an invalid lifetime",
                ));
            }
            text.parse::<u64>().map_err(|_| {
                TokenFailure::Invalid("OAuth token response had an implausible lifetime")
            })?
        }
        _ => {
            return Err(TokenFailure::Invalid(
                "OAuth token response had an invalid lifetime",
            ));
        }
    };
    if seconds > MAX_TOKEN_LIFETIME {
        return Err(TokenFailure::Invalid(
            "OAuth token response had an implausible lifetime",
        ));
    }
    Ok(seconds)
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
    let resource_endpoint = Endpoint::parse(&session.resource)
        .map_err(|_| "stored OAuth session has an invalid resource".to_string())?;
    if !urls::same_resource(&session.resource, &resource_of(&resource_endpoint)) {
        return Err("stored OAuth session has an invalid resource".into());
    }
    let allow_loopback_http =
        resource_endpoint.scheme == Scheme::Http && resource_endpoint.loopback;
    let issuer = urls::endpoint_url(&session.issuer)
        .map_err(|_| "stored OAuth session has an invalid issuer".to_string())?;
    if issuer.scheme() == "http" && !allow_loopback_http {
        return Err("stored OAuth session has an invalid issuer".into());
    }
    let token_endpoint = urls::endpoint_url(&session.token_endpoint)
        .map_err(|_| "stored OAuth session has an invalid token endpoint".to_string())?;
    if token_endpoint.scheme() == "http" && !allow_loopback_http {
        return Err("stored OAuth session has an invalid token endpoint".into());
    }
    if let Some(revocation_endpoint) = &session.revocation_endpoint {
        let parsed = urls::endpoint_url(revocation_endpoint)
            .map_err(|_| "stored OAuth session has an invalid revocation endpoint".to_string())?;
        if parsed.scheme() == "http" && !allow_loopback_http {
            return Err("stored OAuth session has an invalid revocation endpoint".into());
        }
    }
    if let Some(method) = &session.auth_method
        && !matches!(
            method.as_str(),
            "none" | "client_secret_basic" | "client_secret_post"
        )
    {
        return Err("stored OAuth session has an invalid authentication method".into());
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
