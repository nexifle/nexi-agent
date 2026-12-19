//! Shared HTTP credential management for MCP servers.
//!
//! Stored bearer tokens and native OAuth sessions live only in the operating
//! system credential store (`credentials`). This module owns the opaque vault
//! key, the versioned record envelope, the exact reviewed config binding, the
//! cross-process serialization of writes, and the grant-epoch cache that lets
//! the manager detect a login or logout from another process without polling
//! the OS keyring.
//!
//! Invariants:
//! - No secret ever appears in an error message, key, state file or log.
//! - Every use re-validates the stored binding (name, canonical endpoint,
//!   profile, OAuth resource/client). Anything else fails closed.
//! - The credential lock is never held while the OAuth browser flow runs.
//! - Refresh rotation replaces the stored session in place and keeps the grant
//!   epoch; login and logout change the grant epoch.
//! - The vault record is authoritative; the epoch cache is a cheap,
//!   non-secret mirror that is healed from the vault when missing.

use crate::mcp::credentials;
use crate::mcp::oauth::{self, LoginPrompt, Session};
use crate::mcp::store::{Auth, Http, Scheme, Server, Store};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

const KEY_PREFIX: &str = "mcp-auth";
const KEY_DOMAIN: &str = "nexi.mcp.auth.v1";
const RECORD_VERSION: u32 = 1;
const STATE_VERSION: u32 = 1;
const STATE_DIR: &str = "mcp-auth";
const STATE_FILE: &str = "state.json";
const MAX_STATE_KEYS: usize = 512;
const MAX_STATE_BYTES: usize = 64 * 1024;
const MAX_RECORD_BYTES: usize = 16 * 1024;
const MAX_TOKEN_BYTES: usize = 8192;
/// Refresh an OAuth access token this many seconds before it expires.
const REFRESH_SKEW_SECS: u64 = 60;
const PRIVATE_DIR_MODE: u32 = 0o700;
const PRIVATE_FILE_MODE: u32 = 0o600;
const SHARED_WRITE_BITS: u32 = 0o022;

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
    name: String,
    server: Server,
    endpoint: String,
    /// Set for login (one profile); `None` for logout (every profile).
    profile: Option<Profile>,
    client_id: Option<String>,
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
}

impl Binding {
    fn key(&self) -> String {
        vault_key(&self.name, &self.endpoint, self.profile.as_str())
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
        Option<&str>,
        &mut dyn FnMut(&LoginPrompt) -> Result<(), String>,
        &AtomicBool,
    ) -> Result<Session, String>
    + Send
    + Sync;
type OAuthRefreshFn = dyn Fn(&Session) -> Result<Session, String> + Send + Sync;
type OAuthRevokeFn = dyn Fn(&Session) -> Result<(), String> + Send + Sync;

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
            login: Arc::new(oauth::login),
            refresh: Arc::new(oauth::refresh),
            revoke: Arc::new(oauth::revoke),
        }
    }
}

/// Vault key for one binding: opaque, stable, contains no name or URL bytes.
fn vault_key(name: &str, endpoint: &str, profile: &str) -> String {
    let mut material =
        Vec::with_capacity(KEY_DOMAIN.len() + name.len() + endpoint.len() + profile.len() + 3);
    material.extend_from_slice(KEY_DOMAIN.as_bytes());
    material.push(b'\n');
    material.extend_from_slice(name.as_bytes());
    material.push(b'\n');
    material.extend_from_slice(endpoint.as_bytes());
    material.push(b'\n');
    material.extend_from_slice(profile.as_bytes());
    let digest = ring::digest::digest(&ring::digest::SHA256, &material);
    let mut key = String::with_capacity(KEY_PREFIX.len() + 1 + 64);
    key.push_str(KEY_PREFIX);
    key.push('-');
    for byte in digest.as_ref() {
        use std::fmt::Write as _;
        let _ = write!(key, "{byte:02x}");
    }
    key
}

fn default_store_path() -> Result<PathBuf, String> {
    crate::mcp::store::default_path().map_err(|error| error.to_string())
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

/// Build the binding for a stored/OAuth HTTP entry. Anonymous and environment
/// backed entries have no vault binding.
fn binding_from(name: &str, http: &Http) -> Result<Binding, String> {
    let profile = match &http.auth {
        Auth::Stored => Profile::Stored,
        Auth::OAuth { .. } => Profile::OAuth,
        Auth::None | Auth::BearerEnv { .. } => {
            return Err(format!(
                "{name} does not use stored or oauth authentication"
            ));
        }
    };
    if http.endpoint.scheme != Scheme::Https {
        return Err("plain HTTP requires anonymous access".to_owned());
    }
    Ok(Binding {
        name: name.to_owned(),
        endpoint: http.endpoint.url(),
        profile,
        client_id: http.auth.client_id().map(str::to_owned),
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

fn review_at(store_path: &Path, name: &str) -> Result<Reviewed, String> {
    let server = load_server(store_path, name)?;
    let Some(http) = server.http() else {
        return Err("stdio servers store child environment values, not HTTP login".to_owned());
    };
    let binding = binding_from(name, http)?;
    let epoch = grant_epoch_for(store_path, &binding)?;
    Ok(Reviewed {
        name: name.to_owned(),
        server,
        endpoint: binding.endpoint,
        profile: Some(binding.profile),
        client_id: binding.client_id,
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
        name: name.to_owned(),
        server,
        endpoint,
        profile: None,
        client_id: None,
        epoch: 0,
    })
}

/// Review the configured HTTP entry before any secret prompt or OAuth flow.
pub(crate) fn review(name: &str) -> Result<Reviewed, String> {
    review_at(&default_store_path()?, name)
}

/// Sign in to a configured server, reviewing the entry first.
pub(crate) fn login(
    name: &str,
    token: Option<String>,
    present: &mut dyn FnMut(&str),
    cancel: &AtomicBool,
) -> Result<(), String> {
    let store_path = default_store_path()?;
    let reviewed = review_at(&store_path, name)?;
    login_at(
        &store_path,
        &reviewed,
        token,
        present,
        cancel,
        &OAuthBackend::system(),
    )
}

/// Sign in against an entry reviewed before the secret prompt.
pub(crate) fn login_reviewed(
    reviewed: &Reviewed,
    token: Option<String>,
    present: &mut dyn FnMut(&str),
    cancel: &AtomicBool,
) -> Result<(), String> {
    let store_path = default_store_path()?;
    login_at(
        &store_path,
        reviewed,
        token,
        present,
        cancel,
        &OAuthBackend::system(),
    )
}

/// Sign out of a configured HTTP server; idempotent when nothing is stored.
pub(crate) fn logout(name: &str) -> Result<(), String> {
    logout_report(name).map(|_| ())
}

/// Sign out and report what happened at the authorization server.
pub(crate) fn logout_report(name: &str) -> Result<LogoutReport, String> {
    let store_path = default_store_path()?;
    let reviewed = review_logout_at(&store_path, name)?;
    logout_at(&store_path, &reviewed, &OAuthBackend::system()).map(|remote| LogoutReport { remote })
}

/// Safe credential state of one configured HTTP entry (one vault read, no
/// network and never a panic).
pub(crate) fn status(name: &str, server: &Server) -> Status {
    status_inner(name, server)
}

/// Cheap cross-process grant epoch: changes on login and logout (never on a
/// refresh rotation). Reads only the non-secret cache when present.
pub(crate) fn grant_epoch(name: &str, server: &Server) -> Result<u64, String> {
    let store_path = default_store_path()?;
    grant_epoch_at(&store_path, name, server)
}

/// Resolve the credential for the next request. `Ok(None)` only for anonymous
/// entries; every failure fails closed with a safe message.
pub(crate) fn resolve_optional(name: &str, server: &Server) -> Result<Option<String>, String> {
    resolve_with(name, server, &OAuthBackend::system())
}

/// Invalidate or rotate `failed_token` after a 401. Single-flight under the
/// per-key credential lock; never replays the failed request.
pub(crate) fn unauthorized(
    name: &str,
    server: &Server,
    failed_token: &str,
) -> Result<Option<String>, String> {
    unauthorized_with(name, server, failed_token, &OAuthBackend::system())
}

/// Literal access tokens, refresh tokens and client secrets currently bound to
/// this server, longest first. Empty on any error; never panics.
pub(crate) fn redaction_secrets(name: &str, server: &Server) -> Vec<String> {
    redaction_secrets_inner(name, server)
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
                validate_bearer_token(token).map_err(|_| invalid_record())
            }
            (Secret::OAuth { session }, Profile::OAuth) => {
                validate_session_binding(session, &binding.endpoint, binding.client_id.as_deref())
                    .map_err(|_| invalid_record())
            }
            _ => Err(invalid_record()),
        }
    }
}

fn validate_bearer_token(token: &str) -> Result<(), String> {
    let usable = !token.is_empty()
        && token.len() <= MAX_TOKEN_BYTES
        && token.bytes().all(|byte| (0x21..=0x7e).contains(&byte));
    if usable {
        Ok(())
    } else {
        Err("bearer token must be 1 to 8192 printable ASCII characters without spaces".to_owned())
    }
}

fn validate_session_binding(
    session: &Session,
    endpoint: &str,
    client_id: Option<&str>,
) -> Result<(), String> {
    oauth::validate(session, endpoint)?;
    if session.token_type != "Bearer" {
        return Err("OAuth session has an unsupported token type".to_owned());
    }
    if let Some(expected) = client_id
        && session.client_id != expected
    {
        return Err("OAuth session is bound to a different client".to_owned());
    }
    Ok(())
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

fn read_record(key: &str, binding: &Binding) -> Result<Option<Record>, String> {
    let Some(raw) = credentials::get(key)? else {
        return Ok(None);
    };
    if raw.len() > MAX_RECORD_BYTES {
        return Err(invalid_record());
    }
    let record = serde_json::from_str::<Record>(&raw).map_err(|_| invalid_record())?;
    record.validate(binding)?;
    Ok(Some(record))
}

fn write_record(key: &str, record: &Record) -> Result<(), String> {
    let encoded = encode_record(record)?;
    credentials::set(key, &encoded)
}

/// Non-secret epoch cache: opaque key ids, monotonic grant counters and a
/// hashed server-name index so a removed entry can be purged. No server name,
/// URL, endpoint or secret is stored in clear.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct StateFile {
    v: u32,
    #[serde(default)]
    keys: BTreeMap<String, KeyState>,
    /// SHA-256 of the server name -> opaque vault keys bound to that server.
    #[serde(default)]
    index: BTreeMap<String, Vec<String>>,
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize)]
struct KeyState {
    generation: u64,
}

impl Default for StateFile {
    fn default() -> Self {
        Self {
            v: STATE_VERSION,
            keys: BTreeMap::new(),
            index: BTreeMap::new(),
        }
    }
}

fn read_state(path: &Path) -> StateFile {
    let Ok(bytes) = fs::read(path) else {
        return StateFile::default();
    };
    if bytes.len() > MAX_STATE_BYTES {
        return StateFile::default();
    }
    let Ok(state) = serde_json::from_slice::<StateFile>(&bytes) else {
        return StateFile::default();
    };
    if state.v != STATE_VERSION
        || state.keys.len() > MAX_STATE_KEYS
        || state.index.len() > MAX_STATE_KEYS
    {
        return StateFile::default();
    }
    state
}

fn write_state(path: &Path, state: &StateFile) -> Result<(), String> {
    if state.keys.len() > MAX_STATE_KEYS || state.index.len() > MAX_STATE_KEYS {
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

fn ensure_private_dir(dir: &Path) -> Result<(), String> {
    if let Ok(metadata) = fs::symlink_metadata(dir) {
        if !metadata.is_dir() {
            return Err("credential state path is not a directory".to_owned());
        }
        if metadata.mode() & SHARED_WRITE_BITS != 0 {
            return Err("credential state directory is writable by other users".to_owned());
        }
        return Ok(());
    }
    fs::DirBuilder::new()
        .recursive(true)
        .mode(PRIVATE_DIR_MODE)
        .create(dir)
        .map_err(|_| "could not create the credential state directory".to_owned())
}

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Atomic private file replacement: 0600 temp file in the private state
/// directory, fsync, then rename over the target.
fn write_private_atomic(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let dir = path
        .parent()
        .ok_or_else(|| "credential state has no directory".to_owned())?;
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("state.json");
    let unique = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let temp = dir.join(format!(".{name}.{}.{unique}.tmp", std::process::id()));
    let written = (|| -> std::io::Result<()> {
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(PRIVATE_FILE_MODE)
            .open(&temp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        fs::rename(&temp, path)
    })();
    if let Err(error) = written {
        let _ = fs::remove_file(&temp);
        return Err(format!("could not save credential state: {error}"));
    }
    Ok(())
}

/// Generation of a stored record, leniently parsed so a damaged record can be
/// replaced by a fresh sign-in. A missing or unreadable record counts as zero.
fn read_generation_lenient(key: &str) -> Result<u64, String> {
    let Some(raw) = credentials::get(key)? else {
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
/// exists; otherwise heals it once from the vault record.
fn grant_epoch_for(store_path: &Path, binding: &Binding) -> Result<u64, String> {
    let path = state_path(store_path);
    let key = binding.key();
    let cached = read_state(&path)
        .keys
        .get(&key)
        .map(|entry| entry.generation);
    if let Some(generation) = cached {
        return Ok(generation);
    }
    let generation = read_generation_lenient(&key)?;
    let _ = credentials::with_lock(&key, || {
        let mut state = read_state(&path);
        state.v = STATE_VERSION;
        if generation > 0 {
            remember_key(&mut state, &binding.name, &key)?;
        }
        state.keys.insert(key.clone(), KeyState { generation });
        write_state(&path, &state)
    });
    Ok(generation)
}

fn grant_epoch_at(store_path: &Path, name: &str, server: &Server) -> Result<u64, String> {
    let Some(http) = server.http() else {
        return Ok(0);
    };
    match &http.auth {
        Auth::None | Auth::BearerEnv { .. } => Ok(0),
        Auth::Stored | Auth::OAuth { .. } => {
            let binding = binding_from(name, http)?;
            grant_epoch_for(store_path, &binding)
        }
    }
}

/// Sign in against a reviewed entry. The OAuth browser flow runs without
/// holding the credential lock; the published record is then committed under
/// the per-key lock after re-verifying the config snapshot and grant epoch.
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
    let binding = Binding {
        name: reviewed.name.clone(),
        endpoint: reviewed.endpoint.clone(),
        profile,
        client_id: reviewed.client_id.clone(),
    };
    let key = binding.key();
    if cancel.load(Ordering::SeqCst) {
        return Err("sign-in was cancelled".to_owned());
    }
    let secret = match profile {
        Profile::Stored => {
            let Some(token) = token else {
                return Err("a bearer token is required for stored auth".to_owned());
            };
            let trimmed = token
                .trim_matches(|c: char| c.is_ascii_whitespace())
                .to_owned();
            validate_bearer_token(&trimmed)?;
            Secret::Stored { token: trimmed }
        }
        Profile::OAuth => {
            if token.is_some() {
                return Err("token is not accepted for oauth auth".to_owned());
            }
            let mut emit = |prompt: &LoginPrompt| -> Result<(), String> {
                present(&format!("Resource: {}", prompt.resource));
                present(&format!("Issuer: {}", prompt.issuer));
                if prompt.scopes.is_empty() {
                    present("Scopes: (none requested)");
                } else {
                    present(&format!("Scopes: {}", prompt.scopes.join(" ")));
                }
                present(&prompt.url);
                Ok(())
            };
            let outcome = (oauth_ops.login)(
                &binding.endpoint,
                reviewed.client_id.as_deref(),
                &mut emit,
                cancel,
            );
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
            Secret::OAuth { session }
        }
    };
    if cancel.load(Ordering::SeqCst) {
        return Err("sign-in was cancelled".to_owned());
    }
    credentials::with_lock(&key, || {
        publish_login(store_path, reviewed, &binding, &key, secret)
    })
}

/// Commit one reviewed grant under the per-key lock. Bumps the grant epoch
/// before publishing the record and rolls the epoch cache back on failure.
fn publish_login(
    store_path: &Path,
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
        None => read_generation_lenient(key)?,
    };
    if current_epoch != reviewed.epoch {
        return Err("credential changed during sign-in; nothing was saved".to_owned());
    }
    let existing_generation = match read_record(key, binding) {
        Ok(Some(record)) => record.generation,
        Ok(None) => 0,
        Err(_) => 0,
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
    if let Err(error) = credentials::set(key, &encoded) {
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

fn resolve_env(source: &str) -> Result<Option<String>, String> {
    let Some(value) = std::env::var_os(source) else {
        return Err(format!("missing credential ({source})"));
    };
    let Some(value) = value.to_str() else {
        return Err(format!("invalid credential ({source})"));
    };
    if value.trim().is_empty() {
        return Err(format!("blank credential ({source})"));
    }
    if !value.bytes().all(|byte| (0x21..=0x7e).contains(&byte)) {
        return Err(format!("invalid credential ({source})"));
    }
    Ok(Some(value.to_owned()))
}

fn resolve_with(
    name: &str,
    server: &Server,
    oauth_ops: &OAuthBackend,
) -> Result<Option<String>, String> {
    let Some(http) = server.http() else {
        return Err(format!("{name} does not use HTTP authentication"));
    };
    match &http.auth {
        Auth::None => return Ok(None),
        Auth::BearerEnv { source } => return resolve_env(source),
        Auth::Stored | Auth::OAuth { .. } => {}
    }
    let binding = binding_from(name, http)?;
    let key = binding.key();
    let record = read_record(&key, &binding)?.ok_or_else(|| not_signed_in(name))?;
    if record.refresh_pending {
        return Err(refresh_interrupted());
    }
    match record.secret {
        Secret::Stored { token } => Ok(Some(token)),
        Secret::OAuth { session } => {
            if !needs_refresh(&session) {
                return Ok(Some(session.access_token));
            }
            match rotate_session(name, &binding, &key, None, oauth_ops)? {
                Some(token) => Ok(Some(token)),
                None => Err(format!("sign-in for {name} expired; sign in again")),
            }
        }
    }
}

fn refresh_interrupted() -> String {
    "credential refresh was interrupted; sign in again".to_owned()
}

/// Rotate the stored OAuth session under the per-key lock.
///
/// Single-flight: when another thread or process already rotated the token,
/// the stored session is returned without contacting the issuer. `None` means
/// there is no refresh grant. A durable in-progress marker is written before
/// the issuer is contacted; after a timeout, error, crash or failed write the
/// marker stays set and the consumed refresh token is never retried, so an
/// explicit new sign-in is required. A concurrent logout removes the record
/// first, so this never resurrects a signed-out session.
fn rotate_session(
    name: &str,
    binding: &Binding,
    key: &str,
    failed: Option<&str>,
    oauth_ops: &OAuthBackend,
) -> Result<Option<String>, String> {
    credentials::with_lock(key, || {
        let Some(record) = read_record(key, binding)? else {
            return Err(not_signed_in(name));
        };
        if record.refresh_pending {
            return Err(refresh_interrupted());
        }
        let Secret::OAuth { session } = record.secret.clone() else {
            return Err(invalid_record());
        };
        let fresh = !needs_refresh(&session);
        let replaced = failed.is_some_and(|failed| session.access_token != failed);
        if fresh && (failed.is_none() || replaced) {
            return Ok(Some(session.access_token));
        }
        if session.refresh_token.is_none() {
            return Ok(None);
        }
        // Mark the rotation durable before the issuer can consume the refresh
        // token; any later crash or failure leaves the session fail-closed.
        let mut pending = record.clone();
        pending.refresh_pending = true;
        write_record(key, &pending)?;
        let refreshed = (oauth_ops.refresh)(&session)
            .map_err(|error| format!("credential refresh failed: {error}"))?;
        let next = finalize_refresh(&session, refreshed, binding)?;
        let mut updated = pending;
        updated.refresh_pending = false;
        updated.revision = updated.revision.saturating_add(1);
        updated.secret = Secret::OAuth {
            session: next.clone(),
        };
        write_record(key, &updated)?;
        Ok(Some(next.access_token))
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

fn unauthorized_with(
    name: &str,
    server: &Server,
    failed_token: &str,
    oauth_ops: &OAuthBackend,
) -> Result<Option<String>, String> {
    let Some(http) = server.http() else {
        return Err(format!("{name} does not use HTTP authentication"));
    };
    match &http.auth {
        Auth::None | Auth::BearerEnv { .. } | Auth::Stored => return Ok(None),
        Auth::OAuth { .. } => {}
    }
    let binding = binding_from(name, http)?;
    let key = binding.key();
    rotate_session(name, &binding, &key, Some(failed_token), oauth_ops)
}

/// Sign out against a reviewed entry. Local deletion always happens first and
/// under the per-key lock; only then is the OAuth token revoked (no lock held
/// across the network). The grant epoch advances on every sign-out so live
/// sessions in any process retire even if the remote revocation fails.
fn logout_at(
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
    let mut revoke_session: Option<Session> = None;
    for profile in [Profile::Stored, Profile::OAuth] {
        let key = vault_key(&reviewed.name, &endpoint, profile.as_str());
        let removed = credentials::with_lock(&key, || logout_key(&state_file, &key, profile))?;
        if let Some(session) = removed {
            revoke_session = Some(session);
        }
    }
    let remote = match revoke_session {
        None => RemoteRevocation::NotNeeded,
        Some(session) if session.revocation_endpoint.is_none() => RemoteRevocation::NoEndpoint,
        Some(session) => match (oauth_ops.revoke)(&session) {
            Ok(()) => RemoteRevocation::Revoked,
            Err(_) => return Err("signed out locally; token revocation failed".to_owned()),
        },
    };
    Ok(remote)
}

/// Delete one record and advance its grant epoch. Idempotent: a missing record
/// changes nothing. Returns the OAuth session to revoke remotely, if any.
fn logout_key(state_file: &Path, key: &str, profile: Profile) -> Result<Option<Session>, String> {
    let raw = credentials::get(key)?;
    let Some(raw) = raw else {
        return Ok(None);
    };
    let record = parse_record_lenient(&raw);
    let previous = read_state(state_file);
    let existing_generation = previous
        .keys
        .get(key)
        .map(|entry| entry.generation)
        .unwrap_or(0)
        .max(record.as_ref().map(|record| record.generation).unwrap_or(0));
    let next_generation = existing_generation.max(unix_now()).saturating_add(1).max(1);
    let mut updated = previous.clone();
    updated.v = STATE_VERSION;
    updated.keys.insert(
        key.to_owned(),
        KeyState {
            generation: next_generation,
        },
    );
    write_state(state_file, &updated)?;
    if let Err(error) = credentials::delete(key) {
        let _ = write_state(state_file, &previous);
        return Err(error);
    }
    let session = match (profile, record) {
        (Profile::OAuth, Some(record)) => match record.secret {
            Secret::OAuth { session } => Some(session),
            Secret::Stored { .. } => None,
        },
        _ => None,
    };
    Ok(session)
}

/// Remove every local HTTP credential record belonging to `name` across all
/// endpoints, profiles and client ids, advance their grant epochs so live
/// managers retire, and attempt remote revocation for removed OAuth sessions.
///
/// Used by `remove` and auth-kind switches. When there are no indexed records
/// (anonymous, stdio or never-signed-in entries) this returns `Ok(())`
/// without touching the credential store. Idempotent; local deletion always
/// completes before any remote revocation.
#[allow(dead_code)]
pub(crate) fn purge(name: &str) -> Result<(), String> {
    let store_path = default_store_path()?;
    purge_at(&store_path, name)
}

/// Purge every record for `name` against an explicit `mcp.toml` path (the
/// same store-path convention as `review_at`/`login_at`).
pub(crate) fn purge_at(store_path: &Path, name: &str) -> Result<(), String> {
    purge_with(store_path, name, &OAuthBackend::system())
}

fn purge_with(store_path: &Path, name: &str, oauth_ops: &OAuthBackend) -> Result<(), String> {
    let state_file = state_path(store_path);
    let name_id = name_index_id(name);
    let state = read_state(&state_file);
    let mut keys = state.index.get(&name_id).cloned().unwrap_or_default();
    if keys.is_empty() {
        // Legacy compatibility: a record written before the name index existed
        // is findable through the current binding while the entry is still
        // configured. Never-touched entries (generation zero) are left alone so
        // removing an anonymous or unused entry needs no credential store.
        if let Ok(server) = load_server(store_path, name)
            && let Some(http) = server.http()
            && matches!(http.auth, Auth::Stored | Auth::OAuth { .. })
        {
            let endpoint = http.endpoint.url();
            for profile in [Profile::Stored, Profile::OAuth] {
                let key = vault_key(name, &endpoint, profile.as_str());
                if state
                    .keys
                    .get(&key)
                    .is_some_and(|entry| entry.generation > 0)
                {
                    keys.push(key);
                }
            }
        }
    }
    if keys.is_empty() {
        return Ok(());
    }
    keys.sort();
    keys.dedup();
    let mut sessions: Vec<Session> = Vec::new();
    for key in keys {
        let removed =
            credentials::with_lock(&key, || purge_key(&state_file, &name_id, name, &key))?;
        if let Some(session) = removed {
            sessions.push(session);
        }
    }
    let mut revocation_failed = false;
    for session in sessions {
        if session.revocation_endpoint.is_none() {
            continue;
        }
        if (oauth_ops.revoke)(&session).is_err() {
            revocation_failed = true;
        }
    }
    if revocation_failed {
        return Err("signed out locally; token revocation failed".to_owned());
    }
    Ok(())
}

/// Delete one indexed record and advance its grant epoch under its lock.
/// Returns the OAuth session to revoke remotely, if any.
fn purge_key(
    state_file: &Path,
    name_id: &str,
    name: &str,
    key: &str,
) -> Result<Option<Session>, String> {
    let previous = read_state(state_file);
    let raw = credentials::get(key)?;
    let record = raw.as_deref().and_then(parse_record_lenient);
    let session = match &record {
        Some(record) if record.name == name => match &record.secret {
            Secret::OAuth { session } => Some(session.clone()),
            Secret::Stored { .. } => None,
        },
        _ => None,
    };
    let mut updated = previous.clone();
    updated.v = STATE_VERSION;
    remove_index_entry(&mut updated, name_id, key);
    if raw.is_some() {
        let existing_generation = previous
            .keys
            .get(key)
            .map(|entry| entry.generation)
            .unwrap_or(0)
            .max(record.as_ref().map(|record| record.generation).unwrap_or(0));
        let next_generation = existing_generation.max(unix_now()).saturating_add(1).max(1);
        updated.keys.insert(
            key.to_owned(),
            KeyState {
                generation: next_generation,
            },
        );
        write_state(state_file, &updated)?;
        if let Err(error) = credentials::delete(key) {
            let _ = write_state(state_file, &previous);
            return Err(error);
        }
        return Ok(session);
    }
    if previous
        .index
        .get(name_id)
        .is_some_and(|entries| entries.iter().any(|existing| existing == key))
    {
        write_state(state_file, &updated)?;
    }
    Ok(None)
}

fn status_inner(name: &str, server: &Server) -> Status {
    let Some(http) = server.http() else {
        return Status::Anonymous;
    };
    match &http.auth {
        Auth::None => return Status::Anonymous,
        Auth::BearerEnv { source } => {
            return Status::Env {
                source: source.clone(),
            };
        }
        Auth::Stored | Auth::OAuth { .. } => {}
    }
    let binding = match binding_from(name, http) {
        Ok(binding) => binding,
        Err(reason) => return Status::Unavailable { reason },
    };
    let key = binding.key();
    let record = match read_record(&key, &binding) {
        Ok(Some(record)) => record,
        Ok(None) => return Status::NotSignedIn,
        Err(reason) => return Status::Unavailable { reason },
    };
    match &record.secret {
        Secret::Stored { .. } => Status::SignedIn { expires_at: None },
        Secret::OAuth { session } => {
            let expires_at = session.expires_at;
            let expired = expires_at.is_some_and(|at| at <= unix_now());
            if record.refresh_pending || (expired && session.refresh_token.is_none()) {
                Status::Expired
            } else {
                Status::SignedIn { expires_at }
            }
        }
    }
}

fn redaction_secrets_inner(name: &str, server: &Server) -> Vec<String> {
    let Some(http) = server.http() else {
        return Vec::new();
    };
    let endpoint = http.endpoint.url();
    let mut secrets: Vec<String> = Vec::new();
    for profile in [Profile::Stored, Profile::OAuth] {
        let key = vault_key(name, &endpoint, profile.as_str());
        let Ok(Some(raw)) = credentials::get(&key) else {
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
    use crate::mcp::credentials::test_support::{FakeBackend, with_fake_backend};
    use crate::mcp::store::{Config, Endpoint};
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
        fs::set_permissions(path, fs::Permissions::from_mode(0o600)).expect("private config file");
    }

    struct Harness {
        _dir: tempfile::TempDir,
        store_path: PathBuf,
    }

    impl Harness {
        fn new(server: &Server) -> Self {
            let dir = tempfile::tempdir().expect("temp dir");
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
        refresh: impl Fn(&Session) -> Result<Session, String> + Send + Sync + 'static,
        revoke: impl Fn(&Session) -> Result<(), String> + Send + Sync + 'static,
    ) -> OAuthBackend {
        OAuthBackend {
            login: Arc::new(move |_url, _client_id, present, _cancel| login(present)),
            refresh: Arc::new(refresh),
            revoke: Arc::new(revoke),
        }
    }

    fn unused_refresh() -> OAuthBackend {
        oauth_backend(
            |_| Err("unexpected oauth login".to_owned()),
            |_| Err("unexpected oauth refresh".to_owned()),
            |_| Err("unexpected oauth revoke".to_owned()),
        )
    }

    fn key_for(profile: Profile) -> String {
        vault_key("docs", &canonical_endpoint(), profile.as_str())
    }

    fn local_logout_backend() -> OAuthBackend {
        oauth_backend(
            |_| Err("unexpected login".to_owned()),
            |_| Err("unexpected refresh".to_owned()),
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
        logout_at(store_path, &reviewed, backend).map(|_| ())
    }

    fn resolve_docs(server: &Server, backend: &OAuthBackend) -> Result<Option<String>, String> {
        resolve_with("docs", server, backend)
    }

    fn unauthorized_docs(
        server: &Server,
        failed: &str,
        backend: &OAuthBackend,
    ) -> Result<Option<String>, String> {
        unauthorized_with("docs", server, failed, backend)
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
            assert_eq!(status("docs", &server), Status::NotSignedIn);
            assert_eq!(epoch_at(&harness.store_path, &server), 0);
            login_stored(&harness.store_path, Some(token)).expect("stored login");
            assert_eq!(
                resolve_docs(&server, &unused_refresh()).expect("resolve"),
                Some(token.to_owned())
            );
            assert_eq!(
                status("docs", &server),
                Status::SignedIn { expires_at: None }
            );
            let epoch = epoch_at(&harness.store_path, &server);
            assert!(epoch > 0);
            let entries = fake.snapshot();
            assert_eq!(entries.len(), 1);
            let (key, raw) = entries.iter().next().expect("record");
            assert_eq!(key, &key_for(Profile::Stored));
            assert!(!key.contains("docs"));
            assert!(!key.contains("mcp.example.test"));
            assert!(raw.contains(canonical_endpoint().as_str()));
            logout_docs(&harness.store_path, &unused_refresh()).expect("logout");
            assert!(resolve_docs(&server, &unused_refresh()).is_err());
            assert_eq!(status("docs", &server), Status::NotSignedIn);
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
                resolve_docs(&server, &unused_refresh()).expect("resolve"),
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
                resolve_docs(&server, &unused_refresh()).expect("resolve"),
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
            let key = key_for(Profile::OAuth);
            let lines = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
            let seen = Arc::clone(&lines);
            let lock_key = key.clone();
            let backend = oauth_backend(
                move |present| {
                    let started = std::time::Instant::now();
                    credentials::with_lock(&lock_key, || Ok(())).expect("lock is free");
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
                |_| Err("unexpected refresh".to_owned()),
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
                resolve_docs(&server, &unused_refresh()).expect("resolve"),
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
                |_| Err("unexpected refresh".to_owned()),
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
                resolve_docs(&server, &refresh_backend).expect("resolve"),
                Some("oauth-access-new".to_owned())
            );
            assert_eq!(turn.load(Ordering::SeqCst), 1);
            assert_eq!(epoch_at(&harness.store_path, &server), epoch);
            assert_eq!(
                resolve_docs(&server, &refresh_backend).expect("resolve again"),
                Some("oauth-access-new".to_owned())
            );
            assert_eq!(turn.load(Ordering::SeqCst), 1);
            let raw = fake
                .snapshot()
                .get(&key_for(Profile::OAuth))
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
                |_| Err("unexpected refresh".to_owned()),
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
                unauthorized_docs(&server, "oauth-access-1", &refresh_backend)
                    .expect("unauthorized"),
                Some("oauth-access-2".to_owned())
            );
            assert_eq!(refresh_calls.load(Ordering::SeqCst), 0);
            assert_eq!(
                unauthorized_docs(&server, "oauth-access-2", &refresh_backend)
                    .expect("unauthorized"),
                Some("oauth-access-3".to_owned())
            );
            assert_eq!(refresh_calls.load(Ordering::SeqCst), 1);
            assert_eq!(
                resolve_docs(&server, &refresh_backend).expect("resolve"),
                Some("oauth-access-3".to_owned())
            );
            assert_eq!(refresh_calls.load(Ordering::SeqCst), 1);
        });
    }

    #[test]
    fn ambiguous_refresh_is_never_retried_and_requires_new_login() {
        let server = oauth_server(Some("client-1"));
        let harness = Harness::new(&server);
        let fake = FakeBackend::new();
        with_fake_backend(fake.clone(), || {
            let old = expired("oauth-access-old", Some("oauth-refresh-old"));
            let login_backend = oauth_backend(
                move |_| Ok(old.clone()),
                |_| Err("unexpected refresh".to_owned()),
                |_| Ok(()),
            );
            login_oauth(&harness.store_path, &login_backend).expect("oauth login");
            let calls = Arc::new(AtomicUsize::new(0));
            let seen = Arc::clone(&calls);
            let failing = oauth_backend(
                |_| Err("unexpected login".to_owned()),
                move |_| {
                    seen.fetch_add(1, Ordering::SeqCst);
                    Err("token endpoint timed out".to_owned())
                },
                |_| Ok(()),
            );
            let error = resolve_docs(&server, &failing).unwrap_err();
            assert_eq!(error, "credential refresh failed: token endpoint timed out");
            assert_eq!(calls.load(Ordering::SeqCst), 1);
            let error = resolve_docs(&server, &failing).unwrap_err();
            assert_eq!(error, "credential refresh was interrupted; sign in again");
            assert_eq!(
                unauthorized_docs(&server, "oauth-access-old", &failing).unwrap_err(),
                "credential refresh was interrupted; sign in again"
            );
            assert_eq!(calls.load(Ordering::SeqCst), 1);
            assert_eq!(status("docs", &server), Status::Expired);
            let raw = fake
                .snapshot()
                .get(&key_for(Profile::OAuth))
                .cloned()
                .expect("record");
            assert!(parse_record_lenient(&raw).expect("record").refresh_pending);
            let relogin = oauth_backend(
                |_| Ok(fresh("oauth-access-relogin", Some("oauth-refresh-relogin"))),
                |_| Err("unexpected refresh".to_owned()),
                |_| Ok(()),
            );
            login_oauth(&harness.store_path, &relogin).expect("relogin");
            assert_eq!(
                resolve_docs(&server, &relogin).expect("resolve"),
                Some("oauth-access-relogin".to_owned())
            );
            let raw = fake
                .snapshot()
                .get(&key_for(Profile::OAuth))
                .cloned()
                .expect("record");
            assert!(!parse_record_lenient(&raw).expect("record").refresh_pending);
        });
    }

    #[test]
    fn refresh_write_failure_stays_fail_closed() {
        let server = oauth_server(Some("client-1"));
        let harness = Harness::new(&server);
        let fake = FakeBackend::new();
        with_fake_backend(fake.clone(), || {
            let old = expired("oauth-access-old", Some("oauth-refresh-old"));
            let login_backend = oauth_backend(
                move |_| Ok(old.clone()),
                |_| Err("unexpected refresh".to_owned()),
                |_| Ok(()),
            );
            login_oauth(&harness.store_path, &login_backend).expect("oauth login");
            let calls = Arc::new(AtomicUsize::new(0));
            let seen = Arc::clone(&calls);
            let huge = oauth_backend(
                |_| Err("unexpected login".to_owned()),
                move |_| {
                    seen.fetch_add(1, Ordering::SeqCst);
                    let mut next = fresh("oauth-access-new", Some("oauth-refresh-new"));
                    next.scopes = (0..64).map(|_| "s".repeat(256)).collect();
                    Ok(next)
                },
                |_| Ok(()),
            );
            let error = resolve_docs(&server, &huge).unwrap_err();
            assert_eq!(error, "credential record is too large");
            assert_eq!(calls.load(Ordering::SeqCst), 1);
            assert_eq!(
                resolve_docs(&server, &huge).unwrap_err(),
                "credential refresh was interrupted; sign in again"
            );
            assert_eq!(calls.load(Ordering::SeqCst), 1);
            let raw = fake
                .snapshot()
                .get(&key_for(Profile::OAuth))
                .cloned()
                .expect("record");
            assert!(parse_record_lenient(&raw).expect("record").refresh_pending);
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
                |_| Err("unexpected refresh".to_owned()),
                |_| Ok(()),
            );
            login_oauth(&harness.store_path, &login_backend).expect("oauth login");
            assert_eq!(
                resolve_docs(&server, &unused_refresh()).unwrap_err(),
                "sign-in for docs expired; sign in again"
            );
            assert_eq!(
                unauthorized_docs(&server, "oauth-access-old", &unused_refresh())
                    .expect("unauthorized"),
                None
            );
            assert_eq!(status("docs", &server), Status::Expired);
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
                |_| Err("unexpected refresh".to_owned()),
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
                resolve_docs(&server, &spy).unwrap_err(),
                "not signed in to docs"
            );
            assert_eq!(
                unauthorized_docs(&server, "oauth-access-1", &spy).unwrap_err(),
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
                |_| Err("unexpected refresh".to_owned()),
                |_| Ok(()),
            );
            login_oauth(&harness.store_path, &first).expect("oauth login");
            let store_path = harness.store_path.clone();
            let racing = oauth_backend(
                move |_| {
                    let reviewed = review_logout_at(&store_path, "docs").expect("review");
                    logout_at(&store_path, &reviewed, &local_logout_backend()).expect("logout");
                    Ok(fresh("oauth-access-2", Some("oauth-refresh-2")))
                },
                |_| Err("unexpected refresh".to_owned()),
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
                |_| Err("unexpected refresh".to_owned()),
                |_| Ok(()),
            );
            login_oauth(&harness.store_path, &login_backend).expect("oauth login");
            let revoke_seen = Arc::new(AtomicUsize::new(0));
            let seen = Arc::clone(&revoke_seen);
            let store_key = key_for(Profile::OAuth);
            let fail_revoke = oauth_backend(
                |_| Err("unexpected login".to_owned()),
                |_| Err("unexpected refresh".to_owned()),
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
            assert_eq!(status("docs", &server), Status::NotSignedIn);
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
            let mode = fs::symlink_metadata(&state_file).expect("meta").mode() & 0o777;
            assert_eq!(mode, 0o600);
            let dir_mode = fs::symlink_metadata(state_file.parent().expect("dir"))
                .expect("meta")
                .mode()
                & 0o777;
            assert_eq!(dir_mode, 0o700);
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
                |_| Err("unexpected refresh".to_owned()),
                |_| Ok(()),
            );
            login_oauth(&harness.store_path, &login_backend).expect("oauth login");
            let secrets = redaction_secrets_inner("docs", &server);
            assert_eq!(
                secrets,
                vec![
                    "access-token-value-1234567890".to_owned(),
                    "refresh-token-value-abcdefgh".to_owned(),
                    "client-secret-value-098765".to_owned(),
                ]
            );
            let stored = stored_server();
            assert!(redaction_secrets_inner("other", &stored).is_empty());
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
            let current = status("docs", &server);
            assert!(matches!(current, Status::Unavailable { .. }));
            assert_eq!(current.label(), "credential store unavailable");
            let reason = current.reason().expect("reason");
            assert!(reason.contains("OS credential store is unavailable"));
            let error = resolve_optional("docs", &server).unwrap_err();
            assert!(error.contains("OS credential store is unavailable"));
            assert_eq!(
                unauthorized_docs(&server, "some-token", &unused_refresh()).expect("unauthorized"),
                None
            );
            assert!(grant_epoch_at(&harness.store_path, "docs", &server).is_err());
            assert!(redaction_secrets_inner("docs", &server).is_empty());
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
                |_| Err("unexpected refresh".to_owned()),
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
                |_| Err("unexpected refresh".to_owned()),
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
                |_| Err("unexpected refresh".to_owned()),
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
            assert!(resolve_docs(&stored_server(), &unused_refresh()).is_err());
            assert!(resolve_docs(&other_server, &unused_refresh()).is_err());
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
        with_fake_backend(unavailable, || {
            purge_with(&stored_harness.store_path, "docs", &unused_refresh())
                .expect("never signed in purge");
        });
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
            assert!(fake.snapshot().is_empty());
            assert!(resolve_docs(&stored_server(), &unused_refresh()).is_err());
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
                |_| Err("unexpected refresh".to_owned()),
                |_| Ok(()),
            );
            login_oauth(&harness.store_path, &login_backend).expect("oauth login");
            let failing = oauth_backend(
                |_| Err("unexpected login".to_owned()),
                |_| Err("unexpected refresh".to_owned()),
                |_| Err("revocation rejected: server_error".to_owned()),
            );
            let error = purge_with(&harness.store_path, "docs", &failing).unwrap_err();
            assert_eq!(error, "signed out locally; token revocation failed");
            assert!(fake.snapshot().is_empty());
            assert_eq!(status("docs", &server), Status::NotSignedIn);
        });
    }
}
