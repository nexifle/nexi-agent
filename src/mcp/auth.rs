//! Shared HTTP credential management for MCP servers.
//!
//! Stored bearer tokens, native OAuth sessions and `@stored` HTTP headers live
//! in the configured credential store (`credentials`, either OS keyring or a
//! private `0600` JSON file). This module owns opaque vault keys, versioned
//! record envelopes, exact reviewed config binding, two-lock cross-process
//! serialization (`store.lock` for short metadata/record updates, per-key
//! `refresh-*.lock` across OAuth network refresh), and the non-secret
//! `state.json` epoch/index cache.
//!
//! Invariants:
//! - No secret ever appears in an error message, key, state file or log.
//! - Every use re-validates the stored binding (name, canonical endpoint,
//!   profile, OAuth resource/client). Anything else fails closed.
//! - No lock is held while the OAuth browser flow runs, and `store.lock` is
//!   never held across an OAuth network refresh or revocation.
//! - Refresh rotation replaces the stored session in place and keeps the grant
//!   epoch; login, logout, purge and terminal refresh rejection change the
//!   grant epoch.

use crate::mcp::credentials::{self, Location, StoreGuard};
use crate::mcp::oauth::{self, LoginEvent, LoginOptions, RefreshError, Session};
use crate::mcp::store::{self, Auth, Http, MAX_SECRET_BYTES, Scheme, Server, Store};
use crate::platform::PrivateMode;
#[cfg(windows)]
use crate::windows::fs_ops as platform_fs;
#[cfg(windows)]
use crate::windows::fs_ops::{AtFlags, Mode, OFlags};
#[cfg(unix)]
use rustix::fs as platform_fs;
#[cfg(unix)]
use rustix::fs::{AtFlags, Mode, OFlags};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fmt;
use std::fs::{self, File};
use std::io::{ErrorKind, Read, Write};
#[cfg(unix)]
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const KEY_PREFIX: &str = "mcp-auth";
const KEY_DOMAIN: &str = "nexi.mcp.auth.v1";
const HEADER_KEY_PREFIX: &str = "mcp-header";
const HEADER_KEY_DOMAIN: &str = "nexi.mcp.header.v1";
const RECORD_VERSION: u32 = 1;
const HEADER_RECORD_VERSION: u32 = 1;
const STATE_VERSION: u32 = 1;
const STATE_DIR: &str = "mcp-auth";
const STATE_FILE: &str = "state.json";
const MAX_STATE_KEYS: usize = 512;
const MAX_STATE_BYTES: usize = 64 * 1024;
/// Fits an 8 KiB access token, 16 KiB refresh token, and OAuth metadata.
const MAX_RECORD_BYTES: usize = 48 * 1024;
const MAX_TOKEN_BYTES: usize = MAX_SECRET_BYTES;
/// Refresh an OAuth access token this many seconds before it expires.
const REFRESH_SKEW_SECS: u64 = 60;
#[cfg(unix)]
const PRIVATE_DIR_MODE: u32 = 0o700;
#[cfg(unix)]
const PRIVATE_FILE_MODE: u32 = 0o600;
#[cfg(unix)]
const SHARED_WRITE_BITS: u32 = 0o022;

/// Interactive OAuth login options passed from CLI/TUI callers.
pub(crate) struct OAuthLoginParams {
    pub open_browser: bool,
    pub manual_callback: Option<mpsc::Receiver<String>>,
}

impl Default for OAuthLoginParams {
    fn default() -> Self {
        Self {
            open_browser: true,
            manual_callback: None,
        }
    }
}

impl fmt::Debug for OAuthLoginParams {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("OAuthLoginParams")
            .field("open_browser", &self.open_browser)
            .field(
                "manual_callback",
                &self.manual_callback.as_ref().map(|_| "<receiver>"),
            )
            .finish()
    }
}

/// Non-secret metadata summarizing an active OAuth session.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SessionSummary {
    pub issuer: String,
    pub client_id: String,
    pub scopes: Vec<String>,
    pub expires_at: Option<u64>,
}

/// Credential profile bound into the opaque vault key.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Profile {
    Stored,
    OAuth,
}

impl Profile {
    fn as_str(self) -> &'static str {
        match self {
            Self::Stored => "stored",
            Self::OAuth => "oauth",
        }
    }
}

/// Safe credential state of one configured HTTP entry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Status {
    Anonymous,
    Env { source: String },
    SignedIn { expires_at: Option<u64> },
    Expired,
    NotSignedIn,
    Unavailable { reason: String },
}

impl Status {
    /// Short label safe for `nexi mcp list` / `show`.
    pub fn label(&self) -> &'static str {
        match self {
            Self::Anonymous => "anonymous",
            Self::Env { .. } => "environment variable",
            Self::SignedIn { .. } => "signed in",
            Self::Expired => "expired",
            Self::NotSignedIn => "not signed in",
            Self::Unavailable { .. } => "credential store unavailable",
        }
    }

    /// Safe diagnostic reason; `None` when the entry is usable.
    pub fn reason(&self) -> Option<String> {
        match self {
            Self::Anonymous | Self::Env { .. } | Self::SignedIn { .. } => None,
            Self::Expired => Some("sign-in expired; sign in again".to_owned()),
            Self::NotSignedIn => Some("not signed in".to_owned()),
            Self::Unavailable { reason } => Some(reason.clone()),
        }
    }
}

/// Remote revocation outcome of a sign-out.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RemoteRevocation {
    /// An OAuth session had a revocation endpoint and the issuer accepted it.
    Revoked,
    /// An OAuth session existed but the issuer advertised no revocation endpoint.
    NoEndpoint,
    /// No OAuth session needed remote revocation (stored bearer or nothing stored).
    NotNeeded,
}

/// Outcome of a sign-out; local deletion already happened before `Ok`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct LogoutReport {
    pub remote: RemoteRevocation,
}

impl LogoutReport {
    pub fn remote(&self) -> RemoteRevocation {
        self.remote
    }
}

/// Reviewed configuration binding captured before any secret prompt or browser
/// flow. Login and logout re-read the configured entry and reject any change.
#[derive(Clone, Debug)]
pub(crate) struct Reviewed {
    store_path: PathBuf,
    name: String,
    server: Server,
    endpoint: String,
    /// Set for login (one profile); `None` for logout (every profile).
    profile: Option<Profile>,
    client_id: Option<String>,
    header_prefix: String,
    /// Grant epoch observed at review time; checked again before publishing.
    epoch: u64,
}

/// Exact credential binding: server name, canonical endpoint URL, profile and
/// configured OAuth client id. The vault key hashes it; the record repeats it.
#[derive(Clone, Debug)]
struct Binding {
    name: String,
    endpoint: String,
    profile: Profile,
    client_id: Option<String>,
    header_prefix: String,
}

fn profile_tag(profile: Profile, client_id: Option<&str>) -> String {
    match (profile, client_id) {
        (Profile::OAuth, Some(id)) if !id.is_empty() => format!("oauth:{id}"),
        _ => profile.as_str().to_owned(),
    }
}

impl Binding {
    fn key(&self) -> String {
        vault_key(
            &self.name,
            &self.endpoint,
            &profile_tag(self.profile, self.client_id.as_deref()),
        )
    }
}

/// Transport-facing credential bundle for one configured HTTP entry.
///
/// The manager adapts the free functions through its own `TokenSource`; this
/// type exposes the same seam directly and is exercised by tests.
#[derive(Clone)]
#[allow(dead_code)]
pub(crate) struct Source {
    name: String,
    server: Server,
    endpoint: String,
    /// Grant epoch captured when the transport was created. Login or logout in
    /// any process changes it and makes this source fail closed; a refresh
    /// rotation keeps it and stays valid.
    epoch: u64,
}

#[allow(dead_code)]
impl Source {
    pub(crate) fn new(name: &str, server: &Server) -> Result<Self, String> {
        let http = server
            .http()
            .ok_or_else(|| format!("{name} does not use HTTP authentication"))?;
        Ok(Self {
            name: name.to_owned(),
            server: server.clone(),
            endpoint: http.endpoint.url(),
            epoch: grant_epoch(name, server)?,
        })
    }

    pub(crate) fn resolve(&self) -> Result<Option<String>, String> {
        self.check_epoch()?;
        resolve_optional(&self.name, &self.server)
    }

    pub(crate) fn unauthorized(&self, failed: &str) -> Result<Option<String>, String> {
        self.check_epoch()?;
        unauthorized(&self.name, &self.server, failed)
    }

    fn check_epoch(&self) -> Result<(), String> {
        if grant_epoch(&self.name, &self.server)? == self.epoch {
            Ok(())
        } else {
            Err("credentials changed; connect again".to_owned())
        }
    }

    pub(crate) fn revision(&self) -> Result<u64, String> {
        grant_epoch(&self.name, &self.server)
    }

    pub(crate) fn redaction_secrets(&self) -> Vec<String> {
        redaction_secrets(&self.name, &self.server)
    }

    pub(crate) fn endpoint(&self) -> &str {
        &self.endpoint
    }
}

type OAuthLoginFn = dyn Fn(
        &str,
        LoginOptions,
        &mut dyn FnMut(LoginEvent) -> Result<(), String>,
        &AtomicBool,
    ) -> Result<Session, String>
    + Send
    + Sync;
type OAuthRefreshFn =
    dyn Fn(&Session, Option<&str>, &AtomicBool) -> Result<Session, RefreshError> + Send + Sync;
type OAuthRevokeFn =
    dyn Fn(&Session, Option<&str>, &AtomicBool) -> Result<(), String> + Send + Sync;

/// OAuth transport seam so tests can drive login, refresh and revocation
/// without any network or browser.
#[derive(Clone)]
struct OAuthBackend {
    login: Arc<OAuthLoginFn>,
    refresh: Arc<OAuthRefreshFn>,
    revoke: Arc<OAuthRevokeFn>,
}

impl OAuthBackend {
    fn system() -> Self {
        Self {
            login: Arc::new(oauth::login_with_options),
            refresh: Arc::new(oauth::refresh_classified),
            revoke: Arc::new(oauth::revoke_with_secret),
        }
    }
}

fn sha256_prefixed(prefix: &str, domain: &str, parts: &[&str]) -> String {
    let extra: usize = parts.iter().map(|part| part.len() + 1).sum();
    let mut material = Vec::with_capacity(domain.len() + extra);
    material.extend_from_slice(domain.as_bytes());
    for part in parts {
        material.push(b'\n');
        material.extend_from_slice(part.as_bytes());
    }
    let digest = ring::digest::digest(&ring::digest::SHA256, &material);
    let mut key = String::with_capacity(prefix.len() + 1 + 64);
    key.push_str(prefix);
    key.push('-');
    for byte in digest.as_ref() {
        use std::fmt::Write as _;
        let _ = write!(key, "{byte:02x}");
    }
    key
}

/// Vault key for one binding: opaque, stable, contains no name or URL bytes.
fn vault_key(name: &str, endpoint: &str, profile: &str) -> String {
    sha256_prefixed(KEY_PREFIX, KEY_DOMAIN, &[name, endpoint, profile])
}

/// Vault key for one `@stored` HTTP header: opaque, bound to `(name, endpoint, header_lower)`.
fn header_vault_key(name: &str, endpoint: &str, header_lower: &str) -> String {
    sha256_prefixed(
        HEADER_KEY_PREFIX,
        HEADER_KEY_DOMAIN,
        &[name, endpoint, header_lower],
    )
}

fn default_store_path() -> Result<PathBuf, String> {
    #[cfg(test)]
    {
        credentials::test_support::default_store_path()
            .ok_or_else(|| "credential test backend is not installed".to_owned())
    }
    #[cfg(not(test))]
    {
        crate::mcp::store::default_path().map_err(|error| error.to_string())
    }
}

/// Non-secret epoch cache beside the MCP configuration file.
fn state_path(store_path: &Path) -> PathBuf {
    let dir = store_path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    dir.join(STATE_DIR).join(STATE_FILE)
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

fn not_signed_in(name: &str) -> String {
    format!("not signed in to {name}")
}

fn invalid_record() -> String {
    "stored credential is not usable; sign in again".to_owned()
}

fn require_allowed_http(http: &Http) -> Result<(), String> {
    if http.endpoint.scheme != Scheme::Https && !http.endpoint.loopback {
        return Err("plain HTTP with authentication is allowed only on loopback".to_owned());
    }
    Ok(())
}

/// Build the binding for a stored/OAuth HTTP entry. Anonymous and environment
/// backed entries have no vault binding.
fn binding_from(name: &str, http: &Http) -> Result<Binding, String> {
    let profile = match &http.auth {
        Auth::Stored { .. } => Profile::Stored,
        Auth::OAuth { .. } => Profile::OAuth,
        Auth::None | Auth::BearerEnv { .. } => {
            return Err(format!(
                "{name} does not use stored or oauth authentication"
            ));
        }
    };
    require_allowed_http(http)?;
    Ok(Binding {
        name: name.to_owned(),
        endpoint: http.endpoint.url(),
        profile,
        client_id: http.auth.client_id().map(str::to_owned),
        header_prefix: http.auth.header_prefix().to_owned(),
    })
}

fn load_server(store_path: &Path, name: &str) -> Result<Server, String> {
    let snapshot = Store::new(store_path.to_path_buf())
        .load()
        .map_err(|error| format!("could not read MCP configuration: {error}"))?;
    snapshot
        .get(name)
        .cloned()
        .ok_or_else(|| format!("no MCP server named '{name}'"))
}

/// Describe the active credential backend configured at `store_path`.
pub(crate) fn active_store_label_at(store_path: &Path) -> Result<String, String> {
    Location::for_store(store_path)?.describe()
}

/// Non-secret summary of the saved OAuth session at `store_path`, if any.
pub(crate) fn session_summary_at(
    store_path: &Path,
    name: &str,
    server: &Server,
) -> Result<Option<SessionSummary>, String> {
    let Some(http) = server.http() else {
        return Ok(None);
    };
    if !matches!(http.auth, Auth::OAuth { .. }) {
        return Ok(None);
    }
    let binding = binding_from(name, http)?;
    let loc = Location::for_store(store_path)?;
    match read_record_at(&loc, &binding.key(), &binding) {
        Ok(Some(record)) => match record.secret {
            Secret::OAuth { session } => Ok(Some(SessionSummary {
                issuer: session.issuer,
                client_id: session.client_id,
                scopes: session.scopes,
                expires_at: session.expires_at,
            })),
            Secret::Stored { .. } => Ok(None),
        },
        Ok(None) | Err(ReadError::Invalid(_)) => Ok(None),
        Err(ReadError::Store(reason)) => Err(reason),
    }
}

/// Review the configured HTTP entry at `store_path` before any secret prompt
/// or OAuth flow.
pub(crate) fn review_at(store_path: &Path, name: &str) -> Result<Reviewed, String> {
    let server = load_server(store_path, name)?;
    let Some(http) = server.http() else {
        return Err("stdio servers store child environment values, not HTTP login".to_owned());
    };
    let binding = binding_from(name, http)?;
    let loc = Location::for_store(store_path)?;
    let epoch = grant_epoch_for(store_path, &loc, &binding)?;
    Ok(Reviewed {
        store_path: store_path.to_path_buf(),
        name: name.to_owned(),
        server,
        endpoint: binding.endpoint,
        profile: Some(binding.profile),
        client_id: binding.client_id,
        header_prefix: binding.header_prefix,
        epoch,
    })
}

fn review_logout_at(store_path: &Path, name: &str) -> Result<Reviewed, String> {
    let server = load_server(store_path, name)?;
    let Some(http) = server.http() else {
        return Err("stdio servers store child environment values, not HTTP login".to_owned());
    };
    let endpoint = http.endpoint.url();
    Ok(Reviewed {
        store_path: store_path.to_path_buf(),
        name: name.to_owned(),
        server,
        endpoint,
        profile: None,
        client_id: None,
        header_prefix: String::new(),
        epoch: 0,
    })
}

/// Store a reviewed static/API token at `store_path`.
pub(crate) fn login_stored_at(
    store_path: &Path,
    reviewed: &Reviewed,
    token: String,
    cancel: &AtomicBool,
) -> Result<(), String> {
    let mut noop = |_: &str| {};
    login_at(
        store_path,
        reviewed,
        Some(token),
        &mut noop,
        cancel,
        &OAuthBackend::system(),
    )
}

/// Run an interactive OAuth login against `reviewed`, forwarding structured
/// `oauth::LoginEvent` updates and honoring `params`.
pub(crate) fn login_oauth_with(
    reviewed: &Reviewed,
    params: OAuthLoginParams,
    on_event: &mut dyn FnMut(LoginEvent) -> Result<(), String>,
    cancel: &AtomicBool,
) -> Result<(), String> {
    login_oauth_with_backend(
        &reviewed.store_path,
        reviewed,
        params,
        on_event,
        cancel,
        &OAuthBackend::system(),
    )
}

/// Run an interactive OAuth login against `reviewed` using an explicit `store_path`.
pub(crate) fn login_oauth_at(
    store_path: &Path,
    reviewed: &Reviewed,
    params: OAuthLoginParams,
    on_event: &mut dyn FnMut(LoginEvent) -> Result<(), String>,
    cancel: &AtomicBool,
) -> Result<(), String> {
    login_oauth_with_backend(
        store_path,
        reviewed,
        params,
        on_event,
        cancel,
        &OAuthBackend::system(),
    )
}

/// Sign out of a configured HTTP server at `store_path`.
pub(crate) fn logout_at(store_path: &Path, name: &str) -> Result<(), String> {
    logout_report_at(store_path, name).map(|_| ())
}

/// Sign out at `store_path` and report what happened at the authorization server.
pub(crate) fn logout_report_at(store_path: &Path, name: &str) -> Result<LogoutReport, String> {
    let reviewed = review_logout_at(store_path, name)?;
    logout_with(store_path, &reviewed, &OAuthBackend::system())
        .map(|remote| LogoutReport { remote })
}

/// Safe credential state of one configured HTTP entry (one vault read, no
/// network and never a panic).
pub(crate) fn status(name: &str, server: &Server) -> Status {
    if let Some(pure) = pure_status(server) {
        return pure;
    }
    let store_path = match default_store_path() {
        Ok(path) => path,
        Err(reason) => return Status::Unavailable { reason },
    };
    status_at(&store_path, name, server)
}

/// Safe credential state of one configured HTTP entry at `store_path`.
pub(crate) fn status_at(store_path: &Path, name: &str, server: &Server) -> Status {
    status_inner_at(store_path, name, server)
}

/// Cheap cross-process grant epoch: changes on login and logout (never on a
/// refresh rotation). Reads only the non-secret cache when present.
pub(crate) fn grant_epoch(name: &str, server: &Server) -> Result<u64, String> {
    if !uses_http_vault(server) {
        return Ok(0);
    }
    let store_path = default_store_path()?;
    grant_epoch_at(&store_path, name, server)
}

/// Resolve the credential for the next request. `Ok(None)` only for anonymous
/// entries; every failure fails closed with a safe message.
pub(crate) fn resolve_optional(name: &str, server: &Server) -> Result<Option<String>, String> {
    let Some(http) = server.http() else {
        return Err(format!("{name} does not use HTTP authentication"));
    };
    match &http.auth {
        Auth::None => return Ok(None),
        Auth::BearerEnv { source, .. } => return resolve_env(source, http.auth.header_prefix()),
        Auth::Stored { .. } | Auth::OAuth { .. } => {}
    }
    let store_path = default_store_path()?;
    resolve_with_at(&store_path, name, server, &OAuthBackend::system())
}

/// Resolve the credential for the next request at `store_path`.
#[cfg(test)]
pub(crate) fn resolve_optional_at(
    store_path: &Path,
    name: &str,
    server: &Server,
) -> Result<Option<String>, String> {
    resolve_with_at(store_path, name, server, &OAuthBackend::system())
}

/// Invalidate or rotate `failed_token` after a 401. Single-flight under the
/// per-key refresh lock; never replays the failed request.
pub(crate) fn unauthorized(
    name: &str,
    server: &Server,
    failed_token: &str,
) -> Result<Option<String>, String> {
    let Some(http) = server.http() else {
        return Err(format!("{name} does not use HTTP authentication"));
    };
    if !matches!(http.auth, Auth::OAuth { .. }) {
        return Ok(None);
    }
    let store_path = default_store_path()?;
    unauthorized_with_at(
        &store_path,
        name,
        server,
        failed_token,
        &OAuthBackend::system(),
    )
}

/// Literal access tokens, refresh tokens, client secrets and stored HTTP header
/// values currently bound to this server, longest first. Empty on any error.
pub(crate) fn redaction_secrets(name: &str, server: &Server) -> Vec<String> {
    let Ok(store_path) = default_store_path() else {
        return Vec::new();
    };
    redaction_secrets_at(&store_path, name, server)
}

/// Literal secret values currently bound to `server` at `store_path`, longest first.
pub(crate) fn redaction_secrets_at(store_path: &Path, name: &str, server: &Server) -> Vec<String> {
    redaction_secrets_inner_at(store_path, name, server)
}

/// Inspect the status of one configured `@stored` HTTP header at `store_path`.
pub(crate) fn header_status_at(
    store_path: &Path,
    name: &str,
    server: &Server,
    header: &str,
) -> Result<Status, String> {
    let (http, configured) = find_stored_header(name, server, header)?;
    require_allowed_http(http)?;
    let endpoint = http.endpoint.url();
    let lower = configured.to_ascii_lowercase();
    let key = header_vault_key(name, &endpoint, &lower);
    let loc = Location::for_store(store_path)?;
    match read_header_record_at(&loc, &key, name, &endpoint, &lower) {
        Ok(Some(_)) => Ok(Status::SignedIn { expires_at: None }),
        Ok(None) | Err(ReadError::Invalid(_)) => Ok(Status::NotSignedIn),
        Err(ReadError::Store(reason)) => Ok(Status::Unavailable { reason }),
    }
}

/// Store or replace the secret for one configured `@stored` HTTP header at `store_path`.
pub(crate) fn login_header_at(
    store_path: &Path,
    name: &str,
    server: &Server,
    header: &str,
    value: &str,
) -> Result<(), String> {
    let (http, configured) = find_stored_header(name, server, header)?;
    require_allowed_http(http)?;
    let trimmed = value
        .trim_matches(|ch: char| ch.is_ascii_whitespace())
        .to_owned();
    store::validate_header_value(&trimmed)
        .map_err(|_| "header value must be 1 to 8192 printable ASCII characters".to_owned())?;
    let endpoint = http.endpoint.url();
    let lower = configured.to_ascii_lowercase();
    let key = header_vault_key(name, &endpoint, &lower);
    let record = HeaderRecord {
        v: HEADER_RECORD_VERSION,
        name: name.to_owned(),
        endpoint: endpoint.clone(),
        header: lower,
        value: trimmed,
    };
    let encoded = serde_json::to_string(&record)
        .map_err(|_| "could not encode credential record".to_owned())?;
    if encoded.len() > MAX_RECORD_BYTES {
        return Err("credential record is too large".to_owned());
    }
    let loc = Location::for_store(store_path)?;
    let state_file = state_path(store_path);
    let name_id = name_index_id(name);
    credentials::with_store_lock(&loc, |guard| {
        let current = load_server(store_path, name).map_err(|error| {
            if error.starts_with("no MCP server named") {
                "server configuration changed during sign-in; nothing was saved".to_owned()
            } else {
                error
            }
        })?;
        if current != *server {
            return Err(
                "server configuration changed during sign-in; nothing was saved".to_owned(),
            );
        }
        let previous = read_state(&state_file);
        let mut updated = previous.clone();
        updated.v = STATE_VERSION;
        remember_key(&mut updated, name, &key)?;
        bump_header_revision(&mut updated, &name_id);
        write_state(&state_file, &updated)?;
        if let Err(error) = credentials::set_locked(&loc, guard, &key, &encoded) {
            let _ = write_state(&state_file, &previous);
            return Err(error);
        }
        Ok(())
    })
}

/// Load all `@stored` HTTP headers for `server` (exact configured header names).
pub(crate) fn load_headers(
    name: &str,
    server: &Server,
) -> Result<BTreeMap<String, String>, String> {
    let Some(http) = server.http() else {
        return Ok(BTreeMap::new());
    };
    if !http.has_stored_headers() {
        return Ok(BTreeMap::new());
    }
    let store_path = default_store_path()?;
    load_headers_at(&store_path, name, server)
}

/// Load all `@stored` HTTP headers for `server` at `store_path`.
pub(crate) fn load_headers_at(
    store_path: &Path,
    name: &str,
    server: &Server,
) -> Result<BTreeMap<String, String>, String> {
    let Some(http) = server.http() else {
        return Ok(BTreeMap::new());
    };
    let stored = http.stored_header_names();
    if stored.is_empty() {
        return Ok(BTreeMap::new());
    }
    require_allowed_http(http)?;
    let endpoint = http.endpoint.url();
    let loc = Location::for_store(store_path)?;
    let mut resolved = BTreeMap::new();
    for configured in stored {
        let lower = configured.to_ascii_lowercase();
        let key = header_vault_key(name, &endpoint, &lower);
        let record = read_header_record_at(&loc, &key, name, &endpoint, &lower)
            .map_err(ReadError::into_string)?
            .ok_or_else(|| {
                format!("missing stored credential for header '{configured}' on {name}")
            })?;
        resolved.insert(configured.to_owned(), record.value);
    }
    Ok(resolved)
}

/// Monotonic per-server revision of stored HTTP headers from `state.json`.
pub(crate) fn headers_revision(name: &str, server: &Server) -> Result<u64, String> {
    let Some(http) = server.http() else {
        return Ok(0);
    };
    if !http.has_stored_headers() {
        return Ok(0);
    }
    let store_path = default_store_path()?;
    headers_revision_at(&store_path, name, server)
}

/// Monotonic per-server revision of stored HTTP headers at `store_path`.
pub(crate) fn headers_revision_at(
    store_path: &Path,
    name: &str,
    server: &Server,
) -> Result<u64, String> {
    let Some(http) = server.http() else {
        return Ok(0);
    };
    if !http.has_stored_headers() {
        return Ok(0);
    }
    let state = read_state(&state_path(store_path));
    Ok(state
        .header_revisions
        .get(&name_index_id(name))
        .copied()
        .unwrap_or(0))
}

fn find_stored_header<'a>(
    name: &str,
    server: &'a Server,
    header: &str,
) -> Result<(&'a Http, String), String> {
    let Some(http) = server.http() else {
        return Err(format!("{name} does not use HTTP headers"));
    };
    let Some((configured, value)) = http
        .headers
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case(header))
    else {
        return Err(format!("header '{header}' is not configured on {name}"));
    };
    if !store::is_stored_env_source(value) {
        return Err(format!(
            "header '{configured}' on {name} is not set to @stored"
        ));
    }
    Ok((http, configured.clone()))
}

fn uses_http_vault(server: &Server) -> bool {
    matches!(
        server.http().map(|http| &http.auth),
        Some(Auth::Stored { .. } | Auth::OAuth { .. })
    )
}

fn pure_status(server: &Server) -> Option<Status> {
    let Some(http) = server.http() else {
        return Some(Status::Anonymous);
    };
    match &http.auth {
        Auth::None => Some(Status::Anonymous),
        Auth::BearerEnv { source, .. } => Some(Status::Env {
            source: source.clone(),
        }),
        Auth::Stored { .. } | Auth::OAuth { .. } => None,
    }
}

/// Versioned vault record envelope. `Debug` never prints secret material.
#[derive(Clone, Serialize, Deserialize)]
struct Record {
    v: u32,
    name: String,
    endpoint: String,
    profile: String,
    generation: u64,
    revision: u64,
    /// Durable marker set before an OAuth refresh is attempted; a record left
    /// marked is fail-closed and requires a fresh sign-in.
    #[serde(default)]
    refresh_pending: bool,
    secret: Secret,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
// The record is serialized as a whole and short-lived; boxing adds churn
// without a meaningful memory saving.
#[allow(clippy::large_enum_variant)]
enum Secret {
    Stored { token: String },
    OAuth { session: Session },
}

impl fmt::Debug for Record {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Record")
            .field("v", &self.v)
            .field("name", &self.name)
            .field("endpoint", &self.endpoint)
            .field("profile", &self.profile)
            .field("generation", &self.generation)
            .field("revision", &self.revision)
            .field("refresh_pending", &self.refresh_pending)
            .field("secret", &"<redacted>")
            .finish()
    }
}

/// Versioned vault record for one `@stored` HTTP header.
#[derive(Clone, Serialize, Deserialize)]
struct HeaderRecord {
    v: u32,
    name: String,
    endpoint: String,
    header: String,
    value: String,
}

impl fmt::Debug for HeaderRecord {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("HeaderRecord")
            .field("v", &self.v)
            .field("name", &self.name)
            .field("endpoint", &self.endpoint)
            .field("header", &self.header)
            .field("value", &"<redacted>")
            .finish()
    }
}

impl Record {
    fn validate(&self, binding: &Binding) -> Result<(), String> {
        if self.v != RECORD_VERSION || self.generation == 0 {
            return Err(invalid_record());
        }
        if self.name != binding.name
            || self.endpoint != binding.endpoint
            || self.profile != binding.profile.as_str()
        {
            return Err(
                "stored credential is bound to a different server or endpoint; sign in again"
                    .to_owned(),
            );
        }
        match (&self.secret, binding.profile) {
            (Secret::Stored { token }, Profile::Stored) => {
                validate_auth_token(token, &binding.header_prefix).map_err(|_| invalid_record())
            }
            (Secret::OAuth { session }, Profile::OAuth) => {
                validate_session_binding(session, &binding.endpoint, binding.client_id.as_deref())
                    .map_err(|_| invalid_record())
            }
            _ => Err(invalid_record()),
        }
    }
}

fn validate_auth_token(token: &str, header_prefix: &str) -> Result<(), String> {
    if header_prefix == "Bearer " {
        let usable = !token.is_empty()
            && token.len() <= MAX_TOKEN_BYTES
            && token.bytes().all(|byte| (0x21..=0x7e).contains(&byte));
        if usable {
            Ok(())
        } else {
            Err(
                "bearer token must be 1 to 8192 printable ASCII characters without spaces"
                    .to_owned(),
            )
        }
    } else if store::header_value_usable(token) {
        Ok(())
    } else {
        Err("credential value must be 1 to 8192 printable ASCII characters".to_owned())
    }
}

fn validate_session_binding(
    session: &Session,
    endpoint: &str,
    client_id: Option<&str>,
) -> Result<(), String> {
    oauth::validate(session, endpoint)?;
    if !session.token_type.eq_ignore_ascii_case("bearer") {
        return Err("OAuth session has an unsupported token type".to_owned());
    }
    if let Some(expected) = client_id
        && session.client_id != expected
    {
        return Err("OAuth session is bound to a different client".to_owned());
    }
    Ok(())
}

enum ReadError {
    Store(String),
    Invalid(String),
}

impl ReadError {
    fn from_store(message: String) -> Self {
        if credentials::is_malformed_value_error(&message) {
            Self::Invalid(invalid_record())
        } else {
            Self::Store(message)
        }
    }

    fn into_string(self) -> String {
        match self {
            Self::Store(message) | Self::Invalid(message) => message,
        }
    }
}

fn encode_record(record: &Record) -> Result<String, String> {
    let encoded = serde_json::to_string(record)
        .map_err(|_| "could not encode credential record".to_owned())?;
    if encoded.len() > MAX_RECORD_BYTES {
        return Err("credential record is too large".to_owned());
    }
    Ok(encoded)
}

fn parse_record_lenient(text: &str) -> Option<Record> {
    if text.len() > MAX_RECORD_BYTES {
        return None;
    }
    serde_json::from_str::<Record>(text).ok()
}

fn parse_header_record_lenient(text: &str) -> Option<HeaderRecord> {
    if text.len() > MAX_RECORD_BYTES {
        return None;
    }
    serde_json::from_str::<HeaderRecord>(text).ok()
}

fn decode_record(raw: &str, binding: &Binding) -> Result<Record, ReadError> {
    if raw.len() > MAX_RECORD_BYTES {
        return Err(ReadError::Invalid(invalid_record()));
    }
    let record =
        serde_json::from_str::<Record>(raw).map_err(|_| ReadError::Invalid(invalid_record()))?;
    record.validate(binding).map_err(ReadError::Invalid)?;
    Ok(record)
}

fn read_record_at(
    loc: &Location,
    key: &str,
    binding: &Binding,
) -> Result<Option<Record>, ReadError> {
    let Some(raw) = credentials::get_at(loc, key).map_err(ReadError::from_store)? else {
        return Ok(None);
    };
    decode_record(&raw, binding).map(Some)
}

fn read_record_locked(
    loc: &Location,
    guard: &StoreGuard,
    key: &str,
    binding: &Binding,
) -> Result<Option<Record>, ReadError> {
    let Some(raw) = credentials::get_locked(loc, guard, key).map_err(ReadError::from_store)? else {
        return Ok(None);
    };
    decode_record(&raw, binding).map(Some)
}

fn read_header_record_at(
    loc: &Location,
    key: &str,
    name: &str,
    endpoint: &str,
    header_lower: &str,
) -> Result<Option<HeaderRecord>, ReadError> {
    let Some(raw) = credentials::get_at(loc, key).map_err(ReadError::from_store)? else {
        return Ok(None);
    };
    if raw.len() > MAX_RECORD_BYTES {
        return Err(ReadError::Invalid(invalid_record()));
    }
    let record = serde_json::from_str::<HeaderRecord>(&raw)
        .map_err(|_| ReadError::Invalid(invalid_record()))?;
    if record.v != HEADER_RECORD_VERSION
        || record.name != name
        || record.endpoint != endpoint
        || record.header != header_lower
        || !store::header_value_usable(&record.value)
    {
        return Err(ReadError::Invalid(invalid_record()));
    }
    Ok(Some(record))
}

fn write_record_locked(
    loc: &Location,
    guard: &StoreGuard,
    key: &str,
    record: &Record,
) -> Result<(), String> {
    let encoded = encode_record(record)?;
    credentials::set_locked(loc, guard, key, &encoded)
}

/// Non-secret epoch cache: opaque key ids, monotonic grant counters and a
/// hashed server-name index so a removed entry can be purged. No server name,
/// URL, endpoint or secret is stored in clear.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct StateFile {
    v: u32,
    #[serde(default)]
    keys: BTreeMap<String, KeyState>,
    /// SHA-256 of the server name -> opaque vault keys bound to that server.
    #[serde(default)]
    index: BTreeMap<String, Vec<String>>,
    /// SHA-256 of the server name -> monotonic stored HTTP header revision.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    header_revisions: BTreeMap<String, u64>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
struct KeyState {
    generation: u64,
}

impl Default for StateFile {
    fn default() -> Self {
        Self {
            v: STATE_VERSION,
            keys: BTreeMap::new(),
            index: BTreeMap::new(),
            header_revisions: BTreeMap::new(),
        }
    }
}

#[cfg(unix)]
fn current_uid() -> u32 {
    rustix::process::geteuid().as_raw()
}

fn read_state(path: &Path) -> StateFile {
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
    let Ok(fd) = platform_fs::open(path, flags, Mode::empty()) else {
        return StateFile::default();
    };
    let mut file = File::from(fd);
    let Ok(meta) = file.metadata() else {
        return StateFile::default();
    };
    if !meta.is_file()
        || !private_file!(meta, file, SHARED_WRITE_BITS)
        || meta.len() > MAX_STATE_BYTES as u64
    {
        return StateFile::default();
    }
    let mut bytes = Vec::with_capacity(meta.len().min(MAX_STATE_BYTES as u64) as usize);
    if (&mut file)
        .take((MAX_STATE_BYTES + 1) as u64)
        .read_to_end(&mut bytes)
        .is_err()
        || bytes.len() > MAX_STATE_BYTES
    {
        return StateFile::default();
    }
    let Ok(state) = serde_json::from_slice::<StateFile>(&bytes) else {
        return StateFile::default();
    };
    if state.v != STATE_VERSION
        || state.keys.len() > MAX_STATE_KEYS
        || state.index.len() > MAX_STATE_KEYS
        || state.header_revisions.len() > MAX_STATE_KEYS
    {
        return StateFile::default();
    }
    state
}

fn bump_header_revision(state: &mut StateFile, name_id: &str) {
    let current = state.header_revisions.get(name_id).copied().unwrap_or(0);
    let next = current.max(unix_now()).saturating_add(1).max(1);
    state.header_revisions.insert(name_id.to_owned(), next);
}

fn write_state(path: &Path, state: &StateFile) -> Result<(), String> {
    if state.keys.len() > MAX_STATE_KEYS
        || state.index.len() > MAX_STATE_KEYS
        || state.header_revisions.len() > MAX_STATE_KEYS
    {
        return Err("credential state has too many entries".to_owned());
    }
    let dir = path
        .parent()
        .ok_or_else(|| "credential state has no directory".to_owned())?;
    ensure_private_dir(dir)?;
    let bytes =
        serde_json::to_vec(state).map_err(|_| "could not encode credential state".to_owned())?;
    if bytes.len() > MAX_STATE_BYTES {
        return Err("credential state is too large".to_owned());
    }
    write_private_atomic(path, &bytes)
}

/// Opaque identifier for one server's index entry.
fn name_index_id(name: &str) -> String {
    let mut material = Vec::with_capacity(64 + name.len());
    material.extend_from_slice(b"nexi.mcp.auth.index.v1\n");
    material.extend_from_slice(name.as_bytes());
    let digest = ring::digest::digest(&ring::digest::SHA256, &material);
    let mut id = String::with_capacity(64);
    for byte in digest.as_ref() {
        use std::fmt::Write as _;
        let _ = write!(id, "{byte:02x}");
    }
    id
}

/// Record that `key` belongs to `name` so a later purge can find it without
/// knowing the endpoint or profile it was created with.
fn remember_key(state: &mut StateFile, name: &str, key: &str) -> Result<(), String> {
    let entries = state.index.entry(name_index_id(name)).or_default();
    if entries.iter().any(|existing| existing == key) {
        return Ok(());
    }
    if entries.len() >= MAX_STATE_KEYS {
        return Err("credential state has too many entries".to_owned());
    }
    entries.push(key.to_owned());
    entries.sort();
    Ok(())
}

fn remove_index_entry(state: &mut StateFile, name_id: &str, key: &str) {
    let empty = match state.index.get_mut(name_id) {
        Some(entries) => {
            entries.retain(|existing| existing != key);
            entries.is_empty()
        }
        None => false,
    };
    if empty {
        state.index.remove(name_id);
    }
}

fn validate_private_dir(metadata: &fs::Metadata) -> Result<(), String> {
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err("credential state path is not a directory".to_owned());
    }
    #[cfg(unix)]
    if metadata.uid() != current_uid() {
        return Err("credential state directory is owned by another user".to_owned());
    }
    #[cfg(unix)]
    if metadata.mode() & SHARED_WRITE_BITS != 0 {
        return Err("credential state directory is writable by other users".to_owned());
    }
    Ok(())
}

fn ensure_private_dir(dir: &Path) -> Result<(), String> {
    match fs::symlink_metadata(dir) {
        Ok(metadata) => validate_private_dir(&metadata),
        Err(error) if error.kind() == ErrorKind::NotFound => {
            let mut missing = Vec::new();
            let mut cursor = dir;
            loop {
                match fs::symlink_metadata(cursor) {
                    Ok(_) => break,
                    Err(err) if err.kind() == ErrorKind::NotFound => {
                        missing.push(cursor.to_path_buf());
                    }
                    Err(_) => {
                        return Err("could not inspect the credential state directory".to_owned());
                    }
                }
                match cursor.parent() {
                    Some(parent) if !parent.as_os_str().is_empty() => cursor = parent,
                    _ => break,
                }
            }
            for level in missing.iter().rev() {
                match fs::DirBuilder::new().private_mode(0o700).create(level) {
                    Ok(()) => {
                        let fd = platform_fs::open(
                            level,
                            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                            Mode::empty(),
                        )
                        .map_err(|_| {
                            "could not protect the credential state directory".to_owned()
                        })?;
                        #[cfg(windows)]
                        crate::windows::check_private(&File::from(fd))
                            .map_err(|e| e.to_string())?;
                        #[cfg(unix)]
                        let file = File::from(fd);
                        #[cfg(unix)]
                        file.set_permissions(fs::Permissions::from_mode(PRIVATE_DIR_MODE))
                            .map_err(|_| {
                                "could not protect the credential state directory".to_owned()
                            })?;
                    }
                    Err(err) if err.kind() == ErrorKind::AlreadyExists => {
                        let metadata = fs::symlink_metadata(level).map_err(|_| {
                            "could not inspect the credential state directory".to_owned()
                        })?;
                        validate_private_dir(&metadata)?;
                    }
                    Err(_) => {
                        return Err("could not create the credential state directory".to_owned());
                    }
                }
            }
            let metadata = fs::symlink_metadata(dir)
                .map_err(|_| "could not inspect the credential state directory".to_owned())?;
            validate_private_dir(&metadata)
        }
        Err(_) => Err("could not inspect the credential state directory".to_owned()),
    }
}

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Atomic private file replacement: 0600 `O_NOFOLLOW` temp file in the private
/// state directory, fsync, rename over the target, and parent directory fsync.
fn write_private_atomic(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let dir = path
        .parent()
        .ok_or_else(|| "credential state has no directory".to_owned())?;
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(STATE_FILE);
    let dir_flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let dirfd = platform_fs::open(dir, dir_flags, Mode::empty()).map_err(|error| {
        format!(
            "could not open credential state directory: {}",
            std::io::Error::from(error)
        )
    })?;
    let dirfile = File::from(dirfd);
    let dir_meta = dirfile
        .metadata()
        .map_err(|error| format!("could not inspect credential state directory: {error}"))?;
    validate_private_dir(&dir_meta)?;

    let unique = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let temp = format!(".{name}.{}.{unique}.tmp", std::process::id());
    let temp_flags =
        OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    #[cfg(windows)]
    crate::windows::check_private(&dirfile).map_err(|e| e.to_string())?;
    let fd = platform_fs::openat(&dirfile, temp.as_str(), temp_flags, Mode::RUSR | Mode::WUSR)
        .map_err(|error| {
            format!(
                "could not save credential state: {}",
                std::io::Error::from(error)
            )
        })?;
    let mut file = File::from(fd);
    let written = (|| -> std::io::Result<()> {
        #[cfg(unix)]
        file.set_permissions(fs::Permissions::from_mode(PRIVATE_FILE_MODE))?;
        file.write_all(bytes)?;
        file.sync_all()
    })();
    if let Err(error) = written {
        drop(file);
        let _ = platform_fs::unlinkat(&dirfile, temp.as_str(), AtFlags::empty());
        return Err(format!("could not save credential state: {error}"));
    }
    drop(file);
    if let Err(error) = platform_fs::renameat(&dirfile, temp.as_str(), &dirfile, name) {
        let _ = platform_fs::unlinkat(&dirfile, temp.as_str(), AtFlags::empty());
        return Err(format!(
            "could not save credential state: {}",
            std::io::Error::from(error)
        ));
    }
    #[cfg(unix)]
    rustix::fs::fsync(&dirfile).map_err(|error| {
        format!(
            "could not sync credential state directory: {}",
            std::io::Error::from(error)
        )
    })?;
    Ok(())
}

/// Generation of a stored record, leniently parsed so a damaged record can be
/// replaced by a fresh sign-in. A missing or unreadable record counts as zero.
fn read_generation_lenient_locked(
    loc: &Location,
    guard: &StoreGuard,
    key: &str,
) -> Result<u64, String> {
    let Some(raw) = credentials::get_locked(loc, guard, key)? else {
        return Ok(0);
    };
    if raw.len() > MAX_RECORD_BYTES {
        return Ok(0);
    }
    Ok(serde_json::from_str::<serde_json::Value>(&raw)
        .ok()
        .and_then(|value| value.get("generation").and_then(|g| g.as_u64()))
        .unwrap_or(0))
}

/// Cheap epoch read for one binding. Uses the non-secret cache when an entry
/// exists; otherwise reads and heals it under `store.lock`.
fn grant_epoch_for(store_path: &Path, loc: &Location, binding: &Binding) -> Result<u64, String> {
    let path = state_path(store_path);
    let key = binding.key();
    if let Some(generation) = read_state(&path)
        .keys
        .get(&key)
        .map(|entry| entry.generation)
    {
        return Ok(generation);
    }
    credentials::with_store_lock(loc, |guard| {
        let mut state = read_state(&path);
        if let Some(generation) = state.keys.get(&key).map(|entry| entry.generation) {
            return Ok(generation);
        }
        let generation = read_generation_lenient_locked(loc, guard, &key)?;
        state.v = STATE_VERSION;
        if generation > 0 {
            let _ = remember_key(&mut state, &binding.name, &key);
        }
        state.keys.insert(key.clone(), KeyState { generation });
        let _ = write_state(&path, &state);
        Ok(generation)
    })
}

/// Cheap cross-process grant epoch at `store_path`.
pub(crate) fn grant_epoch_at(
    store_path: &Path,
    name: &str,
    server: &Server,
) -> Result<u64, String> {
    let Some(http) = server.http() else {
        return Ok(0);
    };
    match &http.auth {
        Auth::None | Auth::BearerEnv { .. } => Ok(0),
        Auth::Stored { .. } | Auth::OAuth { .. } => {
            let binding = binding_from(name, http)?;
            let loc = Location::for_store(store_path)?;
            grant_epoch_for(store_path, &loc, &binding)
        }
    }
}

/// Sign in against a reviewed entry. No lock is held while the OAuth browser
/// flow runs; the published record is committed under `store.lock` after
/// re-verifying the config snapshot and grant epoch.
fn login_at(
    store_path: &Path,
    reviewed: &Reviewed,
    token: Option<String>,
    present: &mut dyn FnMut(&str),
    cancel: &AtomicBool,
    oauth_ops: &OAuthBackend,
) -> Result<(), String> {
    let profile = reviewed
        .profile
        .ok_or_else(|| "review did not select an authentication profile".to_owned())?;
    match profile {
        Profile::Stored => {
            if cancel.load(Ordering::SeqCst) {
                return Err("sign-in was cancelled".to_owned());
            }
            let Some(token) = token else {
                return Err("a bearer token is required for stored auth".to_owned());
            };
            let trimmed = token
                .trim_matches(|c: char| c.is_ascii_whitespace())
                .to_owned();
            validate_auth_token(&trimmed, &reviewed.header_prefix)?;
            let binding = binding_from_reviewed(reviewed, Profile::Stored);
            let key = binding.key();
            if cancel.load(Ordering::SeqCst) {
                return Err("sign-in was cancelled".to_owned());
            }
            let loc = Location::for_store(store_path)?;
            credentials::with_store_lock(&loc, |guard| {
                publish_login(
                    store_path,
                    &loc,
                    guard,
                    reviewed,
                    &binding,
                    &key,
                    Secret::Stored { token: trimmed },
                )
            })
        }
        Profile::OAuth => {
            if token.is_some() {
                return Err("token is not accepted for oauth auth".to_owned());
            }
            let mut on_event = |event: LoginEvent| -> Result<(), String> {
                if let LoginEvent::Prompt(prompt) = event {
                    present(&format!("Resource: {}", prompt.resource));
                    present(&format!("Issuer: {}", prompt.issuer));
                    if prompt.scopes.is_empty() {
                        present("Scopes: (none requested)");
                    } else {
                        present(&format!("Scopes: {}", prompt.scopes.join(" ")));
                    }
                    present(&prompt.url);
                }
                Ok(())
            };
            login_oauth_with_backend(
                store_path,
                reviewed,
                OAuthLoginParams::default(),
                &mut on_event,
                cancel,
                oauth_ops,
            )
        }
    }
}

fn binding_from_reviewed(reviewed: &Reviewed, profile: Profile) -> Binding {
    Binding {
        name: reviewed.name.clone(),
        endpoint: reviewed.endpoint.clone(),
        profile,
        client_id: reviewed.client_id.clone(),
        header_prefix: reviewed.header_prefix.clone(),
    }
}

fn login_oauth_with_backend(
    store_path: &Path,
    reviewed: &Reviewed,
    params: OAuthLoginParams,
    on_event: &mut dyn FnMut(LoginEvent) -> Result<(), String>,
    cancel: &AtomicBool,
    oauth_ops: &OAuthBackend,
) -> Result<(), String> {
    if reviewed.profile != Some(Profile::OAuth) {
        return Err("review did not select oauth authentication".to_owned());
    }
    if cancel.load(Ordering::SeqCst) {
        return Err("sign-in was cancelled".to_owned());
    }
    let http = reviewed
        .server
        .http()
        .ok_or_else(|| "stdio servers store child environment values, not HTTP login".to_owned())?;
    let Auth::OAuth {
        client_id,
        client_secret_env,
        scopes,
        callback_port,
        login_timeout_secs,
    } = &http.auth
    else {
        return Err("review did not select oauth authentication".to_owned());
    };
    let client_secret = match client_secret_env {
        Some(env_name) => Some(resolve_client_secret(env_name)?),
        None => None,
    };
    let options = LoginOptions {
        client_id: client_id.clone(),
        client_secret,
        scopes: scopes.clone(),
        callback_port: *callback_port,
        login_timeout: login_timeout_secs
            .map(Duration::from_secs)
            .unwrap_or(oauth::LOGIN_DEADLINE),
        open_browser: params.open_browser,
        manual_callback: params.manual_callback,
    };
    let binding = binding_from_reviewed(reviewed, Profile::OAuth);
    let key = binding.key();
    let outcome = (oauth_ops.login)(&binding.endpoint, options, on_event, cancel);
    let session = match outcome {
        Ok(session) => session,
        Err(error) => {
            if cancel.load(Ordering::SeqCst) {
                return Err("sign-in was cancelled".to_owned());
            }
            return Err(format!("sign-in failed: {error}"));
        }
    };
    if cancel.load(Ordering::SeqCst) {
        return Err("sign-in was cancelled".to_owned());
    }
    validate_session_binding(&session, &binding.endpoint, binding.client_id.as_deref())
        .map_err(|error| format!("sign-in failed: {error}"))?;
    let loc = Location::for_store(store_path)?;
    credentials::with_store_lock(&loc, |guard| {
        publish_login(
            store_path,
            &loc,
            guard,
            reviewed,
            &binding,
            &key,
            Secret::OAuth { session },
        )
    })
}

/// Commit one reviewed grant under `store.lock`. Bumps the grant epoch before
/// publishing the record and rolls `state.json` back on failure.
fn publish_login(
    store_path: &Path,
    loc: &Location,
    guard: &StoreGuard,
    reviewed: &Reviewed,
    binding: &Binding,
    key: &str,
    secret: Secret,
) -> Result<(), String> {
    let current = load_server(store_path, &reviewed.name).map_err(|error| {
        if error.starts_with("no MCP server named") {
            "server configuration changed during sign-in; nothing was saved".to_owned()
        } else {
            error
        }
    })?;
    if current != reviewed.server {
        return Err("server configuration changed during sign-in; nothing was saved".to_owned());
    }
    let state_file = state_path(store_path);
    let previous = read_state(&state_file);
    let current_epoch = match previous.keys.get(key).map(|entry| entry.generation) {
        Some(generation) => generation,
        None => read_generation_lenient_locked(loc, guard, key)?,
    };
    if current_epoch != reviewed.epoch {
        return Err("credential changed during sign-in; nothing was saved".to_owned());
    }
    let existing_generation = match read_record_locked(loc, guard, key, binding) {
        Ok(Some(record)) => record.generation,
        Ok(None) | Err(_) => 0,
    };
    let next_generation = current_epoch
        .max(existing_generation)
        .max(unix_now())
        .saturating_add(1)
        .max(1);
    let record = Record {
        v: RECORD_VERSION,
        name: binding.name.clone(),
        endpoint: binding.endpoint.clone(),
        profile: binding.profile.as_str().to_owned(),
        generation: next_generation,
        revision: 1,
        refresh_pending: false,
        secret,
    };
    let encoded = encode_record(&record)?;
    let mut updated = previous.clone();
    updated.v = STATE_VERSION;
    updated.keys.insert(
        key.to_owned(),
        KeyState {
            generation: next_generation,
        },
    );
    remember_key(&mut updated, &binding.name, key)?;
    write_state(&state_file, &updated)?;
    if let Err(error) = credentials::set_locked(loc, guard, key, &encoded) {
        let _ = write_state(&state_file, &previous);
        return Err(error);
    }
    Ok(())
}

fn needs_refresh(session: &Session) -> bool {
    match session.expires_at {
        Some(expires_at) => unix_now().saturating_add(REFRESH_SKEW_SECS) >= expires_at,
        None => false,
    }
}

fn resolve_env_value(
    source: &str,
    header_prefix: &str,
    raw: Option<std::ffi::OsString>,
) -> Result<Option<String>, String> {
    let Some(value) = raw else {
        return Err(format!("missing credential ({source})"));
    };
    let Some(value) = value.to_str() else {
        return Err(format!("invalid credential ({source})"));
    };
    if value.trim().is_empty() {
        return Err(format!("blank credential ({source})"));
    }
    if value.len() > MAX_TOKEN_BYTES || !store::auth_value_usable(value, header_prefix) {
        return Err(format!("invalid credential ({source})"));
    }
    Ok(Some(value.to_owned()))
}

fn resolve_env(source: &str, header_prefix: &str) -> Result<Option<String>, String> {
    resolve_env_value(source, header_prefix, std::env::var_os(source))
}

fn resolve_client_secret(source: &str) -> Result<String, String> {
    let Some(value) = std::env::var_os(source) else {
        return Err(format!("missing credential ({source})"));
    };
    let Some(value) = value.to_str() else {
        return Err(format!("invalid credential ({source})"));
    };
    if value.trim().is_empty() {
        return Err(format!("blank credential ({source})"));
    }
    if value.len() > MAX_TOKEN_BYTES || !value.bytes().all(|byte| (0x20..=0x7e).contains(&byte)) {
        return Err(format!("invalid credential ({source})"));
    }
    Ok(value.to_owned())
}

fn resolve_with_at(
    store_path: &Path,
    name: &str,
    server: &Server,
    oauth_ops: &OAuthBackend,
) -> Result<Option<String>, String> {
    let Some(http) = server.http() else {
        return Err(format!("{name} does not use HTTP authentication"));
    };
    let client_secret_env = match &http.auth {
        Auth::None => return Ok(None),
        Auth::BearerEnv { source, .. } => return resolve_env(source, http.auth.header_prefix()),
        Auth::Stored { .. } => None,
        Auth::OAuth {
            client_secret_env, ..
        } => client_secret_env.as_deref(),
    };
    let binding = binding_from(name, http)?;
    let key = binding.key();
    let loc = Location::for_store(store_path)?;
    let record = read_record_at(&loc, &key, &binding)
        .map_err(ReadError::into_string)?
        .ok_or_else(|| not_signed_in(name))?;
    match record.secret {
        Secret::Stored { token } => Ok(Some(token)),
        Secret::OAuth { session } => {
            if !needs_refresh(&session) {
                return Ok(Some(session.access_token));
            }
            match rotate_session(
                store_path,
                &loc,
                name,
                &binding,
                &key,
                None,
                client_secret_env,
                oauth_ops,
            )? {
                Some(token) => Ok(Some(token)),
                None => Err(format!("sign-in for {name} expired; sign in again")),
            }
        }
    }
}

enum RefreshPlan {
    AlreadyFresh(String),
    NoRefreshGrant,
    Refresh {
        generation: u64,
        revision: u64,
        session: Box<Session>,
    },
}

/// Rotate the stored OAuth session under the per-key refresh lock.
///
/// `store.lock` is held only during the short read before the refresh and the
/// short commit/adopt/delete after it — never across the network request.
/// Transient refresh errors keep the existing record intact (and adopt a newer
/// token if another process rotated it); terminal refresh errors CAS-delete the
/// record and bump the grant epoch so the user is prompted to sign in again.
#[allow(clippy::too_many_arguments)]
fn rotate_session(
    store_path: &Path,
    loc: &Location,
    name: &str,
    binding: &Binding,
    key: &str,
    failed: Option<&str>,
    client_secret_env: Option<&str>,
    oauth_ops: &OAuthBackend,
) -> Result<Option<String>, String> {
    credentials::with_refresh_lock(loc, key, || {
        let plan = credentials::with_store_lock(loc, |guard| {
            let Some(record) =
                read_record_locked(loc, guard, key, binding).map_err(ReadError::into_string)?
            else {
                return Err(not_signed_in(name));
            };
            let Secret::OAuth { session } = record.secret else {
                return Err(invalid_record());
            };
            let fresh = !needs_refresh(&session);
            let replaced = failed.is_some_and(|failed| session.access_token != failed);
            if fresh && (failed.is_none() || replaced) {
                return Ok(RefreshPlan::AlreadyFresh(session.access_token));
            }
            if session.refresh_token.is_none() {
                return Ok(RefreshPlan::NoRefreshGrant);
            }
            Ok(RefreshPlan::Refresh {
                generation: record.generation,
                revision: record.revision,
                session: Box::new(session),
            })
        })?;
        let (generation, revision, session) = match plan {
            RefreshPlan::AlreadyFresh(token) => return Ok(Some(token)),
            RefreshPlan::NoRefreshGrant => return Ok(None),
            RefreshPlan::Refresh {
                generation,
                revision,
                session,
            } => (generation, revision, *session),
        };
        let client_secret = match client_secret_env {
            Some(env_name) => Some(resolve_client_secret(env_name)?),
            None => None,
        };
        let cancel = AtomicBool::new(false);
        let outcome = (oauth_ops.refresh)(&session, client_secret.as_deref(), &cancel);
        match outcome {
            Ok(refreshed) => {
                let next = finalize_refresh(&session, refreshed, binding)?;
                let next_record = Record {
                    v: RECORD_VERSION,
                    name: binding.name.clone(),
                    endpoint: binding.endpoint.clone(),
                    profile: binding.profile.as_str().to_owned(),
                    generation,
                    revision: revision.saturating_add(1),
                    refresh_pending: false,
                    secret: Secret::OAuth {
                        session: next.clone(),
                    },
                };
                // Validate size before acquiring store.lock.
                let _ = encode_record(&next_record)?;
                credentials::with_store_lock(loc, |guard| {
                    let Some(current) = read_record_locked(loc, guard, key, binding)
                        .map_err(ReadError::into_string)?
                    else {
                        return Err(not_signed_in(name));
                    };
                    if current.generation != generation {
                        return Err("credentials changed; connect again".to_owned());
                    }
                    if current.revision != revision {
                        if let Secret::OAuth { session } = current.secret {
                            return Ok(Some(session.access_token));
                        }
                        return Err(invalid_record());
                    }
                    write_record_locked(loc, guard, key, &next_record)?;
                    Ok(Some(next.access_token))
                })
            }
            Err(RefreshError::Terminal(_)) => {
                let state_file = state_path(store_path);
                let name_id = name_index_id(name);
                credentials::with_store_lock(loc, |guard| {
                    let Some(current) = read_record_locked(loc, guard, key, binding)
                        .map_err(ReadError::into_string)?
                    else {
                        return Err(not_signed_in(name));
                    };
                    if current.generation != generation {
                        return Err("credentials changed; connect again".to_owned());
                    }
                    if current.revision != revision {
                        if let Secret::OAuth { session } = current.secret {
                            return Ok(Some(session.access_token));
                        }
                        return Err(invalid_record());
                    }
                    let previous = read_state(&state_file);
                    let existing_gen = previous
                        .keys
                        .get(key)
                        .map(|entry| entry.generation)
                        .unwrap_or(0)
                        .max(current.generation);
                    let next_gen = existing_gen.max(unix_now()).saturating_add(1).max(1);
                    let mut updated = previous.clone();
                    updated.v = STATE_VERSION;
                    updated.keys.insert(
                        key.to_owned(),
                        KeyState {
                            generation: next_gen,
                        },
                    );
                    remove_index_entry(&mut updated, &name_id, key);
                    write_state(&state_file, &updated)?;
                    if let Err(error) = credentials::delete_locked(loc, guard, key) {
                        let _ = write_state(&state_file, &previous);
                        return Err(error);
                    }
                    Err("authorization expired; sign in again".to_owned())
                })
            }
            Err(RefreshError::Transient(msg)) => credentials::with_store_lock(loc, |guard| {
                if let Ok(Some(current)) = read_record_locked(loc, guard, key, binding)
                    && current.generation == generation
                    && current.revision != revision
                    && let Secret::OAuth { session } = current.secret
                {
                    return Ok(Some(session.access_token));
                }
                Err(msg)
            }),
        }
    })
}

fn finalize_refresh(
    old: &Session,
    mut next: Session,
    binding: &Binding,
) -> Result<Session, String> {
    if next.refresh_token.is_none() {
        next.refresh_token = old.refresh_token.clone();
    }
    if next.client_id != old.client_id {
        return Err("credential refresh returned a session for a different client".to_owned());
    }
    validate_session_binding(&next, &binding.endpoint, binding.client_id.as_deref())
        .map_err(|_| "credential refresh returned an unusable session; sign in again".to_owned())?;
    Ok(next)
}

fn unauthorized_with_at(
    store_path: &Path,
    name: &str,
    server: &Server,
    failed_token: &str,
    oauth_ops: &OAuthBackend,
) -> Result<Option<String>, String> {
    let Some(http) = server.http() else {
        return Err(format!("{name} does not use HTTP authentication"));
    };
    let client_secret_env = match &http.auth {
        Auth::None | Auth::BearerEnv { .. } | Auth::Stored { .. } => return Ok(None),
        Auth::OAuth {
            client_secret_env, ..
        } => client_secret_env.as_deref(),
    };
    let binding = binding_from(name, http)?;
    let key = binding.key();
    let loc = Location::for_store(store_path)?;
    rotate_session(
        store_path,
        &loc,
        name,
        &binding,
        &key,
        Some(failed_token),
        client_secret_env,
        oauth_ops,
    )
}

fn deterministic_auth_keys(name: &str, endpoint: &str, http: &Http) -> Vec<String> {
    let mut keys = Vec::new();
    keys.push(vault_key(name, endpoint, Profile::Stored.as_str()));
    keys.push(vault_key(name, endpoint, Profile::OAuth.as_str()));
    if let Some(client_id) = http.auth.client_id() {
        keys.push(vault_key(
            name,
            endpoint,
            &profile_tag(Profile::OAuth, Some(client_id)),
        ));
    }
    keys
}

fn deterministic_header_keys(name: &str, endpoint: &str, http: &Http) -> Vec<String> {
    http.stored_header_names()
        .into_iter()
        .map(|header| header_vault_key(name, endpoint, &header.to_ascii_lowercase()))
        .collect()
}

fn is_header_key(key: &str) -> bool {
    key.starts_with("mcp-header-")
}

/// Apply deletions for `keys` under `store.lock`, updating `state.json` once
/// and rolling back state for any key whose deletion fails.
struct DeletionBatch {
    sessions: Vec<Session>,
}

fn delete_keys_locked(
    state_file: &Path,
    loc: &Location,
    guard: &StoreGuard,
    name_id: &str,
    name: &str,
    keys: &[String],
) -> Result<DeletionBatch, String> {
    let previous = read_state(state_file);
    let now = unix_now();
    let mut present: Vec<(String, u64, Option<Session>)> = Vec::new();
    for key in keys {
        if let Some(raw) = credentials::get_locked(loc, guard, key)? {
            let record = if is_header_key(key) {
                None
            } else {
                parse_record_lenient(&raw)
            };
            let generation = record.as_ref().map(|r| r.generation).unwrap_or(0);
            let session = match &record {
                Some(rec) if rec.name == name => match &rec.secret {
                    Secret::OAuth { session } => Some(session.clone()),
                    Secret::Stored { .. } => None,
                },
                _ => None,
            };
            present.push((key.clone(), generation, session));
        }
    }

    let build_state = |deleted_up_to: usize| -> StateFile {
        let mut state = previous.clone();
        state.v = STATE_VERSION;
        let mut removed_header = false;
        // Remove all absent candidate keys from the index immediately.
        for key in keys {
            let is_pending_present = present[deleted_up_to..]
                .iter()
                .any(|(present_key, _, _)| present_key == key);
            if !is_pending_present {
                remove_index_entry(&mut state, name_id, key);
            }
        }
        for (key, rec_gen, _) in &present[..deleted_up_to] {
            if is_header_key(key) {
                removed_header = true;
            } else {
                let existing = previous
                    .keys
                    .get(key)
                    .map(|entry| entry.generation)
                    .unwrap_or(0)
                    .max(*rec_gen);
                let next_gen = existing.max(now).saturating_add(1).max(1);
                state.keys.insert(
                    key.clone(),
                    KeyState {
                        generation: next_gen,
                    },
                );
            }
        }
        if removed_header {
            bump_header_revision(&mut state, name_id);
        }
        state
    };

    let target = build_state(present.len());
    if target != previous {
        write_state(state_file, &target)?;
    }

    let mut sessions = Vec::new();
    for (index, (key, _, session)) in present.iter().enumerate() {
        if let Err(error) = credentials::delete_locked(loc, guard, key) {
            let rollback = build_state(index);
            if rollback != target {
                let _ = write_state(state_file, &rollback);
            }
            return Err(error);
        }
        if let Some(session) = session {
            sessions.push(session.clone());
        }
    }
    Ok(DeletionBatch { sessions })
}

fn best_effort_client_secret(http: Option<&Http>, session: &Session) -> Option<String> {
    let http = http?;
    let expected_id = http.auth.client_id()?;
    if session.client_id != expected_id {
        return None;
    }
    let env_name = http.auth.client_secret_env()?;
    resolve_client_secret(env_name).ok()
}

/// Sign out against a reviewed entry. Local deletion always happens first and
/// under `store.lock`; only then is the OAuth token revoked (no lock held
/// across the network). Stored HTTP headers and `state.index` entries are
/// cleared as well.
fn logout_with(
    store_path: &Path,
    reviewed: &Reviewed,
    oauth_ops: &OAuthBackend,
) -> Result<RemoteRevocation, String> {
    let current = load_server(store_path, &reviewed.name).map_err(|error| {
        if error.starts_with("no MCP server named") {
            "server configuration changed; nothing was signed out".to_owned()
        } else {
            error
        }
    })?;
    if current != reviewed.server {
        return Err("server configuration changed; nothing was signed out".to_owned());
    }
    let Some(http) = current.http() else {
        return Err("stdio servers store child environment values, not HTTP login".to_owned());
    };
    let endpoint = http.endpoint.url();
    let state_file = state_path(store_path);
    let name_id = name_index_id(&reviewed.name);
    let mut keys = deterministic_auth_keys(&reviewed.name, &endpoint, http);
    keys.extend(deterministic_header_keys(&reviewed.name, &endpoint, http));
    keys.sort();
    keys.dedup();
    let loc = Location::for_store(store_path)?;
    let batch = credentials::with_store_lock(&loc, |guard| {
        delete_keys_locked(&state_file, &loc, guard, &name_id, &reviewed.name, &keys)
    })?;
    if batch.sessions.is_empty() {
        return Ok(RemoteRevocation::NotNeeded);
    }
    let cancel = AtomicBool::new(false);
    let mut any_revoked = false;
    let mut revocation_failed = false;
    for session in &batch.sessions {
        if session.revocation_endpoint.is_none() {
            continue;
        }
        let secret = best_effort_client_secret(Some(http), session);
        match (oauth_ops.revoke)(session, secret.as_deref(), &cancel) {
            Ok(()) => any_revoked = true,
            Err(_) => revocation_failed = true,
        }
    }
    if revocation_failed {
        return Err("signed out locally; token revocation failed".to_owned());
    }
    if any_revoked {
        Ok(RemoteRevocation::Revoked)
    } else {
        Ok(RemoteRevocation::NoEndpoint)
    }
}

/// Remove every local HTTP credential record belonging to `name` across all
/// endpoints, profiles, client ids and `@stored` headers, advance their grant
/// epochs so live managers retire, and attempt remote revocation for removed
/// OAuth sessions.
#[allow(dead_code)]
pub(crate) fn purge(name: &str) -> Result<(), String> {
    let store_path = default_store_path()?;
    purge_at(&store_path, name)
}

/// Purge every record for `name` against an explicit `mcp.toml` path.
pub(crate) fn purge_at(store_path: &Path, name: &str) -> Result<(), String> {
    purge_with(store_path, name, &OAuthBackend::system())
}

fn purge_with(store_path: &Path, name: &str, oauth_ops: &OAuthBackend) -> Result<(), String> {
    let state_file = state_path(store_path);
    let name_id = name_index_id(name);
    let server = load_server(store_path, name).ok();
    let http = server.as_ref().and_then(Server::http);
    let mut deterministic = Vec::new();
    if let Some(http) = http {
        let endpoint = http.endpoint.url();
        if matches!(http.auth, Auth::Stored { .. } | Auth::OAuth { .. }) {
            deterministic.extend(deterministic_auth_keys(name, &endpoint, http));
        }
        deterministic.extend(deterministic_header_keys(name, &endpoint, http));
    }
    let pre_state = read_state(&state_file);
    let pre_indexed = pre_state.index.get(&name_id).cloned().unwrap_or_default();
    if pre_indexed.is_empty() && deterministic.is_empty() {
        return Ok(());
    }
    let loc = Location::for_store(store_path)?;
    let batch = credentials::with_store_lock(&loc, |guard| {
        let state = read_state(&state_file);
        let mut keys = state.index.get(&name_id).cloned().unwrap_or_default();
        keys.extend(deterministic.iter().cloned());
        keys.sort();
        keys.dedup();
        if keys.is_empty() {
            return Ok(DeletionBatch {
                sessions: Vec::new(),
            });
        }
        delete_keys_locked(&state_file, &loc, guard, &name_id, name, &keys)
    })?;
    let cancel = AtomicBool::new(false);
    let mut revocation_failed = false;
    for session in &batch.sessions {
        if session.revocation_endpoint.is_none() {
            continue;
        }
        let secret = best_effort_client_secret(http, session);
        if (oauth_ops.revoke)(session, secret.as_deref(), &cancel).is_err() {
            revocation_failed = true;
        }
    }
    if revocation_failed {
        return Err("signed out locally; token revocation failed".to_owned());
    }
    Ok(())
}

fn status_inner_at(store_path: &Path, name: &str, server: &Server) -> Status {
    if let Some(pure) = pure_status(server) {
        return pure;
    }
    let Some(http) = server.http() else {
        return Status::Anonymous;
    };
    let binding = match binding_from(name, http) {
        Ok(binding) => binding,
        Err(reason) => return Status::Unavailable { reason },
    };
    let loc = match Location::for_store(store_path) {
        Ok(loc) => loc,
        Err(reason) => return Status::Unavailable { reason },
    };
    let key = binding.key();
    let record = match read_record_at(&loc, &key, &binding) {
        Ok(Some(record)) => record,
        Ok(None) | Err(ReadError::Invalid(_)) => return Status::NotSignedIn,
        Err(ReadError::Store(reason)) => return Status::Unavailable { reason },
    };
    match &record.secret {
        Secret::Stored { .. } => Status::SignedIn { expires_at: None },
        Secret::OAuth { session } => {
            let expires_at = session.expires_at;
            let expired = expires_at.is_some_and(|at| at <= unix_now());
            if expired && session.refresh_token.is_none() {
                Status::Expired
            } else {
                Status::SignedIn { expires_at }
            }
        }
    }
}

fn redaction_secrets_inner_at(store_path: &Path, name: &str, server: &Server) -> Vec<String> {
    let Some(http) = server.http() else {
        return Vec::new();
    };
    let Ok(loc) = Location::for_store(store_path) else {
        return Vec::new();
    };
    let endpoint = http.endpoint.url();
    let mut secrets: Vec<String> = Vec::new();
    let mut auth_keys = deterministic_auth_keys(name, &endpoint, http);
    auth_keys.sort();
    auth_keys.dedup();
    for key in auth_keys {
        let Ok(Some(raw)) = credentials::get_at(&loc, &key) else {
            continue;
        };
        let Some(record) = parse_record_lenient(&raw) else {
            continue;
        };
        if record.name != name || record.endpoint != endpoint {
            continue;
        }
        match record.secret {
            Secret::Stored { token } => push_secret(&mut secrets, &token),
            Secret::OAuth { session } => {
                push_secret(&mut secrets, &session.access_token);
                if let Some(refresh) = &session.refresh_token {
                    push_secret(&mut secrets, refresh);
                }
                if let Some(registration) = &session.registration
                    && let Some(secret) = &registration.client_secret
                {
                    push_secret(&mut secrets, secret);
                }
            }
        }
    }
    for key in deterministic_header_keys(name, &endpoint, http) {
        let Ok(Some(raw)) = credentials::get_at(&loc, &key) else {
            continue;
        };
        let Some(record) = parse_header_record_lenient(&raw) else {
            continue;
        };
        if record.name == name && record.endpoint == endpoint {
            push_secret(&mut secrets, &record.value);
        }
    }
    secrets.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
    secrets.dedup();
    secrets
}

fn push_secret(secrets: &mut Vec<String>, value: &str) {
    if !value.is_empty() {
        secrets.push(value.to_owned());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mcp::credentials::test_support::{
        FakeBackend, with_fake_backend, with_keyring_probe,
    };
    use crate::mcp::oauth::LoginPrompt;
    use crate::mcp::private_temp as tempfile;
    use crate::mcp::store::{Config, CredentialsStore, Endpoint};
    use std::ffi::OsString;
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;
    use std::sync::atomic::AtomicUsize;

    const RAW_ENDPOINT: &str = "https://mcp.example.test/mcp";

    fn canonical_endpoint() -> String {
        Endpoint::parse(RAW_ENDPOINT).expect("endpoint").url()
    }

    fn stored_server() -> Server {
        let http = Http::new(RAW_ENDPOINT, Auth::new_stored()).expect("stored http");
        Server::new_http(RAW_ENDPOINT, http.endpoint, http.auth, true)
    }

    fn oauth_server(client_id: Option<&str>) -> Server {
        let auth = Auth::new_oauth(client_id).expect("oauth auth");
        let http = Http::new(RAW_ENDPOINT, auth).expect("oauth http");
        Server::new_http(RAW_ENDPOINT, http.endpoint, http.auth, true)
    }

    fn write_config(path: &Path, server: &Server) {
        let mut config = Config::empty();
        config.servers.insert("docs".to_owned(), server.clone());
        let bytes = config.to_bytes().expect("config bytes");
        fs::write(path, &bytes).expect("write config");
        #[cfg(unix)]
        fs::set_permissions(path, fs::Permissions::from_mode(0o600)).expect("private config file");
    }

    struct Harness {
        _dir: tempfile::TempDir,
        store_path: PathBuf,
    }

    impl Harness {
        fn new(server: &Server) -> Self {
            let dir = tempfile::tempdir().expect("temp dir");
            #[cfg(unix)]
            fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700))
                .expect("private temp dir");
            let store_path = dir.path().join("mcp.toml");
            write_config(&store_path, server);
            Self {
                _dir: dir,
                store_path,
            }
        }
    }

    fn session(
        access: &str,
        refresh: Option<&str>,
        issued_at: u64,
        expires_at: Option<u64>,
    ) -> Session {
        Session {
            access_token: access.to_owned(),
            refresh_token: refresh.map(str::to_owned),
            token_type: "Bearer".to_owned(),
            expires_at,
            issued_at,
            issuer: "https://auth.example.test".to_owned(),
            resource: canonical_endpoint(),
            client_id: "client-1".to_owned(),
            token_endpoint: "https://auth.example.test/token".to_owned(),
            scopes: vec!["mcp".to_owned()],
            registration: None,
            revocation_endpoint: Some("https://auth.example.test/revoke".to_owned()),
            redirect_uri: None,
            auth_method: None,
        }
    }

    fn fresh(access: &str, refresh: Option<&str>) -> Session {
        let now = unix_now();
        session(access, refresh, now, Some(now + 3600))
    }

    fn expired(access: &str, refresh: Option<&str>) -> Session {
        let now = unix_now();
        session(access, refresh, now - 3600, Some(now - 600))
    }

    fn oauth_backend(
        login: impl Fn(&mut dyn FnMut(&LoginPrompt) -> Result<(), String>) -> Result<Session, String>
        + Send
        + Sync
        + 'static,
        refresh: impl Fn(&Session) -> Result<Session, RefreshError> + Send + Sync + 'static,
        revoke: impl Fn(&Session) -> Result<(), String> + Send + Sync + 'static,
    ) -> OAuthBackend {
        OAuthBackend {
            login: Arc::new(move |_url, _options, on_event, _cancel| {
                let mut present =
                    |prompt: &LoginPrompt| on_event(LoginEvent::Prompt(prompt.clone()));
                login(&mut present)
            }),
            refresh: Arc::new(move |session, _secret, _cancel| refresh(session)),
            revoke: Arc::new(move |session, _secret, _cancel| revoke(session)),
        }
    }

    fn unused_refresh() -> OAuthBackend {
        oauth_backend(
            |_| Err("unexpected oauth login".to_owned()),
            |_| {
                Err(RefreshError::Transient(
                    "unexpected oauth refresh".to_owned(),
                ))
            },
            |_| Err("unexpected oauth revoke".to_owned()),
        )
    }

    fn key_for(profile: Profile, client_id: Option<&str>) -> String {
        vault_key(
            "docs",
            &canonical_endpoint(),
            &profile_tag(profile, client_id),
        )
    }

    fn local_logout_backend() -> OAuthBackend {
        oauth_backend(
            |_| Err("unexpected login".to_owned()),
            |_| Err(RefreshError::Transient("unexpected refresh".to_owned())),
            |_| Ok(()),
        )
    }

    fn login_stored(store_path: &Path, token: Option<&str>) -> Result<(), String> {
        let reviewed = review_at(store_path, "docs")?;
        let cancel = AtomicBool::new(false);
        let mut present = |_: &str| {};
        login_at(
            store_path,
            &reviewed,
            token.map(str::to_owned),
            &mut present,
            &cancel,
            &unused_refresh(),
        )
    }

    fn login_oauth(store_path: &Path, backend: &OAuthBackend) -> Result<(), String> {
        let reviewed = review_at(store_path, "docs")?;
        let cancel = AtomicBool::new(false);
        let mut present = |_: &str| {};
        login_at(store_path, &reviewed, None, &mut present, &cancel, backend)
    }

    fn logout_docs(store_path: &Path, backend: &OAuthBackend) -> Result<(), String> {
        let reviewed = review_logout_at(store_path, "docs")?;
        logout_with(store_path, &reviewed, backend).map(|_| ())
    }

    fn resolve_docs(
        store_path: &Path,
        server: &Server,
        backend: &OAuthBackend,
    ) -> Result<Option<String>, String> {
        resolve_with_at(store_path, "docs", server, backend)
    }

    fn unauthorized_docs(
        store_path: &Path,
        server: &Server,
        failed: &str,
        backend: &OAuthBackend,
    ) -> Result<Option<String>, String> {
        unauthorized_with_at(store_path, "docs", server, failed, backend)
    }

    fn epoch_at(store_path: &Path, server: &Server) -> u64 {
        grant_epoch_at(store_path, "docs", server).expect("grant epoch")
    }

    #[test]
    fn stored_login_logout_roundtrip_with_monotonic_epoch() {
        let server = stored_server();
        let harness = Harness::new(&server);
        let token = "stored-secret-token-123456";
        let fake = FakeBackend::new();
        with_fake_backend(fake.clone(), || {
            assert_eq!(
                status_at(&harness.store_path, "docs", &server),
                Status::NotSignedIn
            );
            assert_eq!(epoch_at(&harness.store_path, &server), 0);
            login_stored(&harness.store_path, Some(token)).expect("stored login");
            assert_eq!(
                resolve_docs(&harness.store_path, &server, &unused_refresh()).expect("resolve"),
                Some(token.to_owned())
            );
            assert_eq!(
                status_at(&harness.store_path, "docs", &server),
                Status::SignedIn { expires_at: None }
            );
            let epoch = epoch_at(&harness.store_path, &server);
            assert!(epoch > 0);
            let entries = fake.snapshot();
            assert_eq!(entries.len(), 1);
            let (key, raw) = entries.iter().next().expect("record");
            assert_eq!(key, &key_for(Profile::Stored, None));
            assert!(!key.contains("docs"));
            assert!(!key.contains("mcp.example.test"));
            assert!(raw.contains(canonical_endpoint().as_str()));
            logout_docs(&harness.store_path, &unused_refresh()).expect("logout");
            assert!(resolve_docs(&harness.store_path, &server, &unused_refresh()).is_err());
            assert_eq!(
                status_at(&harness.store_path, "docs", &server),
                Status::NotSignedIn
            );
            // state.index is pruned on logout.
            assert!(
                read_state(&state_path(&harness.store_path))
                    .index
                    .is_empty()
            );
            let after_logout = epoch_at(&harness.store_path, &server);
            assert!(after_logout > epoch);
            logout_docs(&harness.store_path, &unused_refresh()).expect("second logout");
            assert_eq!(epoch_at(&harness.store_path, &server), after_logout);
            assert!(fake.snapshot().is_empty());
        });
    }

    #[test]
    fn stored_token_validation_never_echoes_the_secret() {
        let server = stored_server();
        let harness = Harness::new(&server);
        let fake = FakeBackend::new();
        with_fake_backend(fake.clone(), || {
            let missing = login_stored(&harness.store_path, None).unwrap_err();
            assert_eq!(missing, "a bearer token is required for stored auth");
            for bad in ["has space", "line\nbreak", "\u{7f}ctrl", ""] {
                let error = login_stored(&harness.store_path, Some(bad)).unwrap_err();
                assert_eq!(
                    error,
                    "bearer token must be 1 to 8192 printable ASCII characters without spaces"
                );
                assert!(!error.contains(bad) || bad.is_empty());
            }
            let huge = "a".repeat(MAX_TOKEN_BYTES + 1);
            assert!(login_stored(&harness.store_path, Some(&huge)).is_err());
            assert!(fake.snapshot().is_empty());
            // Surrounding whitespace is trimmed before validation.
            login_stored(&harness.store_path, Some("  token-abc-123456  ")).expect("trimmed");
            assert_eq!(
                resolve_docs(&harness.store_path, &server, &unused_refresh()).expect("resolve"),
                Some("token-abc-123456".to_owned())
            );
        });
    }

    #[test]
    fn reviewed_binding_rejects_config_change_and_concurrent_grant_change() {
        let server = stored_server();
        let harness = Harness::new(&server);
        let fake = FakeBackend::new();
        with_fake_backend(fake.clone(), || {
            let reviewed = review_at(&harness.store_path, "docs").expect("review");
            let other = Http::new("https://other.example.test/mcp", Auth::new_stored())
                .expect("other http");
            write_config(
                &harness.store_path,
                &Server::new_http(
                    "https://other.example.test/mcp",
                    other.endpoint,
                    other.auth,
                    true,
                ),
            );
            let cancel = AtomicBool::new(false);
            let mut present = |_: &str| {};
            let error = login_at(
                &harness.store_path,
                &reviewed,
                Some("token-123456789".to_owned()),
                &mut present,
                &cancel,
                &unused_refresh(),
            )
            .unwrap_err();
            assert_eq!(
                error,
                "server configuration changed during sign-in; nothing was saved"
            );
            assert!(fake.snapshot().is_empty());
            write_config(&harness.store_path, &server);
            let stale = review_at(&harness.store_path, "docs").expect("review");
            login_stored(&harness.store_path, Some("token-123456789")).expect("login");
            let error = login_at(
                &harness.store_path,
                &stale,
                Some("token-other-123456".to_owned()),
                &mut present,
                &cancel,
                &unused_refresh(),
            )
            .unwrap_err();
            assert_eq!(
                error,
                "credential changed during sign-in; nothing was saved"
            );
            assert_eq!(
                resolve_docs(&harness.store_path, &server, &unused_refresh()).expect("resolve"),
                Some("token-123456789".to_owned())
            );
        });
    }

    #[test]
    fn oauth_login_passes_present_lines_and_holds_no_lock_during_browser() {
        let server = oauth_server(Some("client-1"));
        let harness = Harness::new(&server);
        let fake = FakeBackend::new();
        with_fake_backend(fake.clone(), || {
            let key = key_for(Profile::OAuth, Some("client-1"));
            let loc = Location::for_store(&harness.store_path).expect("loc");
            let lines = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
            let seen = Arc::clone(&lines);
            let lock_key = key.clone();
            let backend = oauth_backend(
                move |present| {
                    let started = std::time::Instant::now();
                    credentials::with_store_lock(&loc, |_| Ok(())).expect("store lock is free");
                    credentials::with_refresh_lock(&loc, &lock_key, || Ok(()))
                        .expect("refresh lock is free");
                    assert!(started.elapsed() < std::time::Duration::from_secs(1));
                    let prompt = LoginPrompt {
                        resource: canonical_endpoint(),
                        issuer: "https://auth.example.test".to_owned(),
                        scopes: vec!["mcp".to_owned()],
                        url: "https://auth.example.test/authorize?state=x".to_owned(),
                    };
                    present(&prompt).expect("present");
                    seen.lock().expect("lines").push("waiting".to_owned());
                    Ok(fresh("oauth-access-1", Some("oauth-refresh-1")))
                },
                |_| Err(RefreshError::Transient("unexpected refresh".to_owned())),
                |_| Ok(()),
            );
            let reviewed = review_at(&harness.store_path, "docs").expect("review");
            let cancel = AtomicBool::new(false);
            let mut present = |line: &str| {
                lines.lock().expect("lines").push(line.to_owned());
            };
            login_at(
                &harness.store_path,
                &reviewed,
                None,
                &mut present,
                &cancel,
                &backend,
            )
            .expect("oauth login");
            let captured = lines.lock().expect("lines").clone();
            assert!(captured[0].starts_with("Resource: https://"));
            assert_eq!(captured[1], "Issuer: https://auth.example.test");
            assert_eq!(captured[2], "Scopes: mcp");
            assert_eq!(captured[3], "https://auth.example.test/authorize?state=x");
            assert_eq!(captured.last().map(String::as_str), Some("waiting"));
            assert_eq!(
                resolve_docs(&harness.store_path, &server, &unused_refresh()).expect("resolve"),
                Some("oauth-access-1".to_owned())
            );
            assert!(fake.snapshot().contains_key(&key));
        });
    }

    #[test]
    fn oauth_refresh_rotates_in_place_and_keeps_grant_epoch() {
        let server = oauth_server(Some("client-1"));
        let harness = Harness::new(&server);
        let fake = FakeBackend::new();
        with_fake_backend(fake.clone(), || {
            let old = expired("oauth-access-old", Some("oauth-refresh-1"));
            let turn = Arc::new(AtomicUsize::new(0));
            let seen = Arc::clone(&turn);
            let login_backend = oauth_backend(
                move |_| Ok(old.clone()),
                |_| Err(RefreshError::Transient("unexpected refresh".to_owned())),
                |_| Ok(()),
            );
            login_oauth(&harness.store_path, &login_backend).expect("oauth login");
            let epoch = epoch_at(&harness.store_path, &server);
            let refresh_backend = oauth_backend(
                |_| Err("unexpected login".to_owned()),
                move |old| {
                    assert_eq!(old.refresh_token.as_deref(), Some("oauth-refresh-1"));
                    assert_eq!(seen.fetch_add(1, Ordering::SeqCst), 0);
                    Ok(fresh("oauth-access-new", None))
                },
                |_| Ok(()),
            );
            assert_eq!(
                resolve_docs(&harness.store_path, &server, &refresh_backend).expect("resolve"),
                Some("oauth-access-new".to_owned())
            );
            assert_eq!(turn.load(Ordering::SeqCst), 1);
            assert_eq!(epoch_at(&harness.store_path, &server), epoch);
            assert_eq!(
                resolve_docs(&harness.store_path, &server, &refresh_backend)
                    .expect("resolve again"),
                Some("oauth-access-new".to_owned())
            );
            assert_eq!(turn.load(Ordering::SeqCst), 1);
            let raw = fake
                .snapshot()
                .get(&key_for(Profile::OAuth, Some("client-1")))
                .cloned()
                .expect("record");
            let record = parse_record_lenient(&raw).expect("record");
            assert!(!record.refresh_pending);
            match record.secret {
                Secret::OAuth { session } => {
                    assert_eq!(session.refresh_token.as_deref(), Some("oauth-refresh-1"));
                    assert_eq!(session.access_token, "oauth-access-new");
                }
                _ => panic!("expected an oauth record"),
            }
        });
    }

    #[test]
    fn unauthorized_single_flight_returns_already_rotated_token() {
        let server = oauth_server(Some("client-1"));
        let harness = Harness::new(&server);
        let fake = FakeBackend::new();
        with_fake_backend(fake.clone(), || {
            let login_backend = oauth_backend(
                |_| Ok(fresh("oauth-access-2", Some("oauth-refresh-2"))),
                |_| Err(RefreshError::Transient("unexpected refresh".to_owned())),
                |_| Ok(()),
            );
            login_oauth(&harness.store_path, &login_backend).expect("oauth login");
            let refresh_calls = Arc::new(AtomicUsize::new(0));
            let seen = Arc::clone(&refresh_calls);
            let refresh_backend = oauth_backend(
                |_| Err("unexpected login".to_owned()),
                move |_| {
                    seen.fetch_add(1, Ordering::SeqCst);
                    Ok(fresh("oauth-access-3", Some("oauth-refresh-3")))
                },
                |_| Ok(()),
            );
            assert_eq!(
                unauthorized_docs(
                    &harness.store_path,
                    &server,
                    "oauth-access-1",
                    &refresh_backend
                )
                .expect("unauthorized"),
                Some("oauth-access-2".to_owned())
            );
            assert_eq!(refresh_calls.load(Ordering::SeqCst), 0);
            assert_eq!(
                unauthorized_docs(
                    &harness.store_path,
                    &server,
                    "oauth-access-2",
                    &refresh_backend
                )
                .expect("unauthorized"),
                Some("oauth-access-3".to_owned())
            );
            assert_eq!(refresh_calls.load(Ordering::SeqCst), 1);
            assert_eq!(
                resolve_docs(&harness.store_path, &server, &refresh_backend).expect("resolve"),
                Some("oauth-access-3".to_owned())
            );
            assert_eq!(refresh_calls.load(Ordering::SeqCst), 1);
        });
    }

    #[test]
    fn transient_refresh_keeps_record_and_retries() {
        let server = oauth_server(Some("client-1"));
        let harness = Harness::new(&server);
        let fake = FakeBackend::new();
        with_fake_backend(fake.clone(), || {
            let old = expired("oauth-access-old", Some("oauth-refresh-old"));
            let login_backend = oauth_backend(
                move |_| Ok(old.clone()),
                |_| Err(RefreshError::Transient("unexpected refresh".to_owned())),
                |_| Ok(()),
            );
            login_oauth(&harness.store_path, &login_backend).expect("oauth login");
            let calls = Arc::new(AtomicUsize::new(0));
            let seen = Arc::clone(&calls);
            let transient = oauth_backend(
                |_| Err("unexpected login".to_owned()),
                move |_| {
                    seen.fetch_add(1, Ordering::SeqCst);
                    Err(RefreshError::Transient(
                        "token endpoint timed out".to_owned(),
                    ))
                },
                |_| Ok(()),
            );
            let error = resolve_docs(&harness.store_path, &server, &transient).unwrap_err();
            assert_eq!(error, "token endpoint timed out");
            assert_eq!(calls.load(Ordering::SeqCst), 1);
            // Record is preserved without refresh_pending lockout.
            let raw = fake
                .snapshot()
                .get(&key_for(Profile::OAuth, Some("client-1")))
                .cloned()
                .expect("record kept");
            assert!(!parse_record_lenient(&raw).expect("record").refresh_pending);
            // Subsequent retry succeeds.
            let recover = oauth_backend(
                |_| Err("unexpected login".to_owned()),
                |_| Ok(fresh("oauth-access-recovered", Some("oauth-refresh-new"))),
                |_| Ok(()),
            );
            assert_eq!(
                resolve_docs(&harness.store_path, &server, &recover).expect("recovered"),
                Some("oauth-access-recovered".to_owned())
            );
        });
    }

    #[test]
    fn terminal_refresh_cas_deletes_and_bumps_epoch() {
        let server = oauth_server(Some("client-1"));
        let harness = Harness::new(&server);
        let fake = FakeBackend::new();
        with_fake_backend(fake.clone(), || {
            let old = expired("oauth-access-old", Some("oauth-refresh-old"));
            let login_backend = oauth_backend(
                move |_| Ok(old.clone()),
                |_| Err(RefreshError::Transient("unexpected refresh".to_owned())),
                |_| Ok(()),
            );
            login_oauth(&harness.store_path, &login_backend).expect("oauth login");
            let epoch_before = epoch_at(&harness.store_path, &server);
            let terminal = oauth_backend(
                |_| Err("unexpected login".to_owned()),
                |_| Err(RefreshError::Terminal("invalid_grant".to_owned())),
                |_| Ok(()),
            );
            let err = resolve_docs(&harness.store_path, &server, &terminal).unwrap_err();
            assert_eq!(err, "authorization expired; sign in again");
            assert!(fake.snapshot().is_empty());
            assert!(epoch_at(&harness.store_path, &server) > epoch_before);
            assert_eq!(
                status_at(&harness.store_path, "docs", &server),
                Status::NotSignedIn
            );

            // If a newer login replaced the record while refresh ran, CAS must NOT delete it.
            let old2 = expired("oauth-access-old2", Some("oauth-refresh-old2"));
            login_oauth(
                &harness.store_path,
                &oauth_backend(
                    move |_| Ok(old2.clone()),
                    |_| Err(RefreshError::Transient("unexpected".to_owned())),
                    |_| Ok(()),
                ),
            )
            .expect("login2");
            let store_path = harness.store_path.clone();
            let racing = oauth_backend(
                |_| Err("unexpected login".to_owned()),
                move |_| {
                    let newer = oauth_backend(
                        |_| Ok(fresh("oauth-access-fresh", Some("oauth-refresh-fresh"))),
                        |_| Err(RefreshError::Transient("unexpected".to_owned())),
                        |_| Ok(()),
                    );
                    login_oauth(&store_path, &newer).expect("concurrent relogin");
                    Err(RefreshError::Terminal("invalid_grant".to_owned()))
                },
                |_| Ok(()),
            );
            let err = resolve_docs(&harness.store_path, &server, &racing).unwrap_err();
            assert_eq!(err, "credentials changed; connect again");
            assert_eq!(
                resolve_docs(&harness.store_path, &server, &unused_refresh()).expect("kept"),
                Some("oauth-access-fresh".to_owned())
            );
        });
    }

    #[test]
    fn large_token_envelope_fits_and_oversized_record_is_rejected_without_lockout() {
        let server = oauth_server(Some("client-1"));
        let harness = Harness::new(&server);
        let fake = FakeBackend::new();
        with_fake_backend(fake.clone(), || {
            let access = "a".repeat(8192);
            let refresh = "r".repeat(16 * 1024);
            let big = fresh(&access, Some(&refresh));
            login_oauth(
                &harness.store_path,
                &oauth_backend(
                    move |_| Ok(big.clone()),
                    |_| Err(RefreshError::Transient("unexpected".to_owned())),
                    |_| Ok(()),
                ),
            )
            .expect("24 KiB token envelope fits");
            assert_eq!(
                resolve_docs(&harness.store_path, &server, &unused_refresh()).expect("resolve"),
                Some(access)
            );

            // >48 KiB refresh response fails encode_record without locking out the old record.
            let old = expired("oauth-access-old", Some("oauth-refresh-old"));
            login_oauth(
                &harness.store_path,
                &oauth_backend(
                    move |_| Ok(old.clone()),
                    |_| Err(RefreshError::Transient("unexpected".to_owned())),
                    |_| Ok(()),
                ),
            )
            .expect("login");
            let huge = oauth_backend(
                |_| Err("unexpected login".to_owned()),
                move |_| {
                    let mut next = fresh(&"a".repeat(8192), Some(&"r".repeat(16 * 1024)));
                    next.scopes = (0..64)
                        .map(|i| format!("s{i:02}-{}", "x".repeat(252)))
                        .collect();
                    next.registration = Some(crate::mcp::oauth::register::Registration {
                        client_id: "client-1".to_owned(),
                        registration_access_token: Some("t".repeat(8192)),
                        registration_endpoint: None,
                        client_secret: Some("c".repeat(8192)),
                    });
                    Ok(next)
                },
                |_| Ok(()),
            );
            let error = resolve_docs(&harness.store_path, &server, &huge).unwrap_err();
            assert_eq!(error, "credential record is too large");
            let recover = oauth_backend(
                |_| Err("unexpected".to_owned()),
                |_| Ok(fresh("oauth-ok", Some("oauth-r"))),
                |_| Ok(()),
            );
            assert_eq!(
                resolve_docs(&harness.store_path, &server, &recover).expect("still works"),
                Some("oauth-ok".to_owned())
            );
        });
    }

    #[test]
    fn expired_without_refresh_grant_fails_closed() {
        let server = oauth_server(Some("client-1"));
        let harness = Harness::new(&server);
        let fake = FakeBackend::new();
        with_fake_backend(fake.clone(), || {
            let old = expired("oauth-access-old", None);
            let login_backend = oauth_backend(
                move |_| Ok(old.clone()),
                |_| Err(RefreshError::Transient("unexpected refresh".to_owned())),
                |_| Ok(()),
            );
            login_oauth(&harness.store_path, &login_backend).expect("oauth login");
            assert_eq!(
                resolve_docs(&harness.store_path, &server, &unused_refresh()).unwrap_err(),
                "sign-in for docs expired; sign in again"
            );
            assert_eq!(
                unauthorized_docs(
                    &harness.store_path,
                    &server,
                    "oauth-access-old",
                    &unused_refresh()
                )
                .expect("unauthorized"),
                None
            );
            assert_eq!(
                status_at(&harness.store_path, "docs", &server),
                Status::Expired
            );
            assert_eq!(Status::Expired.label(), "expired");
            assert_eq!(
                Status::Expired.reason().as_deref(),
                Some("sign-in expired; sign in again")
            );
        });
    }

    #[test]
    fn concurrent_logout_never_resurrects_a_session() {
        let server = oauth_server(Some("client-1"));
        let harness = Harness::new(&server);
        let fake = FakeBackend::new();
        with_fake_backend(fake.clone(), || {
            let login_backend = oauth_backend(
                |_| Ok(fresh("oauth-access-1", Some("oauth-refresh-1"))),
                |_| Err(RefreshError::Transient("unexpected refresh".to_owned())),
                |_| Ok(()),
            );
            login_oauth(&harness.store_path, &login_backend).expect("oauth login");
            logout_docs(&harness.store_path, &local_logout_backend()).expect("logout");
            assert!(fake.snapshot().is_empty());
            let refresh_calls = Arc::new(AtomicUsize::new(0));
            let seen = Arc::clone(&refresh_calls);
            let spy = oauth_backend(
                |_| Err("unexpected login".to_owned()),
                move |_| {
                    seen.fetch_add(1, Ordering::SeqCst);
                    Ok(fresh("oauth-access-2", Some("oauth-refresh-2")))
                },
                |_| Ok(()),
            );
            assert_eq!(
                resolve_docs(&harness.store_path, &server, &spy).unwrap_err(),
                "not signed in to docs"
            );
            assert_eq!(
                unauthorized_docs(&harness.store_path, &server, "oauth-access-1", &spy)
                    .unwrap_err(),
                "not signed in to docs"
            );
            assert_eq!(refresh_calls.load(Ordering::SeqCst), 0);
            assert!(fake.snapshot().is_empty());
        });
    }

    #[test]
    fn browser_login_after_concurrent_logout_saves_nothing() {
        let server = oauth_server(Some("client-1"));
        let harness = Harness::new(&server);
        let fake = FakeBackend::new();
        with_fake_backend(fake.clone(), || {
            let first = oauth_backend(
                |_| Ok(fresh("oauth-access-1", Some("oauth-refresh-1"))),
                |_| Err(RefreshError::Transient("unexpected refresh".to_owned())),
                |_| Ok(()),
            );
            login_oauth(&harness.store_path, &first).expect("oauth login");
            let store_path = harness.store_path.clone();
            let racing = oauth_backend(
                move |_| {
                    let reviewed = review_logout_at(&store_path, "docs").expect("review");
                    logout_with(&store_path, &reviewed, &local_logout_backend()).expect("logout");
                    Ok(fresh("oauth-access-2", Some("oauth-refresh-2")))
                },
                |_| Err(RefreshError::Transient("unexpected refresh".to_owned())),
                |_| Ok(()),
            );
            let error = login_oauth(&harness.store_path, &racing).unwrap_err();
            assert_eq!(
                error,
                "credential changed during sign-in; nothing was saved"
            );
            assert!(fake.snapshot().is_empty());
        });
    }

    #[test]
    fn logout_deletes_locally_before_remote_revocation() {
        let server = oauth_server(Some("client-1"));
        let harness = Harness::new(&server);
        let fake = FakeBackend::new();
        with_fake_backend(fake.clone(), || {
            let login_backend = oauth_backend(
                |_| Ok(fresh("oauth-access-1", Some("oauth-refresh-1"))),
                |_| Err(RefreshError::Transient("unexpected refresh".to_owned())),
                |_| Ok(()),
            );
            login_oauth(&harness.store_path, &login_backend).expect("oauth login");
            let revoke_seen = Arc::new(AtomicUsize::new(0));
            let seen = Arc::clone(&revoke_seen);
            let store_key = key_for(Profile::OAuth, Some("client-1"));
            let fail_revoke = oauth_backend(
                |_| Err("unexpected login".to_owned()),
                |_| Err(RefreshError::Transient("unexpected refresh".to_owned())),
                move |session| {
                    assert_eq!(session.refresh_token.as_deref(), Some("oauth-refresh-1"));
                    assert!(credentials::get(&store_key).expect("vault").is_none());
                    seen.fetch_add(1, Ordering::SeqCst);
                    Err("revocation rejected: server_error".to_owned())
                },
            );
            let error = logout_docs(&harness.store_path, &fail_revoke).unwrap_err();
            assert_eq!("signed out locally; token revocation failed", error);
            assert_eq!(revoke_seen.load(Ordering::SeqCst), 1);
            assert!(fake.snapshot().is_empty());
            assert_eq!(
                status_at(&harness.store_path, "docs", &server),
                Status::NotSignedIn
            );
        });
    }

    #[test]
    fn grant_epoch_cache_heals_from_vault_without_secrets() {
        let server = stored_server();
        let harness = Harness::new(&server);
        let fake = FakeBackend::new();
        with_fake_backend(fake.clone(), || {
            login_stored(&harness.store_path, Some("stored-secret-token-123456")).expect("login");
            let epoch = epoch_at(&harness.store_path, &server);
            let state_file = state_path(&harness.store_path);
            let text = fs::read_to_string(&state_file).expect("state file");
            assert!(!text.contains("stored-secret-token-123456"));
            assert!(!text.contains("docs"));
            assert!(!text.contains("mcp.example.test"));
            #[cfg(unix)]
            {
                let mode = fs::symlink_metadata(&state_file).expect("meta").mode() & 0o777;
                assert_eq!(mode, 0o600);
                let dir_mode = fs::symlink_metadata(state_file.parent().expect("dir"))
                    .expect("meta")
                    .mode()
                    & 0o777;
                assert_eq!(dir_mode, 0o700);
            }
            fs::remove_file(&state_file).expect("remove cache");
            assert_eq!(epoch_at(&harness.store_path, &server), epoch);
            assert!(state_file.exists());
            assert_eq!(epoch_at(&harness.store_path, &server), epoch);
        });
    }

    #[test]
    fn redaction_secrets_lists_access_refresh_and_client_secret_longest_first() {
        let server = oauth_server(Some("client-1"));
        let harness = Harness::new(&server);
        let fake = FakeBackend::new();
        with_fake_backend(fake.clone(), || {
            let mut value = fresh(
                "access-token-value-1234567890",
                Some("refresh-token-value-abcdefgh"),
            );
            value.registration = Some(crate::mcp::oauth::register::Registration {
                client_id: "client-1".to_owned(),
                registration_access_token: None,
                registration_endpoint: None,
                client_secret: Some("client-secret-value-098765".to_owned()),
            });
            let login_backend = oauth_backend(
                move |_| Ok(value.clone()),
                |_| Err(RefreshError::Transient("unexpected refresh".to_owned())),
                |_| Ok(()),
            );
            login_oauth(&harness.store_path, &login_backend).expect("oauth login");
            let secrets = redaction_secrets_at(&harness.store_path, "docs", &server);
            assert_eq!(
                secrets,
                vec![
                    "access-token-value-1234567890".to_owned(),
                    "refresh-token-value-abcdefgh".to_owned(),
                    "client-secret-value-098765".to_owned(),
                ]
            );
            let stored = stored_server();
            assert!(redaction_secrets_at(&harness.store_path, "other", &stored).is_empty());
        });
    }

    #[test]
    fn status_classifies_every_auth_kind() {
        let anonymous = Server::new_http(
            RAW_ENDPOINT,
            Endpoint::parse(RAW_ENDPOINT).expect("endpoint"),
            Auth::None,
            true,
        );
        assert_eq!(status("docs", &anonymous), Status::Anonymous);
        assert_eq!(Status::Anonymous.label(), "anonymous");
        assert_eq!(Status::Anonymous.reason(), None);
        let env = Server::new_http(
            RAW_ENDPOINT,
            Endpoint::parse(RAW_ENDPOINT).expect("endpoint"),
            Auth::new_bearer_env("DOCS_TOKEN").expect("env auth"),
            true,
        );
        assert_eq!(
            status("docs", &env),
            Status::Env {
                source: "DOCS_TOKEN".to_owned()
            }
        );
        assert_eq!(
            Status::Env {
                source: String::new()
            }
            .label(),
            "environment variable"
        );
    }

    #[test]
    fn unavailable_store_fails_closed_without_leaking() {
        let server = stored_server();
        let harness = Harness::new(&server);
        let unavailable = FakeBackend::unavailable("keyring locked");
        with_fake_backend(unavailable, || {
            let current = status_at(&harness.store_path, "docs", &server);
            assert!(matches!(current, Status::Unavailable { .. }));
            assert_eq!(current.label(), "credential store unavailable");
            let reason = current.reason().expect("reason");
            assert!(reason.contains("OS credential store is unavailable"));
            let error = resolve_optional_at(&harness.store_path, "docs", &server).unwrap_err();
            assert!(error.contains("OS credential store is unavailable"));
            assert_eq!(
                unauthorized_docs(
                    &harness.store_path,
                    &server,
                    "some-token",
                    &unused_refresh()
                )
                .expect("unauthorized"),
                None
            );
            assert!(grant_epoch_at(&harness.store_path, "docs", &server).is_err());
            assert!(redaction_secrets_at(&harness.store_path, "docs", &server).is_empty());
            assert!(review_at(&harness.store_path, "docs").is_err());
        });
    }

    #[test]
    fn cancelled_login_reports_cancelled_and_saves_nothing() {
        let server = oauth_server(Some("client-1"));
        let harness = Harness::new(&server);
        let fake = FakeBackend::new();
        with_fake_backend(fake.clone(), || {
            let cancel = Arc::new(AtomicBool::new(false));
            let flag = Arc::clone(&cancel);
            let backend = oauth_backend(
                move |_| {
                    flag.store(true, Ordering::SeqCst);
                    Err("login cancelled".to_owned())
                },
                |_| Err(RefreshError::Transient("unexpected refresh".to_owned())),
                |_| Ok(()),
            );
            let reviewed = review_at(&harness.store_path, "docs").expect("review");
            let mut present = |_: &str| {};
            let error = login_at(
                &harness.store_path,
                &reviewed,
                None,
                &mut present,
                &cancel,
                &backend,
            )
            .unwrap_err();
            assert_eq!(error, "sign-in was cancelled");
            assert!(fake.snapshot().is_empty());
            let cancelled = AtomicBool::new(true);
            let stored_harness = Harness::new(&stored_server());
            let reviewed = review_at(&stored_harness.store_path, "docs").expect("review");
            let error = login_at(
                &stored_harness.store_path,
                &reviewed,
                Some("token-123456789".to_owned()),
                &mut present,
                &cancelled,
                &unused_refresh(),
            )
            .unwrap_err();
            assert_eq!(error, "sign-in was cancelled");
            assert!(fake.snapshot().is_empty());
        });
    }

    #[test]
    fn purge_removes_every_record_for_a_name_across_profiles_and_endpoints() {
        let harness = Harness::new(&stored_server());
        let fake = FakeBackend::new();
        with_fake_backend(fake.clone(), || {
            login_stored(&harness.store_path, Some("stored-token-123456789")).expect("stored");
            let other_url = "https://other.example.test/mcp";
            let other_auth = Auth::new_oauth(Some("client-1")).expect("oauth auth");
            let other_http = Http::new(other_url, other_auth).expect("other http");
            let other_server =
                Server::new_http(other_url, other_http.endpoint, other_http.auth, true);
            write_config(&harness.store_path, &other_server);
            let mut oauth_session = fresh("oauth-access-purge", Some("oauth-refresh-purge"));
            oauth_session.resource = Endpoint::parse(other_url).expect("endpoint").url();
            let login_backend = oauth_backend(
                move |_| Ok(oauth_session.clone()),
                |_| Err(RefreshError::Transient("unexpected refresh".to_owned())),
                |_| Ok(()),
            );
            login_oauth(&harness.store_path, &login_backend).expect("oauth login");
            assert_eq!(fake.snapshot().len(), 2);
            let stored_epoch = epoch_at(&harness.store_path, &stored_server());
            let oauth_epoch = epoch_at(&harness.store_path, &other_server);
            purge_with(&harness.store_path, "other", &unused_refresh()).expect("other purge");
            assert_eq!(fake.snapshot().len(), 2);
            let revoked = Arc::new(AtomicUsize::new(0));
            let seen = Arc::clone(&revoked);
            let probe = Arc::clone(&fake);
            let revoking = oauth_backend(
                |_| Err("unexpected login".to_owned()),
                |_| Err(RefreshError::Transient("unexpected refresh".to_owned())),
                move |session| {
                    assert_eq!(session.access_token, "oauth-access-purge");
                    assert!(probe.snapshot().is_empty());
                    seen.fetch_add(1, Ordering::SeqCst);
                    Ok(())
                },
            );
            purge_with(&harness.store_path, "docs", &revoking).expect("purge");
            assert_eq!(revoked.load(Ordering::SeqCst), 1);
            assert!(fake.snapshot().is_empty());
            assert!(
                resolve_docs(&harness.store_path, &stored_server(), &unused_refresh()).is_err()
            );
            assert!(resolve_docs(&harness.store_path, &other_server, &unused_refresh()).is_err());
            assert!(epoch_at(&harness.store_path, &stored_server()) > stored_epoch);
            assert!(epoch_at(&harness.store_path, &other_server) > oauth_epoch);
            purge_with(&harness.store_path, "docs", &unused_refresh()).expect("second purge");
            assert!(fake.snapshot().is_empty());
            let state_text = fs::read_to_string(state_path(&harness.store_path)).expect("state");
            assert!(!state_text.contains("docs"));
            assert!(!state_text.contains("mcp.example.test"));
        });
    }

    #[test]
    fn purge_of_anonymous_or_unused_entries_skips_the_keyring() {
        let anonymous = Server::new_http(
            RAW_ENDPOINT,
            Endpoint::parse(RAW_ENDPOINT).expect("endpoint"),
            Auth::None,
            true,
        );
        let harness = Harness::new(&anonymous);
        let unavailable = FakeBackend::unavailable("keyring locked");
        with_fake_backend(unavailable, || {
            purge_with(&harness.store_path, "docs", &unused_refresh()).expect("anonymous purge");
        });
        let stored_harness = Harness::new(&stored_server());
        let unavailable = FakeBackend::unavailable("keyring locked");
        // With absent state.json, a stored entry cannot rule out an orphaned
        // secret in a locked keyring, so it fails closed when keyring is pinned.
        with_fake_backend(unavailable, || {
            let err =
                purge_with(&stored_harness.store_path, "docs", &unused_refresh()).unwrap_err();
            assert!(err.contains("OS credential store is unavailable"), "{err}");
        });
        // Under auto fallback to file, an absent credential file succeeds cleanly.
        let probe_dir = tempfile::tempdir().unwrap();
        with_keyring_probe(
            probe_dir.path().join("locks"),
            FakeBackend::unavailable("keyring locked"),
            || {
                purge_with(&stored_harness.store_path, "docs", &unused_refresh())
                    .expect("auto fallback purge");
            },
        );
        let signed_harness = Harness::new(&stored_server());
        let fake = FakeBackend::new();
        with_fake_backend(fake.clone(), || {
            login_stored(&signed_harness.store_path, Some("stored-token-123456789"))
                .expect("login");
        });
        let unavailable = FakeBackend::unavailable("keyring locked");
        with_fake_backend(unavailable, || {
            let error =
                purge_with(&signed_harness.store_path, "docs", &unused_refresh()).unwrap_err();
            assert!(error.contains("OS credential store is unavailable"));
        });
    }

    #[test]
    fn purge_falls_back_to_the_current_binding_for_records_without_an_index() {
        let harness = Harness::new(&stored_server());
        let fake = FakeBackend::new();
        with_fake_backend(fake.clone(), || {
            login_stored(&harness.store_path, Some("stored-token-123456789")).expect("login");
            let state_file = state_path(&harness.store_path);
            let mut state = read_state(&state_file);
            state.index.clear();
            write_state(&state_file, &state).expect("rewrite state");
            purge_with(&harness.store_path, "docs", &unused_refresh()).expect("legacy purge");
            // Also when state.json is deleted completely, deterministic purge removes it.
            assert!(fake.snapshot().is_empty());
            assert!(
                resolve_docs(&harness.store_path, &stored_server(), &unused_refresh()).is_err()
            );
            login_stored(&harness.store_path, Some("stored-secret-token-999999")).expect("relogin");
            fs::remove_file(&state_file).expect("delete state.json");
            purge_with(&harness.store_path, "docs", &unused_refresh()).expect("purge no state");
            assert!(fake.snapshot().is_empty());
        });
    }

    #[test]
    fn purge_reports_local_success_when_remote_revocation_fails() {
        let server = oauth_server(Some("client-1"));
        let harness = Harness::new(&server);
        let fake = FakeBackend::new();
        with_fake_backend(fake.clone(), || {
            let login_backend = oauth_backend(
                |_| Ok(fresh("oauth-access-purge", Some("oauth-refresh-purge"))),
                |_| Err(RefreshError::Transient("unexpected refresh".to_owned())),
                |_| Ok(()),
            );
            login_oauth(&harness.store_path, &login_backend).expect("oauth login");
            let failing = oauth_backend(
                |_| Err("unexpected login".to_owned()),
                |_| Err(RefreshError::Transient("unexpected refresh".to_owned())),
                |_| Err("revocation rejected: server_error".to_owned()),
            );
            let error = purge_with(&harness.store_path, "docs", &failing).unwrap_err();
            assert_eq!(error, "signed out locally; token revocation failed");
            assert!(fake.snapshot().is_empty());
            assert_eq!(
                status_at(&harness.store_path, "docs", &server),
                Status::NotSignedIn
            );
        });
    }

    #[test]
    fn client_id_key_isolation_and_corrupt_record_status() {
        let k_none = key_for(Profile::OAuth, None);
        let k_one = key_for(Profile::OAuth, Some("client-1"));
        let k_two = key_for(Profile::OAuth, Some("client-2"));
        assert_ne!(k_none, k_one);
        assert_ne!(k_one, k_two);

        let s1 = oauth_server(Some("client-1"));
        let s2 = oauth_server(Some("client-2"));
        let harness = Harness::new(&s1);
        let fake = FakeBackend::new();
        with_fake_backend(fake.clone(), || {
            login_oauth(
                &harness.store_path,
                &oauth_backend(
                    |_| Ok(fresh("tok-c1", Some("ref-c1"))),
                    |_| Err(RefreshError::Transient("unexpected".to_owned())),
                    |_| Ok(()),
                ),
            )
            .expect("login c1");
            assert!(matches!(
                status_at(&harness.store_path, "docs", &s1),
                Status::SignedIn { .. }
            ));
            assert_eq!(
                status_at(&harness.store_path, "docs", &s2),
                Status::NotSignedIn
            );
            let summary = session_summary_at(&harness.store_path, "docs", &s1)
                .unwrap()
                .expect("summary");
            assert_eq!(summary.client_id, "client-1");
            assert_eq!(summary.issuer, "https://auth.example.test");
            assert_eq!(
                active_store_label_at(&harness.store_path).unwrap(),
                "OS keyring"
            );

            // Corrupt record reports NotSignedIn (not Unavailable).
            credentials::set(&k_one, "{corrupt json").unwrap();
            assert_eq!(
                status_at(&harness.store_path, "docs", &s1),
                Status::NotSignedIn
            );
        });
    }

    #[test]
    fn stored_http_headers_lifecycle_and_loopback_auth() {
        let mut headers = BTreeMap::new();
        headers.insert("X-Api-Key".to_owned(), "@stored".to_owned());
        headers.insert("X-Tenant".to_owned(), "public-tenant".to_owned());
        let http = Http::with_headers(
            "http://127.0.0.1:8080/mcp",
            Auth::new_stored_with(Some("X-Auth"), None).unwrap(),
            headers,
            BTreeMap::new(),
        )
        .expect("loopback with stored auth and headers");
        let server = Server::with_enabled(crate::mcp::store::Transport::Http(http), true);

        let dir = tempfile::tempdir().unwrap();
        #[cfg(unix)]
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let store_path = dir.path().join("mcp.toml");
        let mut cfg = Config::empty();
        cfg.credentials_store = CredentialsStore::File;
        cfg.servers.insert("docs".to_owned(), server.clone());
        fs::write(&store_path, cfg.to_bytes().unwrap()).unwrap();
        #[cfg(unix)]
        fs::set_permissions(&store_path, fs::Permissions::from_mode(0o600)).unwrap();

        assert!(
            active_store_label_at(&store_path)
                .unwrap()
                .starts_with("file (")
        );
        assert_eq!(
            headers_revision_at(&store_path, "docs", &server).unwrap(),
            0
        );
        assert_eq!(
            header_status_at(&store_path, "docs", &server, "x-api-key").unwrap(),
            Status::NotSignedIn
        );
        assert!(header_status_at(&store_path, "docs", &server, "X-Tenant").is_err());

        login_header_at(&store_path, "docs", &server, "x-api-key", "secret\tval").unwrap();
        assert_eq!(
            header_status_at(&store_path, "docs", &server, "X-Api-Key").unwrap(),
            Status::SignedIn { expires_at: None }
        );
        let rev1 = headers_revision_at(&store_path, "docs", &server).unwrap();
        assert!(rev1 > 0);
        let loaded = load_headers_at(&store_path, "docs", &server).unwrap();
        assert_eq!(
            loaded.get("X-Api-Key").map(String::as_str),
            Some("secret\tval")
        );
        assert!(
            redaction_secrets_at(&store_path, "docs", &server).contains(&"secret\tval".to_owned())
        );

        // Logout clears stored header and bumps header revision.
        let report = logout_report_at(&store_path, "docs").unwrap();
        assert_eq!(report.remote(), RemoteRevocation::NotNeeded);
        assert_eq!(
            header_status_at(&store_path, "docs", &server, "X-Api-Key").unwrap(),
            Status::NotSignedIn
        );
        assert!(headers_revision_at(&store_path, "docs", &server).unwrap() > rev1);

        // Purge also clears stored header.
        login_header_at(&store_path, "docs", &server, "X-Api-Key", "secret-2").unwrap();
        purge_at(&store_path, "docs").unwrap();
        assert_eq!(
            header_status_at(&store_path, "docs", &server, "X-Api-Key").unwrap(),
            Status::NotSignedIn
        );

        // resolve_env enforces MAX_TOKEN_BYTES.
        let huge = OsString::from("a".repeat(MAX_TOKEN_BYTES + 1));
        assert!(resolve_env_value("TOK", "Bearer ", Some(huge)).is_err());
    }

    #[test]
    fn store_lock_is_not_held_during_oauth_refresh() {
        let dir = tempfile::tempdir().unwrap();
        #[cfg(unix)]
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let store_path = dir.path().join("mcp.toml");
        let oauth_srv = oauth_server(Some("client-1"));
        let other_srv = stored_server();
        let mut cfg = Config::empty();
        cfg.credentials_store = CredentialsStore::File;
        cfg.servers.insert("docs".to_owned(), oauth_srv.clone());
        cfg.servers.insert("other".to_owned(), other_srv);
        fs::write(&store_path, cfg.to_bytes().unwrap()).unwrap();
        #[cfg(unix)]
        fs::set_permissions(&store_path, fs::Permissions::from_mode(0o600)).unwrap();

        let old = expired("old-tok", Some("ref-1"));
        login_oauth(
            &store_path,
            &oauth_backend(
                move |_| Ok(old.clone()),
                |_| Err(RefreshError::Transient("unexpected".to_owned())),
                |_| Ok(()),
            ),
        )
        .expect("seed oauth");

        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let entered_tx = std::sync::Mutex::new(entered_tx);
        let release_rx = std::sync::Mutex::new(release_rx);
        let refresh_backend = oauth_backend(
            |_| Err("unexpected".to_owned()),
            move |_| {
                entered_tx.lock().unwrap().send(()).unwrap();
                release_rx.lock().unwrap().recv().unwrap();
                Ok(fresh("new-tok", Some("ref-2")))
            },
            |_| Ok(()),
        );
        let p1 = store_path.clone();
        let s1 = oauth_srv.clone();
        let handle =
            std::thread::spawn(move || resolve_with_at(&p1, "docs", &s1, &refresh_backend));
        entered_rx.recv().unwrap();

        // While refresh is paused, another server can acquire store.lock and log in.
        let reviewed = review_at(&store_path, "other").unwrap();
        login_stored_at(
            &store_path,
            &reviewed,
            "other-secret-123".to_owned(),
            &AtomicBool::new(false),
        )
        .expect("other login completes without waiting for refresh");

        release_tx.send(()).unwrap();
        assert_eq!(handle.join().unwrap().unwrap().as_deref(), Some("new-tok"));
    }

    #[test]
    fn login_oauth_with_passes_options_and_events() {
        let auth = Auth::new_oauth_with(
            Some("client-1"),
            None,
            vec!["read".to_owned(), "write".to_owned()],
            Some(9876),
            Some(120),
        )
        .unwrap();
        let http = Http::new(RAW_ENDPOINT, auth).unwrap();
        let server = Server::with_enabled(crate::mcp::store::Transport::Http(http), true);
        let harness = Harness::new(&server);
        let fake = FakeBackend::new();
        with_fake_backend(fake, || {
            let reviewed = review_at(&harness.store_path, "docs").unwrap();
            let backend = OAuthBackend {
                login: Arc::new(|_url, opts, on_event, _cancel| {
                    assert_eq!(opts.client_id.as_deref(), Some("client-1"));
                    assert_eq!(opts.scopes, vec!["read", "write"]);
                    assert_eq!(opts.callback_port, Some(9876));
                    assert_eq!(opts.login_timeout, Duration::from_secs(120));
                    assert!(!opts.open_browser);
                    on_event(LoginEvent::Prompt(LoginPrompt {
                        resource: canonical_endpoint(),
                        issuer: "https://auth.example.test".to_owned(),
                        scopes: opts.scopes,
                        url: "https://auth.example.test/auth".to_owned(),
                    }))?;
                    on_event(LoginEvent::Browser {
                        attempted: false,
                        opened: false,
                    })?;
                    Ok(fresh("tok", None))
                }),
                refresh: Arc::new(|_, _, _| Err(RefreshError::Transient("unused".to_owned()))),
                revoke: Arc::new(|_, _, _| Ok(())),
            };
            let mut events = Vec::new();
            let mut on_event = |ev: LoginEvent| -> Result<(), String> {
                match ev {
                    LoginEvent::Prompt(_) => events.push("prompt"),
                    LoginEvent::Browser { attempted, opened } => {
                        assert!(!attempted && !opened);
                        events.push("browser");
                    }
                }
                Ok(())
            };
            login_oauth_with_backend(
                &harness.store_path,
                &reviewed,
                OAuthLoginParams {
                    open_browser: false,
                    manual_callback: None,
                },
                &mut on_event,
                &AtomicBool::new(false),
                &backend,
            )
            .expect("login");
            assert_eq!(events, vec!["prompt", "browser"]);
        });
    }
}
