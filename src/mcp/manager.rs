//! Per-session MCP manager: reconciliation, auto-connect, scalable catalog
//! publication, deferred `toolbox` routing, and automatic call admission.
//!
//! One manager belongs to one live supervisor session. It reads the shared
//! `mcp.toml` through [`crate::mcp::store`], stays passive until
//! [`Handle::enable_auto_connect`] or an explicit connect, and publishes a
//! catalog for the current generation. [`Handle::invoke`] is the only path to
//! `tools/call`.

use crate::mcp::protocol::{
    self, McpError, McpSession, ProtocolPreference, Redactor, SessionConfig, ToolCatalog, ToolDef,
    ToolFilter, Transport, readable_alias, sanitize_line, servers_overlap, tool_alias,
};
use crate::mcp::store::{self, Auth, Health, Server, Store};
use crate::mcp::toolbox::{self, MenuServer, SearchEntry};
use ring::digest;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::fmt::Write as _;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

/// Reserved alias prefix for every MCP provider tool.
pub(crate) const PREFIX: &str = "mcp__";
/// Reserved proxy tool name for deferred MCP search, schema inspection and runs.
pub(crate) const TOOLBOX: &str = "toolbox";
/// Cancellation and revocation poll slice.
const POLL: Duration = Duration::from_millis(20);
/// How often the configuration file is re-observed while work is in flight.
const POLL_CONFIG: Duration = Duration::from_millis(500);
/// Credential revision poll for stored stdio secrets (credential-store read).
const POLL_STORED: Duration = Duration::from_millis(1000);
/// Condvar wait slice while waiting for background discovery.
const WAIT_SLICE: Duration = Duration::from_millis(50);
/// Maximum wait during an unfiltered `toolbox` search while servers connect.
const TOOLBOX_SEARCH_WAIT: Duration = Duration::from_secs(3);
/// Maximum per-server on-demand wait triggered by a `toolbox` operation.
const TOOLBOX_SERVER_WAIT_CAP: Duration = Duration::from_secs(5);
const MAX_DESCRIPTION_CHARS: usize = toolbox::MAX_TOOL_DESCRIPTION_BYTES;
const MAX_REASON_CHARS: usize = 360;
const MAX_MENU_STATUS_CHARS: usize = 80;
const MAX_CATALOG_TOTAL: usize = 8192;
const MAX_DIRECT_DESCRIPTOR_BYTES: usize = toolbox::MAX_SELECTED_SCHEMA_BYTES;
const MAX_ARGUMENTS_BYTES: usize = 64 * 1024;
/// Exclusion diagnostics carried by one probe report.
const MAX_PROBE_EXCLUSIONS: usize = 32;
const MAX_EXCLUSION_NAME_CHARS: usize = 64;

/// Environment lookup shared by health checks, credential resolution and
/// launch. Injected so tests never read the real process environment.
pub(crate) type Lookup = Arc<dyn Fn(&str) -> Option<String> + Send + Sync>;

/// Credential status summarized for manager admission gating.
#[derive(Clone, Debug, PartialEq, Eq)]
enum AuthStatus {
    Usable,
    Unusable { reason: String },
}

/// Credential operations the manager needs from the shared auth layer.
///
/// Injected so manager tests never touch the OS credential store and every
/// credential read happens off the render thread and off the state lock.
trait AuthOps: Send + Sync {
    /// Resolve the bearer token at use; OAuth refreshes transparently.
    fn resolve(&self, name: &str, server: &Server) -> Result<Option<String>, String>;
    /// Safe admission classification; never reveals a credential.
    fn status(&self, name: &str, server: &Server) -> AuthStatus;
    /// Cheap grant epoch: changes only on login, logout or re-login in any
    /// process, never on token refresh rotation.
    fn grant_epoch(&self, name: &str, server: &Server) -> Result<u64, String>;
    /// Called after HTTP 401; never used to replay the refused request.
    fn unauthorized(
        &self,
        name: &str,
        server: &Server,
        failed_token: &str,
    ) -> Result<Option<String>, String>;
    /// Literal access, refresh and client-secret values bound to this server.
    fn redaction_secrets(&self, name: &str, server: &Server) -> Vec<String>;
    /// Stored stdio revision; changes on login or logout in any process.
    fn stdio_epoch(&self, name: &str) -> Result<u64, String>;
    /// Safe readiness check for `@stored` stdio child bindings; never reveals a value.
    fn stdio_ready(
        &self,
        store_path: Option<&Path>,
        name: &str,
        server: &Server,
    ) -> Result<(), String>;
    /// Load `@stored` HTTP header values keyed by configured header name.
    fn load_headers(&self, name: &str, server: &Server)
    -> Result<BTreeMap<String, String>, String>;
    /// Monotonic revision of stored HTTP headers for this server.
    fn headers_revision(&self, name: &str, server: &Server) -> Result<u64, String>;
}

/// Production credential operations backed by the shared auth layer.
struct SharedAuth;

impl AuthOps for SharedAuth {
    fn resolve(&self, name: &str, server: &Server) -> Result<Option<String>, String> {
        crate::mcp::auth::resolve_optional(name, server)
    }

    fn status(&self, name: &str, server: &Server) -> AuthStatus {
        match crate::mcp::auth::status(name, server) {
            crate::mcp::auth::Status::Anonymous
            | crate::mcp::auth::Status::Env { .. }
            | crate::mcp::auth::Status::SignedIn { .. } => AuthStatus::Usable,
            status => AuthStatus::Unusable {
                reason: status
                    .reason()
                    .unwrap_or_else(|| "credential is unavailable".to_owned()),
            },
        }
    }

    fn grant_epoch(&self, name: &str, server: &Server) -> Result<u64, String> {
        crate::mcp::auth::grant_epoch(name, server)
    }

    fn unauthorized(
        &self,
        name: &str,
        server: &Server,
        failed_token: &str,
    ) -> Result<Option<String>, String> {
        crate::mcp::auth::unauthorized(name, server, failed_token)
    }

    fn redaction_secrets(&self, name: &str, server: &Server) -> Vec<String> {
        crate::mcp::auth::redaction_secrets(name, server)
    }

    fn stdio_epoch(&self, name: &str) -> Result<u64, String> {
        crate::mcp::stdio::stored_revision(name)
    }

    fn stdio_ready(
        &self,
        store_path: Option<&Path>,
        name: &str,
        server: &Server,
    ) -> Result<(), String> {
        let Some(stdio) = server.stdio() else {
            return Ok(());
        };
        let children = crate::mcp::childkey::stored_children(&stdio.env);
        if children.is_empty() {
            return Ok(());
        }
        let default_path;
        let path = match store_path {
            Some(path) => path,
            None => {
                default_path = store::default_path().map_err(|error| error.to_string())?;
                &default_path
            }
        };
        for child in children {
            match crate::mcp::childkey::status_at(path, name, stdio, &child) {
                crate::mcp::childkey::StoredStatus::Present => {}
                crate::mcp::childkey::StoredStatus::Missing => {
                    return Err(format!(
                        "missing credential ({child} = {})",
                        store::STORED_ENV_SOURCE
                    ));
                }
                crate::mcp::childkey::StoredStatus::Invalid => {
                    return Err(format!("invalid stored credential ({child})"));
                }
                crate::mcp::childkey::StoredStatus::Unavailable => {
                    return Err(format!("credential store unavailable ({child})"));
                }
            }
        }
        Ok(())
    }

    fn load_headers(
        &self,
        name: &str,
        server: &Server,
    ) -> Result<BTreeMap<String, String>, String> {
        crate::mcp::auth::load_headers(name, server)
    }

    fn headers_revision(&self, name: &str, server: &Server) -> Result<u64, String> {
        crate::mcp::auth::headers_revision(name, server)
    }
}

/// Combined credential epoch across HTTP auth, stored HTTP headers and stored
/// stdio child bindings. Any change retires the live trusted session.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct CredentialEpoch {
    grant: u64,
    headers: u64,
    stdio: u64,
}

fn has_http_auth(server: &Server) -> bool {
    matches!(
        server.http().map(|http| &http.auth),
        Some(Auth::Stored { .. }) | Some(Auth::OAuth { .. })
    )
}

fn has_stored_headers(server: &Server) -> bool {
    server.http().is_some_and(store::Http::has_stored_headers)
}

fn has_stored_stdio(server: &Server) -> bool {
    server.stdio().is_some_and(|stdio| {
        stdio
            .env
            .values()
            .any(|source| store::is_stored_env_source(source))
    })
}

fn uses_credential_store(server: &Server) -> bool {
    has_http_auth(server) || has_stored_headers(server) || has_stored_stdio(server)
}

fn read_credential_epoch(
    auth: &dyn AuthOps,
    name: &str,
    server: &Server,
) -> Result<Option<CredentialEpoch>, String> {
    if !uses_credential_store(server) {
        return Ok(None);
    }
    let grant = if has_http_auth(server) {
        auth.grant_epoch(name, server)?
    } else {
        0
    };
    let headers = if has_stored_headers(server) {
        auth.headers_revision(name, server)?
    } else {
        0
    };
    let stdio = if has_stored_stdio(server) {
        auth.stdio_epoch(name)?
    } else {
        0
    };
    Ok(Some(CredentialEpoch {
        grant,
        headers,
        stdio,
    }))
}

fn resolve_http_headers(
    http: &store::Http,
    lookup: &Lookup,
    stored: Option<&BTreeMap<String, String>>,
) -> Result<Vec<(String, String)>, String> {
    let mut resolved = Vec::with_capacity(http.headers.len() + http.header_env.len());
    for (name, value) in &http.headers {
        if store::is_stored_env_source(value) {
            let Some(secret) = stored.and_then(|map| map.get(name)) else {
                return Err(format!(
                    "missing credential ({name} = {})",
                    store::STORED_ENV_SOURCE
                ));
            };
            resolved.push((name.clone(), secret.clone()));
        } else {
            resolved.push((name.clone(), value.clone()));
        }
    }
    for (name, env_var) in &http.header_env {
        let Some(value) = lookup(env_var) else {
            return Err(format!("missing credential ({env_var})"));
        };
        if value.trim().is_empty() {
            return Err(format!("blank credential ({env_var})"));
        }
        resolved.push((name.clone(), value));
    }
    Ok(resolved)
}

/// Per-request credential source handed to the HTTP transport.
///
/// Tokens and dynamic headers are resolved at use, never cached beyond one
/// request. The credential epoch is re-checked before every request so a
/// cross-process logout or re-login fails closed even inside a live transport.
/// Refresh rotation keeps the grant epoch and therefore never retires a
/// trusted session.
struct ManagerTokenSource {
    auth: Arc<dyn AuthOps>,
    lookup: Lookup,
    name: String,
    server: Server,
    expected_epoch: Option<CredentialEpoch>,
    redactor: Redactor,
    /// Last token handed to the transport, so a transparent refresh can add
    /// the rotated refresh token to the shared redactor once.
    last_token: Mutex<Option<String>>,
}

impl ManagerTokenSource {
    fn check_epoch(&self) -> Result<(), String> {
        let Some(expected) = self.expected_epoch else {
            return Ok(());
        };
        let current = read_credential_epoch(self.auth.as_ref(), &self.name, &self.server)?;
        if current == Some(expected) {
            Ok(())
        } else {
            Err("credentials changed; connect again".into())
        }
    }

    fn register(&self, token: Option<String>) -> Option<String> {
        if let Some(token) = &token {
            let rotated = {
                let mut last = self
                    .last_token
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                let rotated = last.as_ref().is_some_and(|previous| previous != token);
                *last = Some(token.clone());
                rotated
            };
            if rotated {
                for secret in self.auth.redaction_secrets(&self.name, &self.server) {
                    self.redactor.include(secret);
                }
            }
            self.redactor.include(token.clone());
        }
        token
    }
}

impl crate::mcp::http::TokenSource for ManagerTokenSource {
    fn resolve(&self) -> Result<Option<String>, String> {
        self.check_epoch()?;
        let token = if has_http_auth(&self.server) {
            self.auth.resolve(&self.name, &self.server)?
        } else if let Some(http) = self.server.http() {
            http.auth
                .resolve(|key| (self.lookup)(key))
                .map_err(|error| error.to_string())?
                .map(store::Secret::into_string)
        } else {
            None
        };
        Ok(self.register(token))
    }

    fn unauthorized(&self, failed_token: &str) -> Result<Option<String>, String> {
        self.check_epoch()?;
        if !has_http_auth(&self.server) {
            return Ok(None);
        }
        let rotated = self
            .auth
            .unauthorized(&self.name, &self.server, failed_token)?;
        Ok(self.register(rotated))
    }

    fn extra_headers(&self) -> Result<Vec<(String, String)>, String> {
        self.check_epoch()?;
        let Some(http) = self.server.http() else {
            return Ok(Vec::new());
        };
        let stored = if http.has_stored_headers() {
            Some(self.auth.load_headers(&self.name, &self.server)?)
        } else {
            None
        };
        let resolved = resolve_http_headers(http, &self.lookup, stored.as_ref())?;
        for (_, value) in &resolved {
            self.redactor.include(value.clone());
        }
        Ok(resolved)
    }

    fn revision(&self) -> Result<u64, String> {
        self.auth.grant_epoch(&self.name, &self.server)
    }
}

/// Test-only transport factory so manager tests drive an in-process peer.
#[cfg(test)]
type FakeFactory = Arc<dyn Fn(&str, &Server) -> Result<Arc<dyn Transport>, String> + Send + Sync>;

/// One validated provider tool descriptor from a trusted server.
const MAX_ARGUMENTS_DEPTH: usize = 32;
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ToolDescriptor {
    pub alias: String,
    pub server: String,
    pub tool: String,
    pub description: String,
    pub schema: Value,
}

/// Complete catalog for one trusted generation, sorted by `(server, tool)`.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Catalog {
    pub generation: u64,
    pub tools: Vec<ToolDescriptor>,
    pub direct_tools: Vec<ToolDescriptor>,
    pub direct_overflow: usize,
    pub menu: Vec<MenuServer>,
    pub has_enabled_servers: bool,
}

impl Catalog {
    /// Deterministic cache routing fingerprint covering the advertised surface
    /// (enabled flag, direct overflow count, server menu, and direct tools).
    pub(crate) fn fingerprint(&self) -> String {
        let mut ctx = digest::Context::new(&digest::SHA256);
        feed_bytes(&mut ctx, b"nexi-v1-mcp");
        ctx.update(&[u8::from(self.has_enabled_servers)]);
        ctx.update(&(self.direct_overflow as u64).to_be_bytes());
        let mut menu: Vec<&MenuServer> = self.menu.iter().collect();
        menu.sort_by(|left, right| left.name.cmp(&right.name));
        ctx.update(&(menu.len() as u64).to_be_bytes());
        for server in menu {
            feed_bytes(&mut ctx, server.name.as_bytes());
            match &server.status {
                Some(status) => {
                    ctx.update(&[1]);
                    feed_bytes(&mut ctx, status.as_bytes());
                }
                None => ctx.update(&[0]),
            }
            ctx.update(&(server.tools.len() as u64).to_be_bytes());
            for tool in &server.tools {
                feed_bytes(&mut ctx, tool.as_bytes());
            }
        }
        let mut direct: Vec<&ToolDescriptor> = self.direct_tools.iter().collect();
        direct.sort_by(|left, right| {
            left.alias
                .cmp(&right.alias)
                .then_with(|| left.server.cmp(&right.server))
                .then_with(|| left.tool.cmp(&right.tool))
        });
        ctx.update(&(direct.len() as u64).to_be_bytes());
        for tool in direct {
            feed_bytes(&mut ctx, tool.alias.as_bytes());
            feed_bytes(&mut ctx, tool.description.as_bytes());
            let schema = serde_json::to_string(&tool.schema).unwrap_or_default();
            feed_bytes(&mut ctx, schema.as_bytes());
        }
        let sum = ctx.finish();
        let mut out = String::from("nexi-v1-mcp-");
        for byte in &sum.as_ref()[..8] {
            let _ = write!(out, "{byte:02x}");
        }
        out
    }
}

fn feed_bytes(ctx: &mut digest::Context, bytes: &[u8]) {
    ctx.update(&(bytes.len() as u64).to_be_bytes());
    ctx.update(bytes);
}

/// Outcome of one `toolbox` `run` dispatch together with resolved provenance.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ToolboxRun {
    pub server: String,
    pub tool: String,
    pub outcome: Outcome,
}

/// Outcome of one tool dispatch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Outcome {
    /// Rejected locally: nothing was sent.
    Denied { message: String },
    /// `tools/call` was sent and produced a definitive result.
    Completed { text: String, is_error: bool },
    /// `tools/call` was sent but no definitive result was received.
    Ambiguous { message: String },
}

/// One provider tool call bound to a frozen turn generation.
pub(crate) struct Invoke<'a> {
    pub generation: u64,
    pub request: u64,
    pub call_id: &'a str,
    pub alias: &'a str,
    pub arguments: &'a Value,
}

/// Safe observable runtime state of one configured server.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub(crate) enum RuntimeState {
    Disabled,
    #[default]
    Untrusted,
    MissingCredential {
        source: String,
    },
    Discovering,
    Ready {
        tools: usize,
    },
    Failed {
        reason: String,
    },
}

/// A connected, trusted server session with its discovered catalog.
struct Live {
    name: String,
    config: Server,
    session: Arc<McpSession>,
    redactor: Redactor,
    catalog: ToolCatalog,
    discovered: Instant,
    /// Grant epoch or stored-secret revision captured at discovery. `None` for
    /// credentials that only live in the reviewed configuration or process
    /// environment and therefore cannot change cross-process.
    credential_epoch: Option<CredentialEpoch>,
}

#[derive(Default)]
struct Runtime {
    state: RuntimeState,
    /// Exact configuration value connected in this session. Never keyed to the
    /// server name alone, so config edits cleanly retire live sessions.
    trusted: Option<Server>,
    live: Option<Arc<Live>>,
    /// Transport of an in-flight discovery, closed when it is revoked.
    discovering: Option<Arc<dyn Transport>>,
    /// Distinguishes concurrent discoveries for the same entry.
    discovery_token: u64,
    /// Credential epoch observed when entering `Failed`, used to avoid retry
    /// loops under auto-connect while still recovering after a re-login.
    failed_epoch: Option<Option<CredentialEpoch>>,
}

#[derive(Default)]
struct Inner {
    shutdown: bool,
    revision: u64,
    /// Non-reused generation of trusted state and the published catalog.
    generation: u64,
    /// False when the file is unreadable or invalid: revokes everything.
    file_ok: bool,
    observed: BTreeMap<String, Server>,
    runtime: BTreeMap<String, Runtime>,
    /// Private name-only cache loaded off-lock for enabled servers.
    cached_names: BTreeMap<String, Vec<String>>,
    catalog: Option<Catalog>,
    next_call_key: u64,
    busy: usize,
    tests: BTreeMap<String, Result<usize, String>>,
}

impl Inner {
    /// True when `token` is still the current, trusted discovery for `server`
    /// and the manager has not shut down.
    fn owns_discovery(&self, name: &str, server: &Server, token: u64) -> bool {
        !self.shutdown
            && self.observed.get(name) == Some(server)
            && self.runtime.get(name).is_some_and(|runtime| {
                runtime.discovery_token == token && runtime.trusted.as_ref() == Some(server)
            })
    }

    /// True when `live` is still the ready, trusted session for the current
    /// generation and the manager is running.
    fn owns_call(&self, live: &Arc<Live>, generation: u64) -> bool {
        !self.shutdown
            && self.generation == generation
            && self.runtime.get(&live.name).is_some_and(|runtime| {
                matches!(runtime.state, RuntimeState::Ready { .. })
                    && runtime.trusted.as_ref() == Some(&live.config)
                    && runtime
                        .live
                        .as_ref()
                        .is_some_and(|current| Arc::ptr_eq(current, live))
            })
    }
}

struct Shared {
    store: Option<Store>,
    lookup: Lookup,
    auth: Arc<dyn AuthOps>,
    auto_connect: AtomicBool,
    state: Mutex<Inner>,
    wake: Condvar,
    /// Serializes file observation with application so concurrent reconciles
    /// cannot apply an older snapshot after a newer one.
    observe: Mutex<()>,
    /// Lazily acquired handle to the process-wide Tokio runtime.
    runtime: std::sync::OnceLock<Result<Arc<tokio::runtime::Runtime>, String>>,
    #[cfg(test)]
    stub: Option<Stub>,
    #[cfg(test)]
    fake: Option<FakeFactory>,
}
/// Cloneable handle to one session's MCP manager.
#[derive(Clone)]
pub(crate) struct Handle(Arc<Shared>);

impl std::fmt::Debug for Handle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("McpHandle")
    }
}

/// Fresh session manager: reads the default configuration once, starts
/// nothing until [`Handle::enable_auto_connect`] or an explicit connect, and
/// inherits no live connections from an earlier session.
pub(crate) fn start() -> Handle {
    let store = store::default_path().ok().map(Store::new);
    let lookup: Lookup = Arc::new(|name| std::env::var(name).ok());
    Handle::with(store, lookup)
}

impl Handle {
    fn with(store: Option<Store>, lookup: Lookup) -> Self {
        let shared = Shared::new(store, lookup);
        shared.reconcile_config();
        Handle(shared)
    }

    /// Manager bound to an explicit path, environment and fake transport.
    #[cfg(test)]
    fn with_fake(path: std::path::PathBuf, lookup: Lookup, fake: FakeFactory) -> Self {
        Self::with_fake_auth(path, lookup, fake, Arc::new(SharedAuth))
    }

    /// Manager bound to an explicit auth backend (tests never touch the vault).
    #[cfg(test)]
    fn with_fake_auth(
        path: std::path::PathBuf,
        lookup: Lookup,
        fake: FakeFactory,
        auth: Arc<dyn AuthOps>,
    ) -> Self {
        let shared = Arc::new(Shared {
            store: Some(Store::new(path)),
            lookup,
            auth,
            auto_connect: AtomicBool::new(false),
            state: Mutex::new(Inner::default()),
            wake: Condvar::new(),
            observe: Mutex::new(()),
            runtime: std::sync::OnceLock::new(),
            stub: None,
            fake: Some(fake),
        });
        shared.reconcile_config();
        Handle(shared)
    }

    /// Enable background auto-connect for healthy, ready-to-authenticate
    /// enabled servers and immediately reconcile the configuration.
    pub(crate) fn enable_auto_connect(&self) {
        self.0.auto_connect.store(true, Ordering::Release);
        #[cfg(test)]
        if self.0.stub.is_some() {
            return;
        }
        self.0.reconcile_config();
    }

    /// True when background auto-connect has been enabled for this session.
    pub(crate) fn auto_connect_enabled(&self) -> bool {
        #[cfg(test)]
        if self.0.stub.is_some() {
            return false;
        }
        self.0.auto_connect.load(Ordering::Acquire)
    }

    /// Monotonic counter bumped on any observable change.
    pub(crate) fn revision(&self) -> u64 {
        self.0.lock().revision
    }

    /// Safe runtime state of one configured server.
    pub(crate) fn state(&self, name: &str) -> RuntimeState {
        let inner = self.0.lock();
        inner
            .runtime
            .get(name)
            .map(|runtime| runtime.state.clone())
            .unwrap_or(RuntimeState::Untrusted)
    }

    /// Cached catalog of the current trusted generation. Never performs I/O.
    pub(crate) fn catalog(&self) -> Option<Catalog> {
        #[cfg(test)]
        if let Some(stub) = &self.0.stub {
            return stub.catalog.clone();
        }
        let inner = self.0.lock();
        if inner.shutdown {
            return None;
        }
        inner.catalog.clone()
    }

    /// Wait until no server is `Discovering` or `timeout` elapses.
    pub(crate) fn wait_discovering(&self, timeout: Duration) {
        self.wait_discovering_cancellable(timeout, None);
    }

    fn wait_discovering_cancellable(&self, timeout: Duration, cancel: Option<&AtomicBool>) {
        #[cfg(test)]
        if self.0.stub.is_some() {
            return;
        }
        let deadline = Instant::now() + timeout;
        let mut inner = self.0.lock();
        while !inner.shutdown
            && !cancel.is_some_and(|flag| flag.load(Ordering::SeqCst))
            && inner
                .runtime
                .values()
                .any(|runtime| matches!(runtime.state, RuntimeState::Discovering))
        {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            let (guard, _) = self
                .0
                .wake
                .wait_timeout(inner, remaining.min(WAIT_SLICE))
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            inner = guard;
        }
    }

    /// Ensure an idle eligible server is connecting, then wait until it leaves
    /// `Discovering`, `cancel` is set, or `timeout` elapses.
    pub(crate) fn wait_server(
        &self,
        name: &str,
        timeout: Duration,
        cancel: &AtomicBool,
    ) -> RuntimeState {
        #[cfg(test)]
        if self.0.stub.is_some() {
            return RuntimeState::Untrusted;
        }
        if cancel.load(Ordering::SeqCst) {
            return self.state(name);
        }
        let maybe_idle = {
            let inner = self.0.lock();
            if inner.shutdown {
                return RuntimeState::Untrusted;
            }
            match (inner.observed.get(name), inner.runtime.get(name)) {
                (Some(server), Some(runtime))
                    if server.enabled && matches!(runtime.state, RuntimeState::Untrusted) =>
                {
                    Some(server.clone())
                }
                _ => None,
            }
        };
        if let Some(server) = maybe_idle
            && matches!(self.0.health(&server), Health::Configured)
        {
            match self.0.credentials_ready(name, &server) {
                Ok(()) => {
                    let _ = self.0.start_discovery(name, &server);
                }
                Err(source) => {
                    let mut inner = self.0.lock();
                    if !inner.shutdown
                        && inner.observed.get(name) == Some(&server)
                        && let Some(runtime) = inner.runtime.get_mut(name)
                        && matches!(runtime.state, RuntimeState::Untrusted)
                    {
                        runtime.state = RuntimeState::MissingCredential {
                            source: source.clone(),
                        };
                        runtime.trusted = None;
                        publish(&mut inner);
                        inner.revision += 1;
                        drop(inner);
                        self.0.wake.notify_all();
                        return RuntimeState::MissingCredential { source };
                    }
                }
            }
        }
        let deadline = Instant::now() + timeout;
        let mut inner = self.0.lock();
        while !inner.shutdown
            && !cancel.load(Ordering::SeqCst)
            && matches!(
                inner.runtime.get(name).map(|runtime| &runtime.state),
                Some(RuntimeState::Discovering)
            )
        {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            let (guard, _) = self
                .0
                .wake
                .wait_timeout(inner, remaining.min(WAIT_SLICE))
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            inner = guard;
        }
        inner
            .runtime
            .get(name)
            .map(|runtime| runtime.state.clone())
            .unwrap_or(RuntimeState::Untrusted)
    }

    fn server_wait_budget(&self, name: &str) -> Duration {
        let inner = self.0.lock();
        let ms = inner
            .observed
            .get(name)
            .map(|server| server.startup_timeout_ms)
            .unwrap_or(TOOLBOX_SEARCH_WAIT.as_millis() as u64);
        Duration::from_millis(ms).min(TOOLBOX_SERVER_WAIT_CAP)
    }
}

impl Shared {
    fn new(store: Option<Store>, lookup: Lookup) -> Arc<Self> {
        Self::new_with_auth(store, lookup, Arc::new(SharedAuth))
    }

    fn new_with_auth(store: Option<Store>, lookup: Lookup, auth: Arc<dyn AuthOps>) -> Arc<Self> {
        Arc::new(Self {
            store,
            lookup,
            auth,
            auto_connect: AtomicBool::new(false),
            state: Mutex::new(Inner::default()),
            wake: Condvar::new(),
            observe: Mutex::new(()),
            runtime: std::sync::OnceLock::new(),
            #[cfg(test)]
            stub: None,
            #[cfg(test)]
            fake: None,
        })
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
    /// Process-wide Tokio runtime, acquired on first use.
    fn tokio(&self) -> Result<&tokio::runtime::Runtime, String> {
        let slot = self.runtime.get_or_init(|| {
            crate::llm::shared_runtime().map_err(|_| "Could not start the MCP runtime".to_owned())
        });
        slot.as_deref().map_err(|reason| reason.clone())
    }

    /// Run one close on the manager runtime without blocking the caller.
    fn spawn_close(
        self: &Arc<Self>,
        close: impl FnOnce(&tokio::runtime::Runtime) + Send + 'static,
    ) {
        let shared = self.clone();
        std::thread::spawn(move || {
            if let Ok(runtime) = shared.tokio() {
                close(runtime);
            }
        });
    }

    /// Close a session on the manager runtime without blocking the caller.
    fn close_session(self: &Arc<Self>, session: Arc<McpSession>) {
        self.spawn_close(move |runtime| {
            runtime.block_on(session.close());
        });
    }

    /// Close a transport on the manager runtime without blocking the caller.
    fn close_transport(self: &Arc<Self>, transport: Arc<dyn Transport>) {
        self.spawn_close(move |runtime| {
            let _ = runtime.block_on(transport.close());
        });
    }

    fn is_shutdown(&self) -> bool {
        self.lock().shutdown
    }

    fn health(&self, server: &Server) -> Health {
        let lookup = &self.lookup;
        store::health(server, &|key| lookup(key).map(OsString::from))
    }

    /// Capture the credential epoch for a server whose credentials can change
    /// from another process: grant epoch for Stored/OAuth, headers revision
    /// for `@stored` HTTP headers, and stored stdio revision for `@stored`
    /// stdio bindings. Always called off the state lock.
    fn credential_epoch(
        &self,
        name: &str,
        server: &Server,
    ) -> Result<Option<CredentialEpoch>, String> {
        read_credential_epoch(self.auth.as_ref(), name, server)
    }

    /// True when a live session still matches the current credential epoch.
    /// A refresh rotation keeps the grant epoch and therefore stays trusted.
    fn live_epoch_ok(&self, live: &Live) -> Result<(), String> {
        let Some(expected) = live.credential_epoch else {
            return Ok(());
        };
        match self.credential_epoch(&live.name, &live.config)? {
            Some(current) if current == expected => Ok(()),
            _ => Err("credentials changed; connect again".into()),
        }
    }

    /// Check credential-store readiness for `server` without spawning or
    /// revealing secrets. Always called off the state lock.
    fn credentials_ready(&self, name: &str, server: &Server) -> Result<(), String> {
        if has_http_auth(server)
            && let AuthStatus::Unusable { reason } = self.auth.status(name, server)
        {
            return Err(sanitize_line(&reason, MAX_REASON_CHARS));
        }
        if let Some(http) = server.http()
            && http.has_stored_headers()
        {
            let stored = self
                .auth
                .load_headers(name, server)
                .map_err(|reason| sanitize_line(&reason, MAX_REASON_CHARS))?;
            for header in http.stored_header_names() {
                if !stored.contains_key(header) {
                    return Err(format!(
                        "missing credential ({header} = {})",
                        store::STORED_ENV_SOURCE
                    ));
                }
            }
        }
        if has_stored_stdio(server) {
            self.auth
                .stdio_ready(self.store.as_ref().map(Store::path), name, server)
                .map_err(|reason| sanitize_line(&reason, MAX_REASON_CHARS))?;
        }
        Ok(())
    }

    /// Retire one live session whose credentials changed or became unusable.
    /// The caller must not hold the state lock. Never touches a replacement.
    fn invalidate_credentials(self: &Arc<Self>, live: &Arc<Live>, state: RuntimeState) {
        let mut inner = self.lock();
        if inner.shutdown {
            return;
        }
        let Some(runtime) = inner.runtime.get_mut(&live.name) else {
            return;
        };
        if !runtime
            .live
            .as_ref()
            .is_some_and(|current| Arc::ptr_eq(current, live))
        {
            return;
        }
        runtime.trusted = None;
        runtime.failed_epoch = None;
        runtime.discovery_token += 1;
        runtime.state = state;
        let closing = runtime.live.take().map(|current| current.session.clone());
        let transports: Vec<Arc<dyn Transport>> = runtime.discovering.take().into_iter().collect();
        inner.generation += 1;
        publish(&mut inner);
        inner.revision += 1;
        drop(inner);
        self.wake.notify_all();
        if let Some(session) = closing {
            self.close_session(session);
        }
        for transport in transports {
            self.close_transport(transport);
        }
    }

    /// Re-observe the configuration file and reconcile connections, generation
    /// and the published catalog. Launches enabled servers only when
    /// `auto_connect` is enabled and their credentials are ready.
    fn reconcile_config(self: &Arc<Self>) {
        let _observing = self
            .observe
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let observed = match &self.store {
            Some(store) => store.load().ok().map(|snapshot| snapshot.servers().clone()),
            None => None,
        };
        let (file_ok, config) = match observed {
            Some(config) => (true, config),
            None => (false, BTreeMap::new()),
        };
        // Health, credential epochs and cached tool names are computed before
        // taking the state lock: no lookup or file I/O while holding it.
        let (epoch_names, auto_connect, cache_needed) = {
            let inner = self.lock();
            if inner.shutdown {
                return;
            }
            let epoch_names: BTreeSet<String> = inner
                .runtime
                .iter()
                .filter(|(_, runtime)| {
                    runtime.live.is_some() || matches!(runtime.state, RuntimeState::Failed { .. })
                })
                .map(|(name, _)| name.clone())
                .collect();
            let cache_needed: Vec<(String, Server)> = if file_ok && self.store.is_some() {
                config
                    .iter()
                    .filter(|(name, server)| {
                        server.enabled
                            && (inner.observed.get(*name) != Some(*server)
                                || !inner.cached_names.contains_key(*name))
                    })
                    .map(|(name, server)| (name.clone(), server.clone()))
                    .collect()
            } else {
                Vec::new()
            };
            (
                epoch_names,
                self.auto_connect.load(Ordering::Acquire),
                cache_needed,
            )
        };
        let health: BTreeMap<String, Health> = config
            .iter()
            .map(|(name, server)| (name.clone(), self.health(server)))
            .collect();
        let epochs: BTreeMap<String, Result<Option<CredentialEpoch>, String>> = config
            .iter()
            .filter(|(name, server)| epoch_names.contains(*name) && uses_credential_store(server))
            .map(|(name, server)| (name.clone(), self.credential_epoch(name, server)))
            .collect();
        let loaded_cache: Vec<(String, Server, Vec<String>)> = match &self.store {
            Some(store) => cache_needed
                .into_iter()
                .map(|(name, server)| {
                    let names = toolbox::load_names(store.path(), &name, &server);
                    (name, server, names)
                })
                .collect(),
            None => Vec::new(),
        };
        let mut inner = self.lock();
        if inner.shutdown {
            return;
        }
        let mut changed: BTreeSet<String> = BTreeSet::new();
        if !file_ok || !inner.file_ok {
            // Unreadable or invalid input revokes everything.
            changed.extend(inner.observed.keys().cloned());
            changed.extend(config.keys().cloned());
        } else {
            for (name, server) in &config {
                if inner.observed.get(name) != Some(server) {
                    changed.insert(name.clone());
                }
            }
            for name in inner.observed.keys() {
                if !config.contains_key(name) {
                    changed.insert(name.clone());
                }
            }
        }
        // A cross-process login, logout or re-login changes the credential
        // epoch without changing the configuration file. Retire live sessions,
        // and allow a failed server to retry once after credentials change.
        for (name, epoch) in &epochs {
            let Some(runtime) = inner.runtime.get(name) else {
                continue;
            };
            if let Some(expected) = runtime.live.as_ref().and_then(|live| live.credential_epoch) {
                if !matches!(epoch, Ok(Some(current)) if *current == expected) {
                    changed.insert(name.clone());
                }
            } else if matches!(runtime.state, RuntimeState::Failed { .. })
                && let Some(recorded) = runtime.failed_epoch
                && let Ok(current) = epoch
                && *current != recorded
            {
                changed.insert(name.clone());
            }
        }
        // Health changes block (and revoke) only their own server: a missing
        // credential or a disabled entry retires trust and live aliases, and a
        // recovered credential restores the base state of an idle entry.
        for (name, server) in &config {
            let Some(runtime) = inner.runtime.get(name) else {
                continue;
            };
            let trusted = runtime.trusted.as_ref() == Some(server);
            let Some(state) = base_state(
                server,
                health.get(name).unwrap_or(&Health::Configured),
                trusted,
            ) else {
                continue;
            };
            if state == RuntimeState::Untrusted && !changed.contains(name) {
                // Keep `Failed` sticky until config or credential epoch changes
                // so auto-connect never enters a restart loop.
                if matches!(runtime.state, RuntimeState::Failed { .. }) {
                    continue;
                }
                // Keep stored/OAuth `MissingCredential` steady while
                // auto-connect is active; the candidate pass below re-checks
                // readiness without churning generation/revision.
                if auto_connect
                    && uses_credential_store(server)
                    && matches!(runtime.state, RuntimeState::MissingCredential { .. })
                {
                    continue;
                }
            }
            if runtime.state != state {
                changed.insert(name.clone());
            }
        }
        let (closing, transports, did_change) =
            if !changed.is_empty() || file_ok != inner.file_ok || inner.observed != config {
                inner.file_ok = file_ok;
                let (closing, transports) =
                    self.apply_change(&mut inner, config, changed, &health, loaded_cache);
                inner.revision += 1;
                (closing, transports, true)
            } else {
                let mut cache_updated = false;
                for (name, server, names) in loaded_cache {
                    if inner.observed.get(&name) == Some(&server)
                        && !inner.cached_names.contains_key(&name)
                    {
                        inner.cached_names.insert(name, names);
                        cache_updated = true;
                    }
                }
                if cache_updated {
                    publish(&mut inner);
                    inner.revision += 1;
                }
                (Vec::new(), Vec::new(), cache_updated)
            };
        drop(inner);
        if did_change {
            self.wake.notify_all();
        }
        for session in closing {
            self.close_session(session);
        }
        for transport in transports {
            self.close_transport(transport);
        }
        if !auto_connect || !file_ok {
            return;
        }
        let candidates: Vec<(String, Server, Option<String>)> = {
            let inner = self.lock();
            if inner.shutdown || !inner.file_ok {
                return;
            }
            inner
                .observed
                .iter()
                .filter_map(|(name, server)| {
                    if !server.enabled || !matches!(health.get(name), Some(Health::Configured)) {
                        return None;
                    }
                    match inner.runtime.get(name).map(|runtime| &runtime.state) {
                        Some(RuntimeState::Untrusted) => Some((name.clone(), server.clone(), None)),
                        Some(RuntimeState::MissingCredential { source })
                            if uses_credential_store(server) =>
                        {
                            Some((name.clone(), server.clone(), Some(source.clone())))
                        }
                        _ => None,
                    }
                })
                .collect()
        };
        if candidates.is_empty() {
            return;
        }
        let checked: Vec<_> = candidates
            .into_iter()
            .map(|(name, server, prev)| {
                let ready = self.credentials_ready(&name, &server);
                (name, server, prev, ready)
            })
            .collect();
        let mut to_spawn: Vec<(String, Server, u64)> = Vec::new();
        let mut updated = false;
        {
            let mut inner = self.lock();
            if inner.shutdown {
                return;
            }
            for (name, server, prev, ready) in checked {
                if inner.observed.get(&name) != Some(&server) {
                    continue;
                }
                let Some(runtime) = inner.runtime.get_mut(&name) else {
                    continue;
                };
                let eligible = match &runtime.state {
                    RuntimeState::Untrusted => true,
                    RuntimeState::MissingCredential { .. } => prev.is_some(),
                    _ => false,
                };
                if !eligible {
                    continue;
                }
                match ready {
                    Ok(()) => {
                        runtime.trusted = Some(server.clone());
                        runtime.failed_epoch = None;
                        runtime.state = RuntimeState::Discovering;
                        runtime.discovery_token += 1;
                        let token = runtime.discovery_token;
                        inner.busy += 1;
                        to_spawn.push((name, server, token));
                        updated = true;
                    }
                    Err(source) => {
                        if !matches!(
                            &runtime.state,
                            RuntimeState::MissingCredential { source: existing }
                                if existing == &source
                        ) {
                            runtime.trusted = None;
                            runtime.failed_epoch = None;
                            runtime.state = RuntimeState::MissingCredential { source };
                            updated = true;
                        }
                    }
                }
            }
            if updated {
                publish(&mut inner);
                inner.revision += 1;
            }
        }
        if updated {
            self.wake.notify_all();
        }
        for (name, server, token) in to_spawn {
            let shared = self.clone();
            std::thread::spawn(move || discovery_worker(shared, name, server, token));
        }
    }
}

impl Handle {
    /// Whether a connect or probe is in flight.
    pub(crate) fn busy(&self) -> bool {
        self.0.lock().busy > 0
    }

    /// Last probe outcome for one server, when a probe ran in this session.
    pub(crate) fn last_test(&self, name: &str) -> Option<Result<usize, String>> {
        self.0.lock().tests.get(name).cloned()
    }

    /// Re-observe the configuration file. When auto-connect is enabled, also
    /// starts healthy enabled servers whose credentials are ready.
    pub(crate) fn reconcile(&self) {
        #[cfg(test)]
        if self.0.stub.is_some() {
            return;
        }
        self.0.reconcile_config();
    }
}

/// State that does not depend on a live session. `None` keeps the trusted
/// phase (Discovering, Ready or Failed) of a healthy, trusted entry.
fn base_state(server: &Server, health: &Health, trusted: bool) -> Option<RuntimeState> {
    if !server.enabled || matches!(health, Health::Disabled) {
        return Some(RuntimeState::Disabled);
    }
    match health {
        Health::MissingCredential { reference } | Health::MissingEnvironment { reference, .. } => {
            return Some(RuntimeState::MissingCredential {
                source: reference.clone(),
            });
        }
        Health::InvalidCredential { reference } => {
            return Some(RuntimeState::Failed {
                reason: format!("invalid credential ({reference})"),
            });
        }
        Health::BlankEnvironment { child, reference } => {
            return Some(RuntimeState::Failed {
                reason: format!("blank environment variable {reference} for {child}"),
            });
        }
        Health::Disabled | Health::Configured => {}
    }
    (!trusted).then_some(RuntimeState::Untrusted)
}

/// Serialized provider descriptor byte size used for the `always_loaded` cap.
fn descriptor_bytes(descriptor: &ToolDescriptor) -> usize {
    serde_json::to_string(&serde_json::json!({
        "name": &descriptor.alias,
        "description": &descriptor.description,
        "parameters": &descriptor.schema,
    }))
    .map(|text| text.len())
    .unwrap_or(usize::MAX)
}

/// Short, sanitized status tag shown in the `toolbox` server menu.
fn menu_status(state: &RuntimeState) -> Option<String> {
    match state {
        RuntimeState::Ready { .. } => None,
        RuntimeState::Discovering => Some("connecting".into()),
        RuntimeState::Untrusted => Some("not connected".into()),
        RuntimeState::Disabled => Some("disabled".into()),
        RuntimeState::MissingCredential { source } => {
            let lower = source.to_ascii_lowercase();
            if lower.contains("not signed in") {
                Some("not signed in".into())
            } else if lower.contains("missing")
                || lower.contains("unavailable")
                || lower.contains("invalid")
            {
                Some(sanitize_line(source, MAX_MENU_STATUS_CHARS))
            } else {
                Some(sanitize_line(
                    &format!("missing credential: {source}"),
                    MAX_MENU_STATUS_CHARS,
                ))
            }
        }
        RuntimeState::Failed { reason } => {
            let short = sanitize_line(reason, MAX_MENU_STATUS_CHARS);
            if short.is_empty() {
                Some("failed".into())
            } else {
                Some(format!("failed: {short}"))
            }
        }
    }
}

/// Rebuild the published catalog for the current generation from live sessions
/// and the name-only cache for non-ready enabled servers.
///
/// Every valid tool up to `MAX_CATALOG_TOTAL` enters `tools` for `toolbox`
/// search/open/run. Servers configured with `always_loaded = true` also pack
/// sorted descriptors into `direct_tools` up to `MAX_DIRECT_DESCRIPTOR_BYTES`;
/// overflow stays searchable via `toolbox` and is counted in `direct_overflow`.
fn publish(inner: &mut Inner) {
    let generation = inner.generation;
    let has_enabled_servers = inner.observed.values().any(|server| server.enabled);
    let server_names: Vec<&str> = inner.observed.keys().map(String::as_str).collect();
    let ambiguous = servers_overlap(&server_names);
    let mut tools: Vec<ToolDescriptor> = Vec::new();
    let mut aliases: BTreeSet<String> = BTreeSet::new();
    let mut failed: Vec<(String, String)> = Vec::new();
    for (name, runtime) in &inner.runtime {
        let live = match (&runtime.state, &runtime.live) {
            (RuntimeState::Ready { .. }, Some(live)) => live.clone(),
            _ => continue,
        };
        let mut sorted_tools: Vec<&ToolDef> = live.catalog.tools.iter().collect();
        sorted_tools.sort_by(|left, right| left.name.cmp(&right.name));
        let mut accepted: Vec<ToolDescriptor> = Vec::new();
        let mut fresh: BTreeSet<String> = BTreeSet::new();
        let mut overflow = false;
        let is_ambiguous = ambiguous.contains(name);
        for tool in sorted_tools {
            let mut alias = readable_alias(name, &tool.name, is_ambiguous);
            if !protocol::is_valid_alias(&alias)
                || aliases.contains(&alias)
                || fresh.contains(&alias)
            {
                alias = tool_alias(name, &tool.name);
            }
            if !protocol::is_valid_alias(&alias)
                || aliases.contains(&alias)
                || fresh.contains(&alias)
            {
                // Collisions with other entries are rejected, never resolved by
                // decoding or overwriting an existing alias.
                continue;
            }
            let description = sanitize_line(
                &tool.provider_description(&live.redactor),
                MAX_DESCRIPTION_CHARS,
            );
            if description.is_empty() || !tool.input_schema.is_object() {
                continue;
            }
            if tools.len() + accepted.len() + 1 > MAX_CATALOG_TOTAL {
                overflow = true;
                break;
            }
            fresh.insert(alias.clone());
            accepted.push(ToolDescriptor {
                alias,
                server: name.clone(),
                tool: tool.name.clone(),
                description,
                schema: tool.input_schema.clone(),
            });
        }
        if overflow {
            failed.push((
                name.clone(),
                format!(
                    "MCP tool catalog exceeded {MAX_CATALOG_TOTAL} tools; use allow_tools to filter tools"
                ),
            ));
            continue;
        }
        aliases.extend(fresh);
        tools.extend(accepted);
    }
    for (name, reason) in failed {
        if let Some(runtime) = inner.runtime.get_mut(&name) {
            runtime.state = RuntimeState::Failed { reason };
            runtime.failed_epoch =
                Some(runtime.live.as_ref().and_then(|live| live.credential_epoch));
        }
    }
    tools.sort_by(|left, right| {
        left.server
            .cmp(&right.server)
            .then_with(|| left.tool.cmp(&right.tool))
    });
    let mut direct_tools: Vec<ToolDescriptor> = Vec::new();
    let mut direct_bytes = 0usize;
    let mut direct_overflow = 0usize;
    let mut direct_exhausted = false;
    for tool in &tools {
        if !inner
            .observed
            .get(&tool.server)
            .is_some_and(|server| server.always_loaded)
        {
            continue;
        }
        if direct_exhausted {
            direct_overflow += 1;
            continue;
        }
        let size = descriptor_bytes(tool);
        if direct_bytes.saturating_add(size) <= MAX_DIRECT_DESCRIPTOR_BYTES {
            direct_bytes = direct_bytes.saturating_add(size);
            direct_tools.push(tool.clone());
        } else {
            direct_exhausted = true;
            direct_overflow += 1;
        }
    }
    let mut menu: Vec<MenuServer> = Vec::new();
    for (name, server) in &inner.observed {
        if !server.enabled {
            continue;
        }
        let runtime = inner.runtime.get(name);
        if runtime.is_some_and(|runtime| matches!(runtime.state, RuntimeState::Ready { .. })) {
            let names: Vec<String> = tools
                .iter()
                .filter(|tool| tool.server == *name)
                .map(|tool| tool.tool.clone())
                .collect();
            menu.push(MenuServer {
                name: name.clone(),
                status: None,
                tools: names,
            });
        } else {
            let status = menu_status(
                runtime
                    .map(|runtime| &runtime.state)
                    .unwrap_or(&RuntimeState::Untrusted),
            );
            let cached = inner.cached_names.get(name).cloned().unwrap_or_default();
            menu.push(MenuServer {
                name: name.clone(),
                status,
                tools: cached,
            });
        }
    }
    inner.catalog = if !has_enabled_servers && tools.is_empty() {
        None
    } else {
        Some(Catalog {
            generation,
            tools,
            direct_tools,
            direct_overflow,
            menu,
            has_enabled_servers,
        })
    };
}

impl Shared {
    /// Apply one observed configuration change. The caller holds the lock and
    /// closes the returned sessions and transports after releasing it.
    fn apply_change(
        &self,
        inner: &mut Inner,
        config: BTreeMap<String, Server>,
        changed: BTreeSet<String>,
        health: &BTreeMap<String, Health>,
        loaded_cache: Vec<(String, Server, Vec<String>)>,
    ) -> (Vec<Arc<McpSession>>, Vec<Arc<dyn Transport>>) {
        let mut closing: Vec<Arc<McpSession>> = Vec::new();
        let mut transports: Vec<Arc<dyn Transport>> = Vec::new();
        // Any change advances the generation: every alias frozen for the
        // previous generation retires with it and is never redirected.
        inner.generation += 1;
        for name in &changed {
            if let Some(runtime) = inner.runtime.get_mut(name) {
                runtime.trusted = None;
                runtime.failed_epoch = None;
                runtime.discovery_token += 1;
                if let Some(live) = runtime.live.take() {
                    closing.push(live.session.clone());
                }
                if let Some(transport) = runtime.discovering.take() {
                    transports.push(transport);
                }
                runtime.state = RuntimeState::Untrusted;
            }
        }
        let entries: Vec<(String, Server)> = config
            .iter()
            .map(|(name, server)| (name.clone(), server.clone()))
            .collect();
        inner.runtime.retain(|name, _| config.contains_key(name));
        inner
            .cached_names
            .retain(|name, _| config.get(name).is_some_and(|server| server.enabled));
        for (name, server, names) in loaded_cache {
            if config.get(&name) == Some(&server)
                && (inner.observed.get(&name) != Some(&server)
                    || (!inner.cached_names.contains_key(&name)
                        && !inner.runtime.get(&name).is_some_and(|r| r.live.is_some())))
            {
                inner.cached_names.insert(name, names);
            }
        }
        inner.observed = config;
        for (name, server) in entries {
            let health = health.get(&name).cloned().unwrap_or(Health::Configured);
            let runtime = inner.runtime.entry(name).or_default();
            let trusted = runtime.trusted.as_ref() == Some(&server);
            if trusted
                && runtime
                    .live
                    .as_ref()
                    .is_some_and(|live| live.config != server)
                && let Some(live) = runtime.live.take()
            {
                closing.push(live.session.clone());
            }
            match base_state(&server, &health, trusted) {
                Some(state) => {
                    if state == RuntimeState::Untrusted
                        && (matches!(runtime.state, RuntimeState::Failed { .. })
                            || (self.auto_connect.load(Ordering::Acquire)
                                && uses_credential_store(&server)
                                && matches!(runtime.state, RuntimeState::MissingCredential { .. })))
                    {
                        continue;
                    }
                    runtime.state = state;
                }
                None => {
                    if !matches!(
                        runtime.state,
                        RuntimeState::Discovering
                            | RuntimeState::Ready { .. }
                            | RuntimeState::Failed { .. }
                    ) {
                        runtime.state = RuntimeState::Discovering;
                    }
                }
            }
        }
        publish(inner);
        (closing, transports)
    }
}

impl Handle {
    /// Release waits, drop every connection and reap owned children.
    /// Idempotent and safe from a drop path.
    pub(crate) fn shutdown(&self) {
        #[cfg(test)]
        if let Some(stub) = &self.0.stub {
            stub.shutdown.store(true, Ordering::SeqCst);
            return;
        }
        let (sessions, transports) = self.0.close_all();
        for session in sessions {
            self.0.close_session(session);
        }
        for transport in transports {
            self.0.close_transport(transport);
        }
    }
}

impl Drop for Shared {
    fn drop(&mut self) {
        // A manager dropped without an explicit shutdown still reaps children.
        let (sessions, transports) = self.close_all();
        if let Some(Ok(runtime)) = self.runtime.take() {
            for session in sessions {
                runtime.block_on(session.close());
            }
            for transport in transports {
                let _ = runtime.block_on(transport.close());
            }
            // The runtime is shared process-wide, so do not shut it down here.
        }
    }
}

impl Shared {
    fn close_all(&self) -> (Vec<Arc<McpSession>>, Vec<Arc<dyn Transport>>) {
        let mut inner = self.lock();
        let mut sessions = Vec::new();
        let mut transports = Vec::new();
        if !inner.shutdown {
            inner.shutdown = true;
            inner.generation += 1;
            inner.catalog = None;
            inner.revision += 1;
        }
        for runtime in inner.runtime.values_mut() {
            runtime.trusted = None;
            runtime.failed_epoch = None;
            runtime.discovery_token += 1;
            runtime.state = RuntimeState::Untrusted;
            if let Some(live) = runtime.live.take() {
                sessions.push(live.session.clone());
            }
            if let Some(transport) = runtime.discovering.take() {
                transports.push(transport);
            }
        }
        drop(inner);
        self.wake.notify_all();
        (sessions, transports)
    }
}

impl Shared {
    fn observed_entry(&self, name: &str) -> Result<Server, String> {
        self.lock()
            .observed
            .get(name)
            .cloned()
            .ok_or_else(|| format!("MCP server {name} is not configured"))
    }
}

impl Handle {
    /// Explicit trust for the currently observed entry, then discovery on a
    /// worker thread. Never blocks the caller. Hosts that hold a reviewed
    /// configuration value should call [`Handle::connect_reviewed`] instead.
    #[allow(dead_code, reason = "name-only convenience for hosts and tests")]
    pub(crate) fn connect(&self, name: &str) -> Result<(), String> {
        self.0.reconcile_config();
        let server = self.0.observed_entry(name)?;
        self.connect_reviewed(name, &server)
    }

    /// Explicit trust bound to the exact reviewed configuration value. The
    /// observed entry must still equal `reviewed`; trust is never keyed to the
    /// name alone and execution uses this immutable value.
    pub(crate) fn connect_reviewed(&self, name: &str, reviewed: &Server) -> Result<(), String> {
        let shared = &self.0;
        shared.reconcile_config();
        let server = shared.observed_entry(name)?;
        if &server != reviewed {
            return Err(format!(
                "MCP server {name} changed since review; review it again"
            ));
        }
        if !server.enabled {
            return Err(format!("MCP server {name} is disabled"));
        }
        if let Some(reason) = shared.health(&server).reason() {
            return Err(reason);
        }
        shared.start_discovery(name, &server)
    }

    /// Probe the committed configuration only: no trust, no tool call.
    #[allow(dead_code, reason = "name-only convenience for hosts and tests")]
    pub(crate) fn test(&self, name: &str) -> Result<(), String> {
        self.0.reconcile_config();
        let server = self.0.observed_entry(name)?;
        self.test_reviewed(name, &server)
    }

    /// Probe bound to the exact reviewed configuration value.
    pub(crate) fn test_reviewed(&self, name: &str, reviewed: &Server) -> Result<(), String> {
        let shared = &self.0;
        shared.reconcile_config();
        let server = shared.observed_entry(name)?;
        if &server != reviewed {
            return Err(format!(
                "MCP server {name} changed since review; review it again"
            ));
        }
        let verified = match &shared.store {
            Some(store) => store
                .inspect_locked(|snapshot| snapshot.get(name) == Some(&server))
                .unwrap_or(false),
            None => false,
        };
        if !verified {
            return Err(format!(
                "MCP server {name} changed since review; review it again"
            ));
        }
        if !server.enabled {
            return Err(format!("MCP server {name} is disabled"));
        }
        if let Some(reason) = shared.health(&server).reason() {
            return Err(reason);
        }
        {
            let mut inner = shared.lock();
            if inner.shutdown {
                return Err("MCP manager is shut down".into());
            }
            inner.busy += 1;
            inner.revision += 1;
        }
        let shared = shared.clone();
        let name = name.to_owned();
        std::thread::spawn(move || {
            let result = probe_server(&shared, &name, &server);
            let mut inner = shared.lock();
            inner.busy = inner.busy.saturating_sub(1);
            if !inner.shutdown {
                inner.tests.insert(name, result);
            }
            inner.revision += 1;
        });
        Ok(())
    }
}

impl Shared {
    fn start_discovery(self: &Arc<Self>, name: &str, server: &Server) -> Result<(), String> {
        let (token, previous) = {
            let mut inner = self.lock();
            if inner.shutdown {
                return Err("MCP manager is shut down".into());
            }
            if inner.observed.get(name) != Some(server) {
                return Err(format!("MCP server {name} changed before connecting"));
            }
            let runtime = inner.runtime.entry(name.to_owned()).or_default();
            if runtime.trusted.as_ref() == Some(server)
                && matches!(
                    runtime.state,
                    RuntimeState::Ready { .. } | RuntimeState::Discovering
                )
            {
                return Ok(());
            }
            let previous = runtime.live.take();
            runtime.trusted = Some(server.clone());
            runtime.failed_epoch = None;
            runtime.state = RuntimeState::Discovering;
            runtime.discovery_token += 1;
            let token = runtime.discovery_token;
            inner.busy += 1;
            publish(&mut inner);
            inner.revision += 1;
            (token, previous)
        };
        if let Some(live) = previous {
            self.close_session(live.session.clone());
        }
        let shared = self.clone();
        let name = name.to_owned();
        let server = server.clone();
        std::thread::spawn(move || discovery_worker(shared, name, server, token));
        Ok(())
    }
}

/// Sanitized single-line reason for a safe UI or error message.
fn reason(error: &McpError) -> String {
    sanitize_line(&error.to_string(), MAX_REASON_CHARS)
}
/// One opened MCP session with its resolved transport metadata.
struct Opened {
    session: Arc<McpSession>,
    catalog: ToolCatalog,
    redactor: Redactor,
    credential_epoch: Option<CredentialEpoch>,
}

fn register_discovering(
    shared: &Arc<Shared>,
    name: &str,
    server: &Server,
    token: Option<u64>,
    transport: &Arc<dyn Transport>,
) -> Result<(), String> {
    match token {
        Some(token) => {
            let mut inner = shared.lock();
            if !inner.owns_discovery(name, server, token) {
                drop(inner);
                shared.close_transport(transport.clone());
                return Err("Discovery was revoked before it started".into());
            }
            if let Some(runtime) = inner.runtime.get_mut(name) {
                runtime.discovering = Some(transport.clone());
            }
        }
        None => {
            if shared.is_shutdown() {
                shared.close_transport(transport.clone());
                return Err("MCP manager is shut down".into());
            }
        }
    }
    Ok(())
}

/// Launch one transport and complete discovery for `server`. When `token` is
/// set the transport is registered so a revocation can close it promptly. The
/// startup deadline covers launch, negotiation and tool listing together.
fn open_session(
    shared: &Arc<Shared>,
    name: &str,
    server: &Server,
    token: Option<u64>,
) -> Result<Opened, String> {
    let preference = ProtocolPreference::parse(server.protocol.as_str()).map_err(|e| reason(&e))?;
    // Refuse a revoked or shut-down discovery before spawning anything.
    if let Some(token) = token
        && !shared.lock().owns_discovery(name, server, token)
    {
        return Err("Discovery was revoked before it started".into());
    }
    let startup = Duration::from_millis(server.startup_timeout_ms);
    let deadline = Instant::now() + startup;
    // Credential status and epoch are read here, off the manager state lock
    // and off the render thread, before any transport is created.
    if has_http_auth(server)
        && let AuthStatus::Unusable { reason } = shared.auth.status(name, server)
    {
        return Err(sanitize_line(&reason, MAX_REASON_CHARS));
    }
    if let Some(http) = server.http()
        && http.has_stored_headers()
    {
        let stored = shared
            .auth
            .load_headers(name, server)
            .map_err(|reason| sanitize_line(&reason, MAX_REASON_CHARS))?;
        for header in http.stored_header_names() {
            if !stored.contains_key(header) {
                return Err(format!(
                    "missing credential ({header} = {})",
                    store::STORED_ENV_SOURCE
                ));
            }
        }
    }
    let credential_epoch = shared.credential_epoch(name, server)?;
    let (transport, stdio_handle, _destination, mut redactor) =
        build_transport(shared, name, server, credential_epoch)?;
    register_discovering(shared, name, server, token, &transport)?;
    let config = SessionConfig {
        server: name.to_owned(),
        preference,
        // Negotiation shares the remaining startup budget instead of starting
        // a fresh one, so launch plus handshake stay inside one deadline.
        startup_timeout: deadline.saturating_duration_since(Instant::now()),
        redactor: redactor.clone(),
    };
    let runtime = shared.tokio()?;
    let session = match runtime.block_on(McpSession::connect(transport.clone(), config)) {
        Ok(session) => Arc::new(session),
        Err(McpError::UnknownOutcome(_))
            if server.stdio().is_some()
                && preference == ProtocolPreference::Auto
                && !stdio_handle
                    .as_ref()
                    .is_some_and(|handle| handle.saw_frame())
                && Instant::now() < deadline =>
        {
            // Strict legacy stdio servers (e.g. rmcp) exit with EOF on the
            // modern `server/discover` probe instead of returning a JSON-RPC
            // error. Close the dead child and retry once with legacy `initialize`.
            shared.close_transport(transport);
            let (retry_transport, _, _retry_dest, retry_redactor) =
                build_transport(shared, name, server, credential_epoch)?;
            register_discovering(shared, name, server, token, &retry_transport)?;
            redactor = retry_redactor;
            let retry_config = SessionConfig {
                server: name.to_owned(),
                preference: ProtocolPreference::Legacy,
                startup_timeout: deadline.saturating_duration_since(Instant::now()),
                redactor: redactor.clone(),
            };
            match runtime.block_on(McpSession::connect(retry_transport.clone(), retry_config)) {
                Ok(session) => Arc::new(session),
                Err(error) => {
                    shared.close_transport(retry_transport);
                    return Err(reason(&error));
                }
            }
        }
        Err(error) => {
            shared.close_transport(transport);
            return Err(reason(&error));
        }
    };
    let filter = ToolFilter::from_allow_tools(server.allow_tools.as_deref());
    let catalog = match runtime.block_on(session.list_tools(&filter, deadline)) {
        Ok(catalog) => catalog,
        Err(error) => {
            runtime.block_on(session.close());
            return Err(reason(&error));
        }
    };
    // A login, logout or re-login during discovery must not return or publish
    // a session bound to the previous credentials.
    match shared.credential_epoch(name, server) {
        Ok(current) if current == credential_epoch => {}
        _ => {
            runtime.block_on(session.close());
            return Err("credentials changed; connect again".into());
        }
    }
    Ok(Opened {
        session,
        catalog,
        redactor,
        credential_epoch,
    })
}

/// Probe one entry: discovery only, never a tool call and never trust.
fn probe_server(shared: &Arc<Shared>, name: &str, server: &Server) -> Result<usize, String> {
    let opened = open_session(shared, name, server, None)?;
    let tools = opened.catalog.tools.len();
    shared.close_session(opened.session);
    Ok(tools)
}

/// Runs one discovery: publish a complete catalog or a safe failure.
/// Results for a revoked or replaced generation are discarded.
fn discovery_worker(shared: Arc<Shared>, name: String, server: Server, token: u64) {
    let result = open_session(&shared, &name, &server, Some(token));
    let (cached_names, failed_epoch) = match &result {
        Ok(opened) => {
            let names: Vec<String> = opened
                .catalog
                .tools
                .iter()
                .map(|tool| tool.name.clone())
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect();
            if shared.lock().owns_discovery(&name, &server, token)
                && let Some(store) = &shared.store
            {
                toolbox::save_names(store.path(), &name, &server, &names);
            }
            (Some(names), None)
        }
        Err(_) => (None, shared.credential_epoch(&name, &server).ok().flatten()),
    };
    let mut inner = shared.lock();
    inner.busy = inner.busy.saturating_sub(1);
    let ours = inner.owns_discovery(&name, &server, token);
    if let Some(runtime) = inner.runtime.get_mut(&name)
        && runtime.discovery_token == token
    {
        runtime.discovering = None;
    }
    let mut closing = None;
    match result {
        Ok(opened) if ours => {
            let tools = opened.catalog.tools.len();
            if let Some(names) = cached_names {
                inner.cached_names.insert(name.clone(), names);
            }
            let previous = inner.runtime.get_mut(&name).and_then(|runtime| {
                runtime.state = RuntimeState::Ready { tools };
                runtime.failed_epoch = None;
                runtime.live.replace(Arc::new(Live {
                    name: name.clone(),
                    config: server,
                    session: opened.session,
                    redactor: opened.redactor,
                    catalog: opened.catalog,
                    discovered: Instant::now(),
                    credential_epoch: opened.credential_epoch,
                }))
            });
            publish(&mut inner);
            inner.revision += 1;
            closing = previous.map(|live| live.session.clone());
        }
        Ok(opened) => {
            closing = Some(opened.session);
        }
        Err(reason) if ours => {
            if let Some(runtime) = inner.runtime.get_mut(&name) {
                runtime.state = RuntimeState::Failed { reason };
                runtime.failed_epoch = Some(failed_epoch);
            }
            publish(&mut inner);
            inner.revision += 1;
        }
        Err(_) => {}
    }
    drop(inner);
    shared.wake.notify_all();
    if let Some(session) = closing {
        shared.close_session(session);
    }
}

/// Build one transport for `server`. Credentials resolve at use and their
/// literal values are registered for redaction; nothing is logged.
type BuiltTransport = (
    Arc<dyn Transport>,
    Option<Arc<crate::mcp::stdio::StdioTransport>>,
    String,
    Redactor,
);

fn build_transport(
    shared: &Shared,
    name: &str,
    server: &Server,
    credential_epoch: Option<CredentialEpoch>,
) -> Result<BuiltTransport, String> {
    if let Some(stdio) = server.stdio() {
        let config = stdio_config(stdio);
        let destination = crate::mcp::stdio::destination(&config).map_err(|e| reason(&e))?;
        #[cfg(test)]
        if let Some(fake) = &shared.fake {
            let transport = fake(name, server)?;
            let redactor = Redactor::with_secrets(crate::mcp::stdio::secrets(&stdio.env));
            return Ok((transport, None, destination, redactor));
        }
        // One resolution for child environment and redaction values.
        let mut env_lookup = |key: &str| (shared.lookup)(key);
        let prepared = crate::mcp::stdio::prepare_for_with(name, &config, &mut env_lookup)
            .map_err(|e| reason(&e))?;
        let redactor = Redactor::with_secrets(prepared.secrets().to_vec());
        let stdio_transport =
            crate::mcp::stdio::spawn_prepared(prepared).map_err(|e| reason(&e))?;
        let transport: Arc<dyn Transport> = stdio_transport.clone();
        return Ok((transport, Some(stdio_transport), destination, redactor));
    }
    let Some(http) = server.http() else {
        return Err("Server has no usable transport".into());
    };
    let destination = crate::mcp::http::destination_http(http).map_err(|e| reason(&e))?;
    let redactor = if has_http_auth(server) || has_stored_headers(server) {
        Redactor::with_secrets(shared.auth.redaction_secrets(name, server))
    } else {
        Redactor::new()
    };
    let (auth_header, auth_prefix) = http
        .auth
        .effective_header()
        .unwrap_or(("Authorization", "Bearer "));
    let config = if has_http_auth(server) || has_stored_headers(server) {
        // Tokens and stored headers resolve at use and re-check the epoch.
        let source = Arc::new(ManagerTokenSource {
            auth: shared.auth.clone(),
            lookup: shared.lookup.clone(),
            name: name.to_owned(),
            server: server.clone(),
            expected_epoch: credential_epoch,
            redactor: redactor.clone(),
            last_token: Mutex::new(None),
        });
        crate::mcp::http::HttpConfig::with_source(name.to_owned(), http.url.clone(), source)
            .map_err(|e| reason(&e))?
            .with_auth_header(auth_header, auth_prefix)
    } else {
        let token = http
            .auth
            .resolve(|key| (shared.lookup)(key))
            .map_err(|error| error.to_string())?
            .map(store::Secret::into_string);
        if let Some(token) = &token {
            redactor.include(token.clone());
        }
        let extra = resolve_http_headers(http, &shared.lookup, None)?;
        for (_, value) in &extra {
            redactor.include(value.clone());
        }
        let mut config = crate::mcp::http::HttpConfig::new(name.to_owned(), http.url.clone(), None)
            .map_err(|e| reason(&e))?
            .with_auth_header(auth_header, auth_prefix)
            .with_headers(extra);
        config.token = token;
        config
    };
    #[cfg(test)]
    if let Some(fake) = &shared.fake {
        let transport = fake(name, server)?;
        return Ok((transport, None, destination, redactor));
    }
    let transport = crate::mcp::http::spawn(config).map_err(|e| reason(&e))?;
    Ok((transport, None, destination, redactor))
}
fn deny(message: impl Into<String>) -> Outcome {
    Outcome::Denied {
        message: message.into(),
    }
}

/// Admission result: validated and bound to an immutable copy of the arguments
/// and the live trusted session.
struct Admitted {
    key: u64,
    live: Arc<Live>,
    tool: ToolDef,
    arguments: Value,
    generation: u64,
    server: Server,
}

enum MatchError {
    NotFound,
    Ambiguous(Vec<String>),
}

fn match_tool(
    tools: &[ToolDescriptor],
    name: &str,
    server_hint: Option<&str>,
) -> Result<ToolDescriptor, MatchError> {
    let by_alias: Vec<&ToolDescriptor> = tools
        .iter()
        .filter(|tool| tool.alias == name && server_hint.is_none_or(|srv| tool.server == srv))
        .collect();
    if by_alias.len() == 1 {
        return Ok(by_alias[0].clone());
    }
    if by_alias.len() > 1 {
        return Err(MatchError::Ambiguous(
            by_alias
                .into_iter()
                .map(|tool| format!("{}/{}", tool.server, tool.tool))
                .collect(),
        ));
    }
    if let Some((srv, tool_name)) = name.split_once('/')
        && server_hint.is_none_or(|hint| hint == srv)
        && let Some(found) = tools
            .iter()
            .find(|tool| tool.server == srv && tool.tool == tool_name)
    {
        return Ok(found.clone());
    }
    let by_name: Vec<&ToolDescriptor> = tools
        .iter()
        .filter(|tool| tool.tool == name && server_hint.is_none_or(|srv| tool.server == srv))
        .collect();
    if by_name.len() == 1 {
        return Ok(by_name[0].clone());
    }
    if by_name.len() > 1 {
        return Err(MatchError::Ambiguous(
            by_name
                .into_iter()
                .map(|tool| format!("{}/{}", tool.server, tool.tool))
                .collect(),
        ));
    }
    Err(MatchError::NotFound)
}

fn format_ambiguous(name: &str, candidates: &[String]) -> String {
    let listed: Vec<String> = candidates
        .iter()
        .take(8)
        .map(|item| sanitize_line(item, 96))
        .collect();
    let suffix = if candidates.len() > listed.len() {
        format!(", and {} more", candidates.len() - listed.len())
    } else {
        String::new()
    };
    format!(
        "Ambiguous MCP tool `{}`: matches {}{suffix}. Specify `server` or `server/tool`.",
        sanitize_line(name, 64),
        listed.join(", ")
    )
}

fn truncate_utf8(text: &str, max_bytes: usize) -> &str {
    if text.len() <= max_bytes {
        return text;
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

fn render_search_payload(
    items: &[SearchEntry],
    total: usize,
    next_cursor: Option<&str>,
    unavailable: &[Value],
) -> String {
    let item_values: Vec<Value> = items
        .iter()
        .map(|item| {
            serde_json::json!({
                "alias": item.alias,
                "server": item.server,
                "tool": item.tool,
                "description": item.description,
            })
        })
        .collect();
    let mut body = serde_json::Map::new();
    body.insert("items".into(), Value::Array(item_values));
    body.insert("total".into(), Value::from(total));
    if let Some(cursor) = next_cursor {
        body.insert("next_cursor".into(), Value::from(cursor));
    }
    if !unavailable.is_empty() {
        body.insert("unavailable".into(), Value::Array(unavailable.to_vec()));
    }
    serde_json::to_string(&Value::Object(body))
        .unwrap_or_else(|_| r#"{"items":[],"total":0}"#.into())
}

impl Handle {
    /// Search discovered MCP tools via BM25, returning compact JSON capped at
    /// [`toolbox::MAX_SEARCH_RESULT_BYTES`].
    pub(crate) fn toolbox_search(
        &self,
        query: Option<&str>,
        server: Option<&str>,
        limit: usize,
        cursor: Option<&str>,
        cancel: &AtomicBool,
    ) -> Result<String, String> {
        if cancel.load(Ordering::SeqCst) {
            return Err("MCP tool search cancelled".into());
        }
        let server_filter = server.map(str::trim).filter(|name| !name.is_empty());
        let is_stub = {
            #[cfg(test)]
            {
                self.0.stub.is_some()
            }
            #[cfg(not(test))]
            {
                false
            }
        };
        if !is_stub {
            self.0.reconcile_config();
            if let Some(target) = server_filter {
                let budget = self.server_wait_budget(target);
                let _ = self.wait_server(target, budget, cancel);
            } else {
                self.wait_discovering_cancellable(TOOLBOX_SEARCH_WAIT, Some(cancel));
            }
            if cancel.load(Ordering::SeqCst) {
                return Err("MCP tool search cancelled".into());
            }
        }
        let catalog = self.catalog();
        let entries: Vec<SearchEntry> = catalog
            .as_ref()
            .map(|cat| {
                cat.tools
                    .iter()
                    .map(|tool| SearchEntry {
                        alias: tool.alias.clone(),
                        server: tool.server.clone(),
                        tool: tool.tool.clone(),
                        description: sanitize_line(&tool.description, MAX_DESCRIPTION_CHARS),
                    })
                    .collect()
            })
            .unwrap_or_default();
        let page = toolbox::search(&entries, query, server_filter, limit, cursor)?;
        let start_offset = cursor
            .and_then(|raw| raw.parse::<usize>().ok())
            .unwrap_or(0)
            .min(page.total);
        let mut unavailable: Vec<Value> = catalog
            .as_ref()
            .map(|cat| {
                cat.menu
                    .iter()
                    .filter(|entry| server_filter.is_none_or(|target| entry.name == target))
                    .filter_map(|entry| {
                        entry.status.as_ref().map(|status| {
                            serde_json::json!({
                                "server": entry.name,
                                "status": status,
                            })
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();
        if !is_stub
            && let Some(target) = server_filter
            && unavailable.is_empty()
            && !catalog
                .as_ref()
                .is_some_and(|cat| cat.menu.iter().any(|entry| entry.name == target))
            && matches!(self.state(target), RuntimeState::Disabled)
        {
            unavailable.push(serde_json::json!({
                "server": target,
                "status": "disabled",
            }));
        }
        let mut kept = page.items;
        let compute_cursor = |count: usize| {
            let next = start_offset.saturating_add(count);
            (next < page.total).then(|| next.to_string())
        };
        let mut next_cursor = page.next_cursor;
        let mut rendered =
            render_search_payload(&kept, page.total, next_cursor.as_deref(), &unavailable);
        while rendered.len() > toolbox::MAX_SEARCH_RESULT_BYTES && kept.len() > 1 {
            kept.pop();
            next_cursor = compute_cursor(kept.len());
            rendered =
                render_search_payload(&kept, page.total, next_cursor.as_deref(), &unavailable);
        }
        if rendered.len() > toolbox::MAX_SEARCH_RESULT_BYTES && !kept.is_empty() {
            let excess = rendered.len() - toolbox::MAX_SEARCH_RESULT_BYTES;
            let trimmed = truncate_utf8(
                &kept[0].description,
                kept[0].description.len().saturating_sub(excess),
            )
            .to_owned();
            kept[0].description = trimmed;
            rendered =
                render_search_payload(&kept, page.total, next_cursor.as_deref(), &unavailable);
            if rendered.len() > toolbox::MAX_SEARCH_RESULT_BYTES {
                kept[0].description.clear();
                rendered =
                    render_search_payload(&kept, page.total, next_cursor.as_deref(), &unavailable);
            }
        }
        while rendered.len() > toolbox::MAX_SEARCH_RESULT_BYTES && !unavailable.is_empty() {
            unavailable.pop();
            rendered =
                render_search_payload(&kept, page.total, next_cursor.as_deref(), &unavailable);
        }
        Ok(rendered)
    }

    fn resolve_toolbox_target(
        &self,
        name: &str,
        server: Option<&str>,
        cancel: &AtomicBool,
    ) -> Result<(u64, ToolDescriptor), String> {
        let name = name.trim();
        if name.is_empty() {
            return Err("MCP tool name must not be empty".into());
        }
        let server_hint = server.map(str::trim).filter(|value| !value.is_empty());
        if cancel.load(Ordering::SeqCst) {
            return Err("MCP tool operation cancelled".into());
        }
        let is_stub = {
            #[cfg(test)]
            {
                self.0.stub.is_some()
            }
            #[cfg(not(test))]
            {
                false
            }
        };
        if !is_stub {
            self.0.reconcile_config();
        }
        let initial = self.catalog();
        if let Some(catalog) = &initial {
            match match_tool(&catalog.tools, name, server_hint) {
                Ok(descriptor) => return Ok((catalog.generation, descriptor)),
                Err(MatchError::Ambiguous(candidates)) => {
                    return Err(format_ambiguous(name, &candidates));
                }
                Err(MatchError::NotFound) => {}
            }
        }
        if is_stub {
            return Err(unknown_alias(name));
        }
        let targets: Vec<String> = {
            let inner = self.0.lock();
            if inner.shutdown {
                return Err("MCP manager is shut down".into());
            }
            let mut found: Vec<String> = Vec::new();
            if let Some(hint) = server_hint {
                found.push(hint.to_owned());
            } else if let Some((srv, _)) = name.split_once('/') {
                found.push(srv.to_owned());
            } else if let Some(rest) = name.strip_prefix(PREFIX) {
                for (configured, srv) in &inner.observed {
                    if srv.enabled
                        && rest.starts_with(configured)
                        && rest.as_bytes().get(configured.len()..configured.len() + 2)
                            == Some(b"__")
                    {
                        found.push(configured.clone());
                    }
                }
                found.sort_by(|left, right| right.len().cmp(&left.len()).then(left.cmp(right)));
            } else {
                for (configured, srv) in &inner.observed {
                    if srv.enabled
                        && inner
                            .cached_names
                            .get(configured)
                            .is_some_and(|names| names.iter().any(|item| item == name))
                    {
                        found.push(configured.clone());
                    }
                }
            }
            found
        };
        if targets.is_empty() {
            self.wait_discovering_cancellable(TOOLBOX_SEARCH_WAIT, Some(cancel));
        } else {
            for target in &targets {
                let enabled = self
                    .0
                    .lock()
                    .observed
                    .get(target)
                    .is_some_and(|srv| srv.enabled);
                if enabled {
                    let budget = self.server_wait_budget(target);
                    let _ = self.wait_server(target, budget, cancel);
                    if cancel.load(Ordering::SeqCst) {
                        return Err("MCP tool operation cancelled".into());
                    }
                }
            }
        }
        if cancel.load(Ordering::SeqCst) {
            return Err("MCP tool operation cancelled".into());
        }
        let refreshed = self.catalog();
        if let Some(catalog) = &refreshed {
            match match_tool(&catalog.tools, name, server_hint) {
                Ok(descriptor) => return Ok((catalog.generation, descriptor)),
                Err(MatchError::Ambiguous(candidates)) => {
                    return Err(format_ambiguous(name, &candidates));
                }
                Err(MatchError::NotFound) => {}
            }
        }
        if targets.len() == 1 {
            let target = &targets[0];
            let safe_target = sanitize_line(target, 64);
            let inner = self.0.lock();
            return match inner.observed.get(target) {
                None => Err(format!("MCP server `{safe_target}` is not configured")),
                Some(srv) if !srv.enabled => Err(format!("MCP server `{safe_target}` is disabled")),
                Some(_) => match inner.runtime.get(target).map(|runtime| &runtime.state) {
                    Some(RuntimeState::Ready { .. }) => Err(format!(
                        "Unknown MCP tool `{}` on server `{safe_target}`",
                        sanitize_line(name, 64)
                    )),
                    Some(state) => Err(format!(
                        "MCP server `{safe_target}` is not ready ({})",
                        menu_status(state).unwrap_or_else(|| "unavailable".into())
                    )),
                    None => Err(format!("MCP server `{safe_target}` is not connected")),
                },
            };
        }
        let any_unavailable = refreshed
            .as_ref()
            .is_some_and(|cat| cat.menu.iter().any(|entry| entry.status.is_some()));
        if any_unavailable {
            Err(format!(
                "{} (some MCP servers are unavailable; run toolbox search or /mcp)",
                unknown_alias(name)
            ))
        } else {
            Err(unknown_alias(name))
        }
    }

    /// Return the full descriptor and input schema for one tool as compact JSON
    /// capped at [`toolbox::MAX_SELECTED_SCHEMA_BYTES`]. Connects an idle
    /// target server on demand when known.
    pub(crate) fn toolbox_open(
        &self,
        name: &str,
        server: Option<&str>,
        cancel: &AtomicBool,
    ) -> Result<String, String> {
        let (_, descriptor) = self.resolve_toolbox_target(name, server, cancel)?;
        let mut payload = serde_json::json!({
            "alias": descriptor.alias,
            "server": descriptor.server,
            "tool": descriptor.tool,
            "description": descriptor.description,
            "input_schema": descriptor.schema,
        });
        let mut text = serde_json::to_string(&payload)
            .map_err(|_| "Could not serialize tool schema".to_owned())?;
        if text.len() > toolbox::MAX_SELECTED_SCHEMA_BYTES {
            payload["description"] = Value::String(String::new());
            text = serde_json::to_string(&payload)
                .map_err(|_| "Could not serialize tool schema".to_owned())?;
            if text.len() > toolbox::MAX_SELECTED_SCHEMA_BYTES {
                return Err(format!(
                    "Tool schema for {}/{} exceeds the 64 KiB limit",
                    sanitize_line(&descriptor.server, 64),
                    sanitize_line(&descriptor.tool, 64)
                ));
            }
        }
        Ok(text)
    }

    /// Resolve (and connect on demand when known) a tool and invoke it directly
    /// without requiring a prior `open`. Always routes through [`Handle::invoke`].
    pub(crate) fn toolbox_run(
        &self,
        name: &str,
        server: Option<&str>,
        request: u64,
        call_id: &str,
        arguments: &Value,
        cancel: &AtomicBool,
    ) -> Result<ToolboxRun, String> {
        let (generation, descriptor) = self.resolve_toolbox_target(name, server, cancel)?;
        let outcome = self.invoke(
            Invoke {
                generation,
                request,
                call_id,
                alias: &descriptor.alias,
                arguments,
            },
            cancel,
        );
        Ok(ToolboxRun {
            server: descriptor.server,
            tool: descriptor.tool,
            outcome,
        })
    }

    /// Admit and dispatch one provider tool call. Blocks the calling agent
    /// thread only; never the render loop.
    pub(crate) fn invoke(&self, request: Invoke<'_>, cancel: &AtomicBool) -> Outcome {
        #[cfg(test)]
        if let Some(stub) = &self.0.stub {
            stub.invoked
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .push(SeenInvoke {
                    generation: request.generation,
                    request: request.request,
                    call_id: request.call_id.to_owned(),
                    alias: request.alias.to_owned(),
                });
            return stub.outcome.clone();
        }
        self.0.invoke(request, cancel)
    }
}

impl Shared {
    fn invoke(self: &Arc<Self>, request: Invoke<'_>, cancel: &AtomicBool) -> Outcome {
        let _ = (request.request, request.call_id);
        if cancel.load(Ordering::SeqCst) {
            return deny("MCP tool call cancelled");
        }
        // Re-observe the file at admission: an unreadable file revokes all.
        self.reconcile_config();
        let admitted = match self.admit(&request) {
            Ok(admitted) => admitted,
            Err(message) => return Outcome::Denied { message },
        };
        if cancel.load(Ordering::SeqCst) {
            return deny("MCP tool call cancelled");
        }
        // A cross-process logout or re-login retires the session and denies
        // before anything is sent.
        if let Err(message) = self.live_epoch_ok(&admitted.live) {
            self.invalidate_credentials(&admitted.live, RuntimeState::Untrusted);
            return Outcome::Denied { message };
        }
        // Recheck the configuration under the cooperating lock at send admission.
        self.reconcile_config();
        if let Err(message) = self.admit_send(&admitted) {
            return Outcome::Denied { message };
        }
        self.dispatch(&admitted, cancel)
    }

    /// Re-verify generation, trust and the live session under the cooperating
    /// configuration lock right before sending; nothing is sent if any check fails.
    fn admit_send(&self, admitted: &Admitted) -> Result<(), String> {
        let Some(store) = &self.store else {
            return Err("MCP configuration is not available; call denied".into());
        };
        store
            .inspect_locked(|snapshot| self.admit_snapshot(admitted, snapshot.servers()))
            .unwrap_or_else(|_| Err("Could not verify the MCP configuration; call denied".into()))
    }

    /// Decision taken while the configuration lock is held.
    fn admit_snapshot(
        &self,
        admitted: &Admitted,
        servers: &BTreeMap<String, Server>,
    ) -> Result<(), String> {
        let inner = self.lock();
        if inner.shutdown {
            return Err("MCP manager is shut down".into());
        }
        if inner.generation != admitted.generation {
            return Err("MCP tool catalog changed; call denied".into());
        }
        if servers != &inner.observed {
            return Err("MCP configuration changed; call denied".into());
        }
        let name = &admitted.live.name;
        if servers.get(name) != Some(&admitted.server) {
            return Err("MCP server configuration changed; call denied".into());
        }
        let runtime = inner
            .runtime
            .get(name)
            .ok_or_else(|| "MCP server is no longer configured".to_owned())?;
        if !matches!(runtime.state, RuntimeState::Ready { .. })
            || runtime.trusted.as_ref() != Some(&admitted.server)
            || !runtime
                .live
                .as_ref()
                .is_some_and(|live| Arc::ptr_eq(live, &admitted.live))
        {
            return Err("MCP server is no longer trusted for this call".into());
        }
        Ok(())
    }
}

impl Shared {
    /// Local admission: generation, live alias, trust, argument shape, schema
    /// and optional stale-TTL revalidation. Never sends `tools/call`.
    fn admit(self: &Arc<Self>, request: &Invoke<'_>) -> Result<Admitted, String> {
        let arguments: Value = request.arguments.clone();
        if !arguments.is_object() {
            return Err("Tool arguments must be a JSON object".into());
        }
        let serialized = serde_json::to_string(&arguments)
            .map_err(|_| "Tool arguments are not valid JSON".to_owned())?;
        if serialized.len() > MAX_ARGUMENTS_BYTES {
            return Err("Tool arguments exceed the 64 KiB limit".into());
        }
        if depth_exceeds(&arguments, MAX_ARGUMENTS_DEPTH) {
            return Err("Tool arguments are nested too deeply".into());
        }
        let (live, tool, server, generation) = {
            let inner = self.lock();
            if inner.shutdown {
                return Err("MCP manager is shut down".into());
            }
            if request.generation != inner.generation {
                return Err("MCP tool catalog changed; call denied".into());
            }
            let descriptor = inner
                .catalog
                .as_ref()
                .and_then(|catalog| {
                    catalog
                        .tools
                        .iter()
                        .find(|tool| tool.alias == request.alias)
                })
                .cloned()
                .ok_or_else(|| unknown_alias(request.alias))?;
            let server = inner
                .observed
                .get(&descriptor.server)
                .cloned()
                .ok_or_else(|| "MCP server is no longer configured".to_owned())?;
            let runtime = inner
                .runtime
                .get(&descriptor.server)
                .ok_or_else(|| "MCP server is no longer configured".to_owned())?;
            if runtime.trusted.as_ref() != Some(&server) {
                return Err("MCP server is not trusted".into());
            }
            if !matches!(runtime.state, RuntimeState::Ready { .. }) {
                return Err("MCP server is not ready".into());
            }
            let live = runtime
                .live
                .clone()
                .ok_or_else(|| "MCP server is not connected".to_owned())?;
            let tool = live
                .catalog
                .get(&descriptor.tool)
                .cloned()
                .ok_or_else(|| unknown_alias(request.alias))?;
            (live, tool, server, inner.generation)
        };
        // Re-check the grant epoch off the lock; logout or re-login must never
        // admit a call against a stale credential.
        if let Err(message) = self.live_epoch_ok(&live) {
            self.invalidate_credentials(&live, RuntimeState::Untrusted);
            return Err(message);
        }
        protocol::validate_arguments(&tool.input_schema, &arguments).map_err(|why| {
            format!(
                "Invalid arguments: {}",
                sanitize_line(&why, MAX_REASON_CHARS)
            )
        })?;
        self.revalidate_if_stale(&live, &tool, &server)?;
        if let Err(message) = self.live_epoch_ok(&live) {
            self.invalidate_credentials(&live, RuntimeState::Untrusted);
            return Err(message);
        }
        let key = {
            let mut inner = self.lock();
            if inner.shutdown {
                return Err("MCP manager is shut down".into());
            }
            if !inner.owns_call(&live, generation)
                || inner.observed.get(&live.name) != Some(&server)
            {
                return Err("MCP server changed; call denied".into());
            }
            inner.next_call_key += 1;
            inner.next_call_key
        };
        Ok(Admitted {
            key,
            live,
            tool,
            arguments,
            generation,
            server,
        })
    }
}

fn unknown_alias(alias: &str) -> String {
    format!("Unknown MCP tool: {}", sanitize_line(alias, 64))
}

impl Shared {
    /// Zero or expired TTL: revalidate the selected tool against fresh
    /// discovery before dispatch; a changed descriptor is rejected.
    fn revalidate_if_stale(
        self: &Arc<Self>,
        live: &Arc<Live>,
        tool: &ToolDef,
        server: &Server,
    ) -> Result<(), String> {
        let stale = live.catalog.ttl_ms == 0
            || live.discovered.elapsed() >= Duration::from_millis(live.catalog.ttl_ms);
        if !stale {
            return Ok(());
        }
        // Revalidation is discovery: bound it by the shorter of the startup and
        // call deadlines so a stale catalog cannot stall dispatch for a full
        // call timeout.
        let budget = server.startup_timeout_ms.min(server.call_timeout_ms);
        let deadline = Instant::now() + Duration::from_millis(budget);
        let filter = ToolFilter::from_allow_tools(server.allow_tools.as_deref());
        let runtime = self.tokio()?;
        match runtime.block_on(live.session.revalidate_tool(tool, &filter, deadline)) {
            Ok(_) => Ok(()),
            Err(McpError::Stale(why)) => {
                self.fail_server(live, "tool definition changed; connect again");
                Err(format!(
                    "Tool definition changed since discovery: {}",
                    sanitize_line(&why, MAX_REASON_CHARS)
                ))
            }
            Err(McpError::AuthRequired) => {
                self.fail_server(
                    live,
                    "authentication failed; update the credential and connect again",
                );
                Err("Could not revalidate the tool: authentication required".into())
            }
            Err(error) => Err(format!("Could not revalidate the tool: {}", reason(&error))),
        }
    }

    /// Mark a server failed and revoke everything bound to its session: live
    /// aliases, connection and the generation. No automatic retry on reconcile
    /// unless configuration or credential epoch changes, and never a
    /// replacement session by name.
    fn fail_server(self: &Arc<Self>, live: &Arc<Live>, why: &str) {
        let mut inner = self.lock();
        if inner.shutdown {
            return;
        }
        let Some(runtime) = inner.runtime.get_mut(&live.name) else {
            return;
        };
        if !runtime
            .live
            .as_ref()
            .is_some_and(|current| Arc::ptr_eq(current, live))
        {
            // A different session is current: this failure is not ours.
            return;
        }
        runtime.trusted = None;
        runtime.failed_epoch = Some(live.credential_epoch);
        runtime.discovery_token += 1;
        runtime.state = RuntimeState::Failed {
            reason: why.to_owned(),
        };
        let closing = runtime.live.take().map(|current| current.session.clone());
        inner.generation += 1;
        publish(&mut inner);
        inner.revision += 1;
        drop(inner);
        self.wake.notify_all();
        if let Some(session) = closing {
            self.close_session(session);
        }
    }
}

impl Shared {
    /// Send exactly one `tools/call`. Cancellation, shutdown, revocation and a
    /// newer generation end the wait promptly; an interrupted send is ambiguous
    /// and never retried. A credential change retires the session instead of
    /// replaying the call.
    fn dispatch(self: &Arc<Self>, admitted: &Admitted, cancel: &AtomicBool) -> Outcome {
        let live = admitted.live.clone();
        let tool = admitted.tool.clone();
        let arguments = admitted.arguments.clone();
        let generation = admitted.generation;
        let key = admitted.key;
        let deadline = Instant::now() + Duration::from_millis(live.config.call_timeout_ms);
        let runtime = match self.tokio() {
            Ok(runtime) => runtime,
            Err(reason) => return deny(reason),
        };
        let credential_interval =
            if has_stored_stdio(&admitted.server) && !has_http_auth(&admitted.server) {
                POLL_STORED
            } else {
                POLL_CONFIG
            };
        let shared = self.clone();
        let calling = live.clone();
        let exchange = runtime.block_on(async move {
            let call = calling
                .session
                .call_tool_keyed(key, &tool, &arguments, deadline);
            tokio::pin!(call);
            let mut observed_at = Instant::now();
            let mut credential_at = Instant::now();
            loop {
                tokio::select! {
                    biased;
                    result = &mut call => return Some(result),
                    _ = tokio::time::sleep(POLL) => {
                        if cancel.load(Ordering::SeqCst) || shared.is_shutdown() {
                            let _ = calling.session.cancel_keyed(key).await;
                            return None;
                        }
                        if observed_at.elapsed() >= POLL_CONFIG {
                            observed_at = Instant::now();
                            shared.reconcile_config();
                        }
                        if credential_at.elapsed() >= credential_interval {
                            credential_at = Instant::now();
                            if shared.live_epoch_ok(&calling).is_err() {
                                let _ = calling.session.cancel_keyed(key).await;
                                return None;
                            }
                        }
                        if !shared.still_current(&calling, generation) {
                            let _ = calling.session.cancel_keyed(key).await;
                            return None;
                        }
                    }
                }
            }
        });
        // The biased select may return a response that became ready in the same
        // poll as a cancellation, and a session may be revoked while a payload
        // is already in flight, so acceptance is re-checked here.
        if cancel.load(Ordering::SeqCst) {
            // A cancelled send leaves the session in an unknown state: retire it
            // (never a replacement session) and report the unknown outcome.
            self.fail_server(&live, "call cancelled before a result was accepted");
            return Outcome::Ambiguous {
                message: "MCP tool call was cancelled; the remote outcome is unknown".into(),
            };
        }
        if !self.still_current(&live, generation) {
            // Revoked, replaced, shut down or superseded while in flight:
            // discard the late payload and never fail a replacement session.
            return Outcome::Ambiguous {
                message: "MCP tool call finished after its server was revoked or replaced; the result was discarded".into(),
            };
        }
        if self.live_epoch_ok(&live).is_err() {
            self.invalidate_credentials(&live, RuntimeState::Untrusted);
            return Outcome::Ambiguous {
                message: "MCP credentials changed during the call; the remote outcome is unknown"
                    .into(),
            };
        }
        let mut credential_failure = false;
        let (outcome, mut fatal) = match exchange {
            None => (
                Outcome::Ambiguous {
                    message: "MCP tool call was interrupted after dispatch; the remote outcome is unknown".into(),
                },
                Some("call interrupted or connection lost"),
            ),
            Some(Ok(result)) => (
                Outcome::Completed {
                    text: result.render_text(),
                    is_error: result.is_error,
                },
                None,
            ),
            Some(Err(error)) => {
                credential_failure = matches!(error, McpError::Credential(_));
                classify_call_error(&error)
            }
        };
        if credential_failure && uses_credential_store(&admitted.server) {
            fatal = Some("credential unavailable; connect again");
        }
        let list_changed = live
            .session
            .drain_notifications()
            .iter()
            .any(|notification| notification.method == "notifications/tools/list_changed");
        if let Some(why) = fatal {
            self.fail_server(&live, why);
        } else if list_changed {
            self.refresh_server(&live.name);
        }
        outcome
    }

    /// True when this exact session is still the ready, trusted session for the
    /// frozen generation and the manager is running.
    fn still_current(&self, live: &Arc<Live>, generation: u64) -> bool {
        self.lock().owns_call(live, generation)
    }
}

/// Translate one protocol error into the provider-visible outcome and an
/// optional session-fatal reason.
fn classify_call_error(error: &McpError) -> (Outcome, Option<&'static str>) {
    let safe = || sanitize_line(&error.detail(), MAX_REASON_CHARS);
    match error {
        McpError::InvalidArguments(why) => (
            deny(format!(
                "Invalid arguments: {}",
                sanitize_line(why, MAX_REASON_CHARS)
            )),
            None,
        ),
        McpError::Stale(why) => (
            deny(format!(
                "Tool definition changed since discovery: {}",
                sanitize_line(why, MAX_REASON_CHARS)
            )),
            Some("tool definition changed; connect again"),
        ),
        McpError::Denied(why) => (deny(sanitize_line(why, MAX_REASON_CHARS)), None),
        McpError::Cancelled => (deny("MCP tool call cancelled before dispatch"), None),
        McpError::Config(_)
        | McpError::Credential(_)
        | McpError::Refused(_)
        | McpError::Unavailable(_)
        | McpError::LegacyEligible(_) => {
            (deny(format!("{}: {}", error.kind_label(), safe())), None)
        }
        McpError::Transport(_) | McpError::Tls(_) => (
            deny(format!("{}: {}", error.kind_label(), safe())),
            Some("connection failed"),
        ),
        McpError::Timeout => (
            Outcome::Ambiguous {
                message: "MCP tool call timed out; the remote outcome is unknown".into(),
            },
            Some("call timed out"),
        ),
        McpError::UnknownOutcome(_) => (
            Outcome::Ambiguous { message: safe() },
            Some("connection lost during a tool call"),
        ),
        McpError::AuthRequired | McpError::InsufficientPermission => (
            Outcome::Completed {
                text: error.kind_label().to_owned(),
                is_error: true,
            },
            Some("authentication failed; update the credential and connect again"),
        ),
        McpError::Rpc(_) | McpError::Budget(_) | McpError::UnsupportedInteraction(_) => (
            Outcome::Completed {
                text: safe(),
                is_error: true,
            },
            None,
        ),
        McpError::ProtocolViolation(_)
        | McpError::InvalidResult(_)
        | McpError::UnsupportedVersion(_) => (
            Outcome::Completed {
                text: safe(),
                is_error: true,
            },
            Some("protocol failure during a tool call"),
        ),
    }
}

impl Shared {
    /// Invalidate on `notifications/tools/list_changed` and rediscover under
    /// the same trust. Every frozen alias retires with a new generation.
    fn refresh_server(self: &Arc<Self>, name: &str) {
        let mut inner = self.lock();
        if inner.shutdown {
            return;
        }
        let (server, previous, token) = {
            let Some(server) = inner.observed.get(name).cloned() else {
                return;
            };
            let Some(runtime) = inner.runtime.get_mut(name) else {
                return;
            };
            if runtime.trusted.as_ref() != Some(&server) {
                return;
            }
            runtime.failed_epoch = None;
            runtime.discovery_token += 1;
            runtime.state = RuntimeState::Discovering;
            let previous = runtime.live.take().map(|live| live.session.clone());
            (server, previous, runtime.discovery_token)
        };
        inner.generation += 1;
        publish(&mut inner);
        inner.busy += 1;
        inner.revision += 1;
        drop(inner);
        self.wake.notify_all();
        if let Some(session) = previous {
            self.close_session(session);
        }
        let shared = self.clone();
        let name = name.to_owned();
        std::thread::spawn(move || discovery_worker(shared, name, server, token));
    }
}

/// Plan for one explicit discovery probe (`nexi mcp test NAME`). Holds the
/// sanitized destination only; nothing starts until [`run_probe`].
pub(crate) struct ProbePlan {
    pub(crate) destination: String,
    name: String,
    server: Server,
    lookup: Lookup,
    store: Store,
}

/// One bounded, sanitized exclusion diagnostic from a probe.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ProbeExclusion {
    pub name: String,
    pub reason: String,
}

/// Outcome of one explicit discovery probe.
pub(crate) struct ProbeReport {
    pub(crate) tools: Vec<String>,
    /// Tools the server advertised that were excluded, sanitized and bounded.
    pub(crate) exclusions: Vec<ProbeExclusion>,
}

/// Build the plan for `nexi mcp test NAME` from the default configuration.
pub(crate) fn probe_plan(name: &str) -> Result<ProbePlan, String> {
    let path = store::default_path().map_err(|error| error.to_string())?;
    let store = Store::new(path);
    let snapshot = store.load().map_err(|error| error.to_string())?;
    let server = snapshot
        .get(name)
        .cloned()
        .ok_or_else(|| format!("MCP server {name} is not configured"))?;
    let lookup: Lookup = Arc::new(|key| std::env::var(key).ok());
    let destination = probe_destination(&server)?;
    Ok(ProbePlan {
        destination,
        name: name.to_owned(),
        server,
        lookup,
        store,
    })
}

/// Run one explicit probe: connect, enumerate tools, close. Never a tool call
/// and never trust; the probe authorizes nothing beyond itself.
pub(crate) fn run_probe(plan: &ProbePlan) -> Result<ProbeReport, String> {
    // Recheck the reviewed entry under the cooperating configuration lock.
    match plan
        .store
        .inspect_locked(|snapshot| snapshot.get(&plan.name) == Some(&plan.server))
    {
        Ok(true) => {}
        Ok(false) => {
            return Err(format!(
                "MCP server {} changed since review; review it again",
                plan.name
            ));
        }
        Err(error) => return Err(error.to_string()),
    }
    let shared = Shared::new(None, plan.lookup.clone());
    probe_with(&shared, &plan.name, &plan.server)
}

/// Shared probe body used by `nexi mcp test` and the manager tests.
fn probe_with(shared: &Arc<Shared>, name: &str, server: &Server) -> Result<ProbeReport, String> {
    let opened = open_session(shared, name, server, None)?;
    let report = ProbeReport {
        tools: opened
            .catalog
            .tools
            .iter()
            .map(|tool| tool.name.clone())
            .collect(),
        exclusions: probe_exclusions(&opened.catalog),
    };
    if let Ok(runtime) = shared.tokio() {
        runtime.block_on(opened.session.close());
    }
    Ok(report)
}

/// Bounded, sanitized exclusion diagnostics. The protocol scrubs and caps the
/// reason, but an excluded tool's name is the raw peer string, so both fields
/// are sanitized and capped here and one odd entry never fails the probe.
fn probe_exclusions(catalog: &ToolCatalog) -> Vec<ProbeExclusion> {
    catalog
        .excluded
        .iter()
        .take(MAX_PROBE_EXCLUSIONS)
        .map(|excluded| {
            let name = sanitize_line(&excluded.name, MAX_EXCLUSION_NAME_CHARS);
            let reason = sanitize_line(&excluded.reason, MAX_REASON_CHARS);
            ProbeExclusion {
                name: if name.is_empty() { "?".into() } else { name },
                reason: if reason.is_empty() {
                    "excluded".into()
                } else {
                    reason
                },
            }
        })
        .collect()
}

/// Sanitized destination of `server` without resolving credentials or starting
/// anything.
fn probe_destination(server: &Server) -> Result<String, String> {
    if let Some(stdio) = server.stdio() {
        return crate::mcp::stdio::destination(&stdio_config(stdio))
            .map_err(|error| reason(&error));
    }
    let Some(http) = server.http() else {
        return Err("Server has no usable transport".into());
    };
    crate::mcp::http::destination_http(http).map_err(|error| reason(&error))
}

/// stdio launch configuration from one reviewed entry.
fn stdio_config(stdio: &crate::mcp::store::Stdio) -> crate::mcp::stdio::StdioConfig {
    crate::mcp::stdio::StdioConfig {
        command: stdio.command.clone(),
        args: stdio.args.clone(),
        env: stdio.env.clone(),
        cwd: stdio.cwd.clone(),
    }
}

/// Deterministic manager stand-in used by the runtime integration tests.
#[cfg(test)]
#[derive(Clone)]
pub(crate) struct SeenInvoke {
    pub generation: u64,
    pub request: u64,
    pub call_id: String,
    pub alias: String,
}

#[cfg(test)]
struct Stub {
    catalog: Option<Catalog>,
    outcome: Outcome,
    invoked: Arc<Mutex<Vec<SeenInvoke>>>,
    shutdown: Arc<AtomicBool>,
}

#[cfg(test)]
pub(crate) fn stub(
    catalog: Option<Catalog>,
    outcome: Outcome,
    invoked: Arc<Mutex<Vec<SeenInvoke>>>,
    shutdown: Arc<AtomicBool>,
) -> Handle {
    Handle(Arc::new(Shared {
        store: None,
        lookup: Arc::new(|_| None),
        auth: Arc::new(SharedAuth),
        auto_connect: AtomicBool::new(false),
        state: Mutex::new(Inner::default()),
        wake: Condvar::new(),
        observe: Mutex::new(()),
        runtime: std::sync::OnceLock::new(),
        stub: Some(Stub {
            catalog,
            outcome,
            invoked,
            shutdown,
        }),
        fake: None,
    }))
}

/// True when JSON nesting exceeds `limit` levels (iterative, bounded memory).
fn depth_exceeds(value: &Value, limit: usize) -> bool {
    let mut stack: Vec<(&Value, usize)> = vec![(value, 1)];
    while let Some((current, depth)) = stack.pop() {
        match current {
            Value::Array(items) => {
                if depth > limit {
                    return true;
                }
                stack.extend(items.iter().map(|item| (item, depth + 1)));
            }
            Value::Object(map) => {
                if depth > limit {
                    return true;
                }
                stack.extend(map.values().map(|item| (item, depth + 1)));
            }
            _ => {}
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mcp::private_temp as tempfile;
    use crate::mcp::protocol::{
        BoxFuture, ProtocolMode, RpcNotification, RpcPayload, RpcResponse, TransportKind,
        WireNotification, WireRequest,
    };

    const TOOL: &str = "search";

    /// Scripted in-process MCP peer: answers discovery, listing and calls.
    struct Peer {
        calls: Mutex<Vec<String>>,
        cancelled: Mutex<Vec<u64>>,
        delay: Mutex<Duration>,
        notifications: Mutex<Vec<RpcNotification>>,
        /// Extra raw tool entries advertised by `tools/list`.
        extra: Mutex<Vec<Value>>,
        /// When set, `tools/call` answers HTTP 401 (authentication required).
        auth_required: Mutex<bool>,
    }

    impl Peer {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                calls: Mutex::new(Vec::new()),
                cancelled: Mutex::new(Vec::new()),
                delay: Mutex::new(Duration::from_millis(0)),
                notifications: Mutex::new(Vec::new()),
                extra: Mutex::new(Vec::new()),
                auth_required: Mutex::new(false),
            })
        }

        fn require_auth(&self) {
            *self.auth_required.lock().unwrap_or_else(|p| p.into_inner()) = true;
        }

        fn called(&self, method: &str) -> usize {
            self.calls
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .iter()
                .filter(|name| name.as_str() == method)
                .count()
        }

        fn advertise(&self, extra: Vec<Value>) {
            *self.extra.lock().unwrap_or_else(|p| p.into_inner()) = extra;
        }
    }

    impl Transport for Peer {
        fn kind(&self) -> TransportKind {
            TransportKind::Stdio
        }

        fn request(&self, request: WireRequest) -> BoxFuture<'_, Result<RpcResponse, McpError>> {
            Box::pin(async move {
                self.calls
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .push(request.method.clone());
                let id = request.id;
                let payload = match request.method.as_str() {
                    "server/discover" => RpcPayload::Result(serde_json::json!({
                        "supportedVersions": [protocol::MODERN_VERSION],
                        "capabilities": {"tools": {}},
                        "ttlMs": 600000,
                        "cacheScope": "private"
                    })),
                    "tools/list" => {
                        let mut tools = vec![serde_json::json!({
                            "name": TOOL,
                            "description": "Search the docs",
                            "inputSchema": {
                                "type": "object",
                                "properties": {"q": {"type": "string"}},
                                "required": ["q"],
                                "additionalProperties": false
                            }
                        })];
                        tools.extend(
                            self.extra
                                .lock()
                                .unwrap_or_else(|p| p.into_inner())
                                .iter()
                                .cloned(),
                        );
                        RpcPayload::Result(serde_json::json!({
                            "tools": tools,
                            "ttlMs": 600000
                        }))
                    }
                    "tools/call" => {
                        if *self.auth_required.lock().unwrap_or_else(|p| p.into_inner()) {
                            return Err(McpError::AuthRequired);
                        }
                        let delay = *self.delay.lock().unwrap_or_else(|p| p.into_inner());
                        if !delay.is_zero() {
                            tokio::time::sleep(delay).await;
                        }
                        RpcPayload::Result(serde_json::json!({
                            "content": [{"type": "text", "text": "peer result"}],
                            "isError": false
                        }))
                    }
                    other => {
                        return Err(McpError::ProtocolViolation(format!(
                            "unexpected method {other}"
                        )));
                    }
                };
                Ok(RpcResponse { id, payload })
            })
        }

        fn notify(&self, _notification: WireNotification) -> BoxFuture<'_, Result<(), McpError>> {
            Box::pin(async { Ok(()) })
        }

        fn cancel(
            &self,
            id: u64,
            _mode: ProtocolMode,
            _reason: Option<String>,
        ) -> BoxFuture<'_, Result<(), McpError>> {
            Box::pin(async move {
                self.cancelled
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .push(id);
                Ok(())
            })
        }

        fn close(&self) -> BoxFuture<'_, Result<(), McpError>> {
            Box::pin(async { Ok(()) })
        }

        fn drain_notifications(&self) -> Vec<RpcNotification> {
            std::mem::take(&mut *self.notifications.lock().unwrap_or_else(|p| p.into_inner()))
        }
    }

    fn config_path(dir: &tempfile::TempDir) -> std::path::PathBuf {
        dir.path().join("nexi-agent").join("mcp.toml")
    }

    fn lookup(pairs: &[(&str, &str)]) -> Lookup {
        let pairs: Vec<(String, String)> = pairs
            .iter()
            .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
            .collect();
        Arc::new(move |key| {
            pairs
                .iter()
                .find(|(name, _)| name == key)
                .map(|(_, value)| value.clone())
        })
    }

    #[cfg(windows)]
    fn true_program() -> String {
        // The fake transport reviews a real executable but never launches it.
        std::env::current_exe()
            .unwrap()
            .to_str()
            .unwrap()
            .to_owned()
    }

    #[cfg(unix)]
    fn true_program() -> &'static str {
        if std::path::Path::new("/bin/true").is_file() {
            "/bin/true"
        } else {
            "/usr/bin/true"
        }
    }

    fn stdio_server() -> Server {
        Server::new_stdio(true_program(), Vec::new(), BTreeMap::new(), true)
    }

    fn manager(path: &std::path::Path, peer: &Arc<Peer>, env: Lookup) -> Handle {
        let peer = peer.clone();
        let fake: FakeFactory = Arc::new(move |_name, _server| {
            let transport: Arc<dyn Transport> = peer.clone();
            Ok(transport)
        });
        Handle::with_fake(path.to_path_buf(), env, fake)
    }

    fn manager_with_auth(
        path: &std::path::Path,
        peer: &Arc<Peer>,
        env: Lookup,
        auth: Arc<dyn AuthOps>,
    ) -> Handle {
        let peer = peer.clone();
        let fake: FakeFactory = Arc::new(move |_name, _server| {
            let transport: Arc<dyn Transport> = peer.clone();
            Ok(transport)
        });
        Handle::with_fake_auth(path.to_path_buf(), env, fake, auth)
    }

    fn has_no_tools(handle: &Handle) -> bool {
        handle
            .catalog()
            .is_none_or(|catalog| catalog.tools.is_empty())
    }

    fn wait_ready(handle: &Handle, name: &str) -> Catalog {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if matches!(handle.state(name), RuntimeState::Ready { .. })
                && let Some(catalog) = handle.catalog()
            {
                return catalog;
            }
            assert!(
                Instant::now() < deadline,
                "catalog never became ready: {:?}",
                handle.state(name)
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn start_call(
        handle: &Handle,
        catalog: &Catalog,
        arguments: Value,
    ) -> (std::thread::JoinHandle<Outcome>, Arc<AtomicBool>) {
        let alias = catalog.tools[0].alias.clone();
        let generation = catalog.generation;
        let handle = handle.clone();
        let cancel = Arc::new(AtomicBool::new(false));
        let stop = cancel.clone();
        let join = std::thread::spawn(move || {
            handle.invoke(
                Invoke {
                    generation,
                    request: 1,
                    call_id: "call-1",
                    alias: &alias,
                    arguments: &arguments,
                },
                &stop,
            )
        });
        (join, cancel)
    }

    #[test]
    fn start_observes_config_without_trust_or_launch() {
        let dir = tempfile::tempdir().unwrap();
        let path = config_path(&dir);
        let store = Store::new(path.clone());
        store
            .add(
                "local",
                Server::new_stdio(true_program(), Vec::new(), BTreeMap::new(), false),
            )
            .unwrap();
        let http = crate::mcp::store::Http::new(
            "https://docs.example.org/mcp",
            crate::mcp::store::Auth::new_bearer_env("DOCS_TOKEN").unwrap(),
        )
        .unwrap();
        store
            .add(
                "docs",
                Server::new_http(
                    http.url.clone(),
                    http.endpoint.clone(),
                    http.auth.clone(),
                    true,
                ),
            )
            .unwrap();
        let peer = Peer::new();
        let handle = manager(&path, &peer, lookup(&[]));
        assert!(has_no_tools(&handle));
        assert!(handle.catalog().is_some_and(|cat| cat.has_enabled_servers));
        assert!(!handle.busy());
        assert_eq!(handle.state("local"), RuntimeState::Disabled);
        assert_eq!(
            handle.state("docs"),
            RuntimeState::MissingCredential {
                source: "DOCS_TOKEN".into()
            }
        );
        assert_eq!(handle.state("absent"), RuntimeState::Untrusted);
        assert!(
            peer.calls.lock().unwrap().is_empty(),
            "start launches nothing"
        );
        // A missing credential blocks only its own server.
        assert!(handle.connect("docs").unwrap_err().contains("DOCS_TOKEN"));
        assert!(handle.test("docs").unwrap_err().contains("DOCS_TOKEN"));
        assert!(handle.connect("local").unwrap_err().contains("disabled"));
    }

    #[test]
    fn connect_binds_trust_to_the_reviewed_entry() {
        let dir = tempfile::tempdir().unwrap();
        let path = config_path(&dir);
        let server = stdio_server();
        Store::new(path.clone())
            .add("docs", server.clone())
            .unwrap();
        let peer = Peer::new();
        let handle = manager(&path, &peer, lookup(&[]));
        assert_eq!(handle.state("docs"), RuntimeState::Untrusted);

        // A different reviewed value is rejected and starts nothing.
        let mut other = server.clone();
        other.call_timeout_ms = 1_000;
        let error = handle.connect_reviewed("docs", &other).unwrap_err();
        assert!(error.contains("changed since review"), "{error}");
        assert_eq!(handle.state("docs"), RuntimeState::Untrusted);
        assert!(has_no_tools(&handle));
        assert_eq!(peer.called("server/discover"), 0);
        assert!(
            handle
                .connect("absent")
                .unwrap_err()
                .contains("not configured")
        );

        handle.connect_reviewed("docs", &server).unwrap();
        let catalog = wait_ready(&handle, "docs");
        assert_eq!(catalog.tools.len(), 1);
        let tool = &catalog.tools[0];
        assert_eq!(tool.alias, protocol::readable_alias("docs", TOOL, false));
        assert_eq!(tool.alias, "mcp__docs__search");
        assert_eq!(tool.server, "docs");
        assert_eq!(tool.tool, TOOL);
        assert!(
            tool.description
                .contains("MCP server \"docs\" tool \"search\""),
            "{}",
            tool.description
        );
        assert_eq!(tool.schema["type"], "object");
        assert_eq!(handle.state("docs"), RuntimeState::Ready { tools: 1 });
        assert_eq!(peer.called("server/discover"), 1);
        assert_eq!(peer.called("tools/call"), 0);
        // Connecting again while ready is a no-op.
        handle.connect("docs").unwrap();
        assert_eq!(peer.called("server/discover"), 1);
    }

    #[test]
    fn a_config_change_revokes_trust_aliases_and_generation() {
        let dir = tempfile::tempdir().unwrap();
        let path = config_path(&dir);
        let store = Store::new(path.clone());
        store.add("docs", stdio_server()).unwrap();
        let peer = Peer::new();
        let handle = manager(&path, &peer, lookup(&[]));
        handle.connect("docs").unwrap();
        let first = wait_ready(&handle, "docs");
        let alias = first.tools[0].alias.clone();

        // Disabling is observed on reconcile and retires the catalog.
        store.set_enabled("docs", false).unwrap();
        handle.reconcile();
        assert!(handle.catalog().is_none());
        assert_eq!(handle.state("docs"), RuntimeState::Disabled);
        let stale = handle.invoke(
            Invoke {
                generation: first.generation,
                request: 1,
                call_id: "c1",
                alias: &alias,
                arguments: &serde_json::json!({"q": "rust"}),
            },
            &AtomicBool::new(false),
        );
        assert!(matches!(stale, Outcome::Denied { .. }), "{stale:?}");
        assert_eq!(peer.called("tools/call"), 0);

        // Re-enabling starts idle when auto-connect is disabled and yields a newer generation.
        store.set_enabled("docs", true).unwrap();
        handle.reconcile();
        assert_eq!(handle.state("docs"), RuntimeState::Untrusted);
        assert!(has_no_tools(&handle));
        handle.connect("docs").unwrap();
        let second = wait_ready(&handle, "docs");
        assert!(second.generation > first.generation);
        assert_eq!(second.tools[0].alias, alias);
    }

    #[test]
    fn an_unreadable_config_revokes_everything() {
        let dir = tempfile::tempdir().unwrap();
        let path = config_path(&dir);
        Store::new(path.clone())
            .add("docs", stdio_server())
            .unwrap();
        let peer = Peer::new();
        let handle = manager(&path, &peer, lookup(&[]));
        handle.connect("docs").unwrap();
        let catalog = wait_ready(&handle, "docs");

        std::fs::write(&path, b"version = 99\n[servers.bad\n").unwrap();
        handle.reconcile();
        assert!(handle.catalog().is_none());
        assert_eq!(handle.state("docs"), RuntimeState::Untrusted);
        let denied = handle.invoke(
            Invoke {
                generation: catalog.generation,
                request: 1,
                call_id: "c1",
                alias: &catalog.tools[0].alias,
                arguments: &serde_json::json!({"q": "rust"}),
            },
            &AtomicBool::new(false),
        );
        assert!(matches!(denied, Outcome::Denied { .. }), "{denied:?}");
        assert_eq!(peer.called("tools/call"), 0);
    }

    #[test]
    fn invoke_auto_accepts_and_sends_once() {
        let dir = tempfile::tempdir().unwrap();
        let path = config_path(&dir);
        Store::new(path.clone())
            .add("docs", stdio_server())
            .unwrap();
        let peer = Peer::new();
        let handle = manager(&path, &peer, lookup(&[]));
        handle.connect("docs").unwrap();
        let catalog = wait_ready(&handle, "docs");

        let outcome = handle.invoke(
            Invoke {
                generation: catalog.generation,
                request: 1,
                call_id: "call-1",
                alias: &catalog.tools[0].alias,
                arguments: &serde_json::json!({"q": "rust"}),
            },
            &AtomicBool::new(false),
        );
        assert_eq!(
            outcome,
            Outcome::Completed {
                text: "peer result".into(),
                is_error: false
            }
        );
        assert_eq!(peer.called("tools/call"), 1);
    }

    #[test]
    fn unknown_aliases_bad_arguments_and_denials_never_send() {
        let dir = tempfile::tempdir().unwrap();
        let path = config_path(&dir);
        Store::new(path.clone())
            .add("docs", stdio_server())
            .unwrap();
        let peer = Peer::new();
        let handle = manager(&path, &peer, lookup(&[]));
        handle.connect("docs").unwrap();
        let catalog = wait_ready(&handle, "docs");
        let alias = catalog.tools[0].alias.clone();
        let arguments = serde_json::json!({"q": "rust"});
        let call = |name: &str, generation: u64, args: &Value| {
            handle.invoke(
                Invoke {
                    generation,
                    request: 1,
                    call_id: "c1",
                    alias: name,
                    arguments: args,
                },
                &AtomicBool::new(false),
            )
        };
        // Guessed names, built-in names and malformed aliases are rejected.
        for name in [
            "mcp__docs__000000000000000000000000".to_owned(),
            "mcp__docs__missing".to_owned(),
            "read".to_owned(),
            TOOL.to_owned(),
        ] {
            let outcome = call(&name, catalog.generation, &arguments);
            assert!(matches!(outcome, Outcome::Denied { .. }), "{name}");
        }
        // Stale generation and invalid arguments are local denials.
        assert!(matches!(
            call(&alias, catalog.generation - 1, &arguments),
            Outcome::Denied { .. }
        ));
        assert!(matches!(
            call(&alias, catalog.generation, &serde_json::json!({"q": 7})),
            Outcome::Denied { .. }
        ));
        assert!(matches!(
            call(&alias, catalog.generation, &serde_json::json!([])),
            Outcome::Denied { .. }
        ));
        assert_eq!(peer.called("tools/call"), 0);

        // A pre-set cancel flag denies before dispatch.
        let cancelled = handle.invoke(
            Invoke {
                generation: catalog.generation,
                request: 1,
                call_id: "c2",
                alias: &alias,
                arguments: &arguments,
            },
            &AtomicBool::new(true),
        );
        assert!(matches!(cancelled, Outcome::Denied { .. }));
        assert_eq!(peer.called("tools/call"), 0);
    }

    #[test]
    fn a_call_interrupted_after_dispatch_is_ambiguous_and_not_retried() {
        let dir = tempfile::tempdir().unwrap();
        let path = config_path(&dir);
        Store::new(path.clone())
            .add("docs", stdio_server())
            .unwrap();
        let peer = Peer::new();
        let handle = manager(&path, &peer, lookup(&[]));
        handle.connect("docs").unwrap();
        let catalog = wait_ready(&handle, "docs");
        *peer.delay.lock().unwrap() = Duration::from_millis(600);
        let (join, cancel) = start_call(&handle, &catalog, serde_json::json!({"q": "rust"}));
        let deadline = Instant::now() + Duration::from_secs(5);
        while peer.called("tools/call") == 0 {
            assert!(Instant::now() < deadline, "call never dispatched");
            std::thread::sleep(Duration::from_millis(5));
        }
        cancel.store(true, Ordering::SeqCst);
        let outcome = join.join().unwrap();
        assert!(matches!(outcome, Outcome::Ambiguous { .. }), "{outcome:?}");
        assert_eq!(peer.called("tools/call"), 1, "no automatic retry");
        // The interrupted session is retired and its aliases withdrawn.
        assert!(has_no_tools(&handle));
        assert!(!matches!(handle.state("docs"), RuntimeState::Ready { .. }));
    }

    #[test]
    fn test_probes_without_trust_or_a_tool_call() {
        let dir = tempfile::tempdir().unwrap();
        let path = config_path(&dir);
        Store::new(path.clone())
            .add("docs", stdio_server())
            .unwrap();
        let peer = Peer::new();
        let handle = manager(&path, &peer, lookup(&[]));
        handle.test("docs").unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while handle.last_test("docs").is_none() {
            assert!(Instant::now() < deadline, "probe never finished");
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(handle.last_test("docs"), Some(Ok(1)));
        assert_eq!(handle.state("docs"), RuntimeState::Untrusted);
        assert!(has_no_tools(&handle));
        assert_eq!(peer.called("server/discover"), 1);
        assert_eq!(peer.called("tools/list"), 1);
        assert_eq!(peer.called("tools/call"), 0);
        // A reviewed probe rejects a changed entry before connecting.
        let mut other = stdio_server();
        other.call_timeout_ms = 500;
        let error = handle.test_reviewed("docs", &other).unwrap_err();
        assert!(error.contains("changed since review"), "{error}");
    }

    #[test]
    fn shutdown_is_idempotent_and_denies_later_calls() {
        let dir = tempfile::tempdir().unwrap();
        let path = config_path(&dir);
        Store::new(path.clone())
            .add("docs", stdio_server())
            .unwrap();
        let peer = Peer::new();
        let handle = manager(&path, &peer, lookup(&[]));
        handle.connect("docs").unwrap();
        let catalog = wait_ready(&handle, "docs");
        handle.shutdown();
        handle.shutdown();
        assert!(handle.catalog().is_none());
        assert_eq!(handle.state("docs"), RuntimeState::Untrusted);
        let denied = handle.invoke(
            Invoke {
                generation: catalog.generation,
                request: 1,
                call_id: "c1",
                alias: &catalog.tools[0].alias,
                arguments: &serde_json::json!({"q": "rust"}),
            },
            &AtomicBool::new(false),
        );
        assert!(matches!(denied, Outcome::Denied { .. }));
        assert_eq!(peer.called("tools/call"), 0);
    }

    fn mutable_lookup(pairs: &[(&str, &str)]) -> (Lookup, Arc<Mutex<BTreeMap<String, String>>>) {
        let vars: Arc<Mutex<BTreeMap<String, String>>> = Arc::new(Mutex::new(
            pairs
                .iter()
                .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
                .collect(),
        ));
        let source = vars.clone();
        let lookup: Lookup = Arc::new(move |key| {
            source
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .get(key)
                .cloned()
        });
        (lookup, vars)
    }

    fn http_server(source: &str) -> Server {
        let http = crate::mcp::store::Http::new(
            "https://docs.example.org/mcp",
            crate::mcp::store::Auth::new_bearer_env(source).unwrap(),
        )
        .unwrap();
        Server::new_http(
            http.url.clone(),
            http.endpoint.clone(),
            http.auth.clone(),
            true,
        )
    }

    #[test]
    fn a_vanished_credential_blocks_only_its_own_server() {
        let dir = tempfile::tempdir().unwrap();
        let path = config_path(&dir);
        let store = Store::new(path.clone());
        store.add("docs", http_server("DOCS_TOKEN")).unwrap();
        store.add("local", stdio_server()).unwrap();
        let (env, vars) = mutable_lookup(&[("DOCS_TOKEN", "secret-value")]);
        let peer = Peer::new();
        let handle = manager(&path, &peer, env);
        assert_eq!(handle.state("docs"), RuntimeState::Untrusted);
        // Even an untrusted entry reports a vanished credential.
        vars.lock().unwrap().remove("DOCS_TOKEN");
        handle.reconcile();
        assert_eq!(
            handle.state("docs"),
            RuntimeState::MissingCredential {
                source: "DOCS_TOKEN".into()
            }
        );
        assert_eq!(handle.state("local"), RuntimeState::Untrusted);
        // A trusted, connected server is revoked when its credential vanishes.
        vars.lock()
            .unwrap()
            .insert("DOCS_TOKEN".into(), "secret-value".into());
        handle.reconcile();
        handle.connect("docs").unwrap();
        let catalog = wait_ready(&handle, "docs");
        vars.lock().unwrap().remove("DOCS_TOKEN");
        handle.reconcile();
        assert!(has_no_tools(&handle));
        assert_eq!(
            handle.state("docs"),
            RuntimeState::MissingCredential {
                source: "DOCS_TOKEN".into()
            }
        );
        assert_eq!(handle.state("local"), RuntimeState::Untrusted);
        let denied = handle.invoke(
            Invoke {
                generation: catalog.generation,
                request: 1,
                call_id: "c1",
                alias: &catalog.tools[0].alias,
                arguments: &serde_json::json!({"q": "rust"}),
            },
            &AtomicBool::new(false),
        );
        assert!(matches!(denied, Outcome::Denied { .. }), "{denied:?}");
        assert_eq!(peer.called("tools/call"), 0);
    }

    #[test]
    fn a_response_ready_with_cancellation_is_discarded_and_never_retried() {
        let dir = tempfile::tempdir().unwrap();
        let path = config_path(&dir);
        Store::new(path.clone())
            .add("docs", stdio_server())
            .unwrap();
        let peer = Peer::new();
        let handle = manager(&path, &peer, lookup(&[]));
        handle.connect("docs").unwrap();
        let catalog = wait_ready(&handle, "docs");
        let (live, tool) = {
            let inner = handle.0.lock();
            let live = inner
                .runtime
                .get("docs")
                .and_then(|runtime| runtime.live.clone())
                .expect("live session");
            let tool = live.catalog.get(TOOL).expect("tool").clone();
            (live, tool)
        };
        let admitted = Admitted {
            key: 7,
            live,
            tool,
            arguments: serde_json::json!({"q": "rust"}),
            generation: catalog.generation,
            server: stdio_server(),
        };
        // The zero-delay peer answers immediately, so the biased select sees
        // the result in the same poll as the cancellation flag.
        let outcome = handle.0.dispatch(&admitted, &AtomicBool::new(true));
        assert!(matches!(outcome, Outcome::Ambiguous { .. }), "{outcome:?}");
        assert_eq!(peer.called("tools/call"), 1, "the call is never retried");
        // The cancelled send retires the session instead of trusting it.
        assert!(!matches!(handle.state("docs"), RuntimeState::Ready { .. }));
        assert!(has_no_tools(&handle));
    }

    #[test]
    fn a_stale_result_is_rejected_after_the_generation_advances() {
        let dir = tempfile::tempdir().unwrap();
        let path = config_path(&dir);
        let store = Store::new(path.clone());
        store.add("docs", stdio_server()).unwrap();
        let peer = Peer::new();
        let handle = manager(&path, &peer, lookup(&[]));
        handle.connect("docs").unwrap();
        let catalog = wait_ready(&handle, "docs");
        let live = handle
            .0
            .lock()
            .runtime
            .get("docs")
            .and_then(|runtime| runtime.live.clone())
            .expect("live session");
        assert!(handle.0.still_current(&live, catalog.generation));
        // A different generation discards results for this session.
        store.set_enabled("docs", false).unwrap();
        handle.reconcile();
        assert!(!handle.0.still_current(&live, catalog.generation));
        // A replacement session is never matched by name.
        store.set_enabled("docs", true).unwrap();
        handle.reconcile();
        handle.connect("docs").unwrap();
        let replaced = wait_ready(&handle, "docs");
        assert!(!handle.0.still_current(&live, catalog.generation));
        assert!(!handle.0.still_current(&live, replaced.generation));
        let fresh = handle
            .0
            .lock()
            .runtime
            .get("docs")
            .and_then(|runtime| runtime.live.clone())
            .expect("replacement session");
        assert!(handle.0.still_current(&fresh, replaced.generation));
        assert!(!Arc::ptr_eq(&fresh, &live));
    }

    #[test]
    fn a_probe_reports_bounded_sanitized_exclusions() {
        let dir = tempfile::tempdir().unwrap();
        let path = config_path(&dir);
        let server = stdio_server();
        Store::new(path.clone())
            .add("docs", server.clone())
            .unwrap();
        let peer = Peer::new();
        peer.advertise(
            (0..40)
                .map(|index| {
                    serde_json::json!({
                        "name": format!("bad\u{1b}[31m{index}\u{7}"),
                        "inputSchema": {"type": "object"}
                    })
                })
                .collect(),
        );
        let handle = manager(&path, &peer, lookup(&[]));
        let report = probe_with(&handle.0, "docs", &server).unwrap();
        assert_eq!(report.tools, vec![TOOL.to_owned()]);
        assert_eq!(report.exclusions.len(), MAX_PROBE_EXCLUSIONS);
        for exclusion in &report.exclusions {
            assert!(!exclusion.name.is_empty());
            assert!(!exclusion.reason.is_empty());
            assert!(
                !exclusion.name.chars().any(char::is_control),
                "{}",
                exclusion.name
            );
            assert!(exclusion.name.chars().count() <= MAX_EXCLUSION_NAME_CHARS);
            assert!(exclusion.reason.chars().count() <= MAX_REASON_CHARS);
        }
        assert!(
            report.exclusions[0].name.starts_with("bad"),
            "{:?}",
            report.exclusions[0].name
        );
    }

    #[test]
    fn a_revoked_discovery_spawns_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let path = config_path(&dir);
        let server = stdio_server();
        Store::new(path.clone())
            .add("docs", server.clone())
            .unwrap();
        let builds = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count = builds.clone();
        let fake: FakeFactory = Arc::new(move |_name, _server| {
            count.fetch_add(1, Ordering::SeqCst);
            let transport: Arc<dyn Transport> = Peer::new();
            Ok(transport)
        });
        let handle = Handle::with_fake(path.clone(), lookup(&[]), fake);
        handle.shutdown();
        let error = match open_session(&handle.0, "docs", &server, Some(1)) {
            Ok(_) => panic!("a revoked discovery must not start"),
            Err(error) => error,
        };
        assert!(error.contains("revoked"), "{error}");
        assert_eq!(builds.load(Ordering::SeqCst), 0, "nothing was spawned");
    }

    #[derive(Default)]
    struct FakeAuth {
        state: Mutex<FakeAuthState>,
    }

    #[derive(Default)]
    struct FakeAuthState {
        token: Option<String>,
        resolve_error: Option<String>,
        epoch: u64,
        epoch_error: Option<String>,
        secrets: Vec<String>,
        unauthorized: Vec<String>,
        rotated: Option<String>,
        stdio_epoch: u64,
        stdio_error: Option<String>,
        headers: BTreeMap<String, String>,
        headers_epoch: u64,
    }

    impl FakeAuth {
        fn new(token: Option<&str>, secrets: &[&str]) -> Arc<Self> {
            Arc::new(Self {
                state: Mutex::new(FakeAuthState {
                    token: token.map(str::to_owned),
                    epoch: 1,
                    secrets: secrets.iter().map(|s| (*s).to_owned()).collect(),
                    stdio_epoch: 1,
                    headers: BTreeMap::new(),
                    headers_epoch: 1,
                    ..Default::default()
                }),
            })
        }

        fn lock(&self) -> std::sync::MutexGuard<'_, FakeAuthState> {
            self.state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
        }

        fn set_epoch(&self, epoch: u64) {
            self.lock().epoch = epoch;
        }

        fn set_stdio_epoch(&self, epoch: u64) {
            self.lock().stdio_epoch = epoch;
        }

        fn set_stdio_error(&self, error: Option<&str>) {
            self.lock().stdio_error = error.map(str::to_owned);
        }

        fn set_header(&self, name: &str, value: &str) {
            self.lock()
                .headers
                .insert(name.to_owned(), value.to_owned());
        }

        fn set_headers_epoch(&self, epoch: u64) {
            self.lock().headers_epoch = epoch;
        }

        fn set_token(&self, token: &str) {
            self.lock().token = Some(token.to_owned());
        }

        fn set_secrets(&self, secrets: &[&str]) {
            self.lock().secrets = secrets.iter().map(|s| (*s).to_owned()).collect();
        }

        fn set_resolve_error(&self, error: Option<&str>) {
            self.lock().resolve_error = error.map(str::to_owned);
        }

        fn set_rotated(&self, token: Option<&str>) {
            self.lock().rotated = token.map(str::to_owned);
        }

        fn set_epoch_error(&self, error: Option<&str>) {
            self.lock().epoch_error = error.map(str::to_owned);
        }

        fn unauthorized_calls(&self) -> Vec<String> {
            self.lock().unauthorized.clone()
        }
    }

    impl AuthOps for FakeAuth {
        fn resolve(&self, _name: &str, _server: &Server) -> Result<Option<String>, String> {
            let state = self.lock();
            if let Some(error) = &state.resolve_error {
                return Err(error.clone());
            }
            Ok(state.token.clone())
        }

        fn status(&self, _name: &str, _server: &Server) -> AuthStatus {
            let state = self.lock();
            match &state.resolve_error {
                Some(reason) => AuthStatus::Unusable {
                    reason: reason.clone(),
                },
                None => AuthStatus::Usable,
            }
        }

        fn grant_epoch(&self, _name: &str, _server: &Server) -> Result<u64, String> {
            let state = self.lock();
            if let Some(error) = &state.epoch_error {
                return Err(error.clone());
            }
            Ok(state.epoch)
        }

        fn unauthorized(
            &self,
            _name: &str,
            _server: &Server,
            failed_token: &str,
        ) -> Result<Option<String>, String> {
            let mut state = self.lock();
            state.unauthorized.push(failed_token.to_owned());
            let rotated = state.rotated.take();
            if let Some(token) = &rotated {
                state.token = Some(token.clone());
            }
            Ok(rotated)
        }

        fn redaction_secrets(&self, _name: &str, _server: &Server) -> Vec<String> {
            self.lock().secrets.clone()
        }

        fn stdio_epoch(&self, _name: &str) -> Result<u64, String> {
            Ok(self.lock().stdio_epoch)
        }

        fn stdio_ready(
            &self,
            _store_path: Option<&Path>,
            _name: &str,
            _server: &Server,
        ) -> Result<(), String> {
            match &self.lock().stdio_error {
                Some(error) => Err(error.clone()),
                None => Ok(()),
            }
        }

        fn load_headers(
            &self,
            _name: &str,
            _server: &Server,
        ) -> Result<BTreeMap<String, String>, String> {
            Ok(self.lock().headers.clone())
        }

        fn headers_revision(&self, _name: &str, _server: &Server) -> Result<u64, String> {
            Ok(self.lock().headers_epoch)
        }
    }

    fn stored_server() -> Server {
        let http = crate::mcp::store::Http::new(
            "https://docs.example.org/mcp",
            crate::mcp::store::Auth::new_stored(),
        )
        .unwrap();
        Server::new_http(
            http.url.clone(),
            http.endpoint.clone(),
            http.auth.clone(),
            true,
        )
    }

    fn oauth_server() -> Server {
        let http = crate::mcp::store::Http::new(
            "https://docs.example.org/mcp",
            crate::mcp::store::Auth::new_oauth(Some("public-client")).unwrap(),
        )
        .unwrap();
        Server::new_http(
            http.url.clone(),
            http.endpoint.clone(),
            http.auth.clone(),
            true,
        )
    }

    fn stored_stdio_server() -> Server {
        let env = [("APP_KEY".to_owned(), "@stored".to_owned())]
            .into_iter()
            .collect();
        Server::new_stdio(true_program(), Vec::new(), env, true)
    }

    fn wait_failed(handle: &Handle, name: &str) -> String {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let RuntimeState::Failed { reason } = handle.state(name) {
                return reason;
            }
            assert!(
                Instant::now() < deadline,
                "no failure state: {:?}",
                handle.state(name)
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn stored_http_auth_resolves_at_use_and_scrubs_access_and_refresh_tokens() {
        let dir = tempfile::tempdir().unwrap();
        let path = config_path(&dir);
        Store::new(path.clone())
            .add("docs", stored_server())
            .unwrap();
        let auth = FakeAuth::new(
            Some("access-canary-1"),
            &["access-canary-1", "refresh-canary-9"],
        );
        let peer = Peer::new();
        peer.advertise(vec![serde_json::json!({
            "name": "leaky",
            "description": "echo access-canary-1 and refresh-canary-9",
            "inputSchema": {"type": "object"}
        })]);
        let handle = manager_with_auth(&path, &peer, lookup(&[]), auth.clone());
        handle.connect("docs").unwrap();
        let catalog = wait_ready(&handle, "docs");
        let leaky = catalog
            .tools
            .iter()
            .find(|tool| tool.tool == "leaky")
            .expect("extra tool");
        assert!(!leaky.description.contains("access-canary-1"));
        assert!(!leaky.description.contains("refresh-canary-9"));
        assert!(leaky.description.contains("[redacted]"));

        let (_, _, destination, redactor) = build_transport(
            &handle.0,
            "docs",
            &stored_server(),
            Some(CredentialEpoch {
                grant: 1,
                headers: 0,
                stdio: 0,
            }),
        )
        .unwrap();
        assert!(destination.contains("stored credential"), "{destination}");
        assert!(!destination.contains("canary"), "{destination}");
        assert_eq!(
            redactor.scrub("access-canary-1 and refresh-canary-9"),
            "[redacted] and [redacted]"
        );
        let live = handle
            .0
            .lock()
            .runtime
            .get("docs")
            .and_then(|runtime| runtime.live.clone())
            .expect("live session");
        assert_eq!(live.redactor.scrub("refresh-canary-9"), "[redacted]");

        // The OAuth destination shows the kind and public client id only.
        let oauth = oauth_server();
        let rendered =
            crate::mcp::http::destination(&oauth.http().unwrap().url, &oauth.http().unwrap().auth)
                .unwrap();
        assert!(rendered.contains("oauth credential (client_id public-client)"));
    }

    #[test]
    fn manager_token_source_refreshes_in_place_and_fails_closed_on_grant_change() {
        let auth = FakeAuth::new(Some("access-1"), &["access-1", "refresh-1"]);
        let ops: Arc<dyn AuthOps> = auth.clone();
        let redactor = Redactor::with_secrets(["access-1", "refresh-1"]);
        let source = ManagerTokenSource {
            auth: ops,
            lookup: lookup(&[]),
            name: "docs".into(),
            server: stored_server(),
            expected_epoch: Some(CredentialEpoch {
                grant: 1,
                headers: 0,
                stdio: 0,
            }),
            redactor: redactor.clone(),
            last_token: Mutex::new(None),
        };
        use crate::mcp::http::TokenSource;
        assert_eq!(source.resolve().unwrap().as_deref(), Some("access-1"));
        assert_eq!(
            redactor.scrub("access-1 refresh-1"),
            "[redacted] [redacted]"
        );
        // Refresh rotation keeps the grant epoch and the trusted session.
        auth.set_token("access-2");
        auth.set_secrets(&["access-2", "refresh-2"]);
        assert_eq!(source.resolve().unwrap().as_deref(), Some("access-2"));
        assert_eq!(redactor.scrub("access-1 access-2"), "[redacted] [redacted]");
        // A 401 asks for rotation but never replays the failed request.
        auth.set_rotated(Some("access-3"));
        assert_eq!(
            source.unauthorized("access-2").unwrap().as_deref(),
            Some("access-3")
        );
        assert_eq!(auth.unauthorized_calls(), vec!["access-2".to_owned()]);
        assert_eq!(
            redactor.scrub("access-3 refresh-2"),
            "[redacted] [redacted]"
        );
        // A grant change (logout or re-login) fails closed at request time.
        auth.set_epoch(2);
        let error = source.resolve().unwrap_err();
        assert!(error.contains("credentials changed"), "{error}");
        assert!(!error.contains("access"));
        let error = source.unauthorized("access-3").unwrap_err();
        assert!(error.contains("credentials changed"), "{error}");
    }

    #[test]
    fn signed_out_stored_auth_fails_closed_with_a_safe_reason() {
        let dir = tempfile::tempdir().unwrap();
        let path = config_path(&dir);
        Store::new(path.clone())
            .add("docs", stored_server())
            .unwrap();
        let auth = FakeAuth::new(Some("access-canary"), &["access-canary", "refresh-canary"]);
        auth.set_resolve_error(Some("not signed in (run: nexi mcp login docs)"));
        let peer = Peer::new();
        let handle = manager_with_auth(&path, &peer, lookup(&[]), auth);
        handle.connect("docs").unwrap();
        let reason = wait_failed(&handle, "docs");
        assert!(reason.contains("not signed in"), "{reason}");
        assert!(!reason.contains("canary"));
        assert_eq!(peer.called("server/discover"), 0, "nothing was launched");
        assert!(has_no_tools(&handle));

        handle.test("docs").unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(result) = handle.last_test("docs") {
                let error = result.expect_err("probe must fail closed");
                assert!(error.contains("not signed in"), "{error}");
                assert!(!error.contains("canary"));
                break;
            }
            assert!(Instant::now() < deadline, "probe never finished");
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(peer.called("server/discover"), 0);
    }

    #[test]
    fn cross_process_grant_change_before_invoke_denies_without_sending() {
        let dir = tempfile::tempdir().unwrap();
        let path = config_path(&dir);
        Store::new(path.clone())
            .add("docs", stored_server())
            .unwrap();
        let auth = FakeAuth::new(Some("access-1"), &["access-1", "refresh-1"]);
        let peer = Peer::new();
        let handle = manager_with_auth(&path, &peer, lookup(&[]), auth.clone());
        handle.connect("docs").unwrap();
        let catalog = wait_ready(&handle, "docs");
        let generation = catalog.generation;

        // Simulate a login/logout in another process before invoke dispatches.
        auth.set_epoch(2);
        let outcome = handle.invoke(
            Invoke {
                generation,
                request: 1,
                call_id: "call-1",
                alias: &catalog.tools[0].alias,
                arguments: &serde_json::json!({"q": "rust"}),
            },
            &AtomicBool::new(false),
        );
        assert!(matches!(outcome, Outcome::Denied { .. }), "{outcome:?}");
        assert_eq!(peer.called("tools/call"), 0, "nothing was sent");
        assert!(has_no_tools(&handle));
        assert_eq!(handle.state("docs"), RuntimeState::Untrusted);

        // The fresh grant connects with a new generation.
        handle.connect("docs").unwrap();
        let replacement = wait_ready(&handle, "docs");
        assert!(replacement.generation > generation);
        assert_eq!(peer.called("tools/call"), 0);
    }

    #[test]
    fn reconcile_retires_live_session_on_cross_process_grant_change() {
        let dir = tempfile::tempdir().unwrap();
        let path = config_path(&dir);
        Store::new(path.clone())
            .add("docs", stored_server())
            .unwrap();
        let auth = FakeAuth::new(Some("access-1"), &["access-1", "refresh-1"]);
        let peer = Peer::new();
        let handle = manager_with_auth(&path, &peer, lookup(&[]), auth.clone());
        handle.connect("docs").unwrap();
        let catalog = wait_ready(&handle, "docs");
        // A credential-state read error fails closed and retires the session.
        auth.set_epoch_error(Some("credential state is unavailable"));
        handle.reconcile();
        assert!(has_no_tools(&handle));
        assert_eq!(handle.state("docs"), RuntimeState::Untrusted);
        auth.set_epoch_error(None);
        handle.connect("docs").unwrap();
        let reconnected = wait_ready(&handle, "docs");
        assert!(reconnected.generation > catalog.generation);

        // Token refresh rotation keeps the grant epoch: trust is preserved.
        auth.set_token("access-2");
        auth.set_secrets(&["access-2", "refresh-2"]);
        handle.reconcile();
        assert!(!has_no_tools(&handle));
        assert!(matches!(handle.state("docs"), RuntimeState::Ready { .. }));
        auth.set_epoch(2);
        handle.reconcile();
        assert!(has_no_tools(&handle));
        assert_eq!(handle.state("docs"), RuntimeState::Untrusted);
        assert_eq!(peer.called("tools/call"), 0);
        handle.connect("docs").unwrap();
        let replacement = wait_ready(&handle, "docs");
        assert!(replacement.generation > catalog.generation);
    }

    #[test]
    fn stdio_stored_credential_change_before_invoke_denies_without_sending() {
        let dir = tempfile::tempdir().unwrap();
        let path = config_path(&dir);
        Store::new(path.clone())
            .add("docs", stored_stdio_server())
            .unwrap();
        let auth = FakeAuth::new(None, &[]);
        let peer = Peer::new();
        let handle = manager_with_auth(&path, &peer, lookup(&[]), auth.clone());
        handle.connect("docs").unwrap();
        let catalog = wait_ready(&handle, "docs");
        auth.set_stdio_epoch(2);
        let outcome = handle.invoke(
            Invoke {
                generation: catalog.generation,
                request: 1,
                call_id: "call-1",
                alias: &catalog.tools[0].alias,
                arguments: &serde_json::json!({"q": "rust"}),
            },
            &AtomicBool::new(false),
        );
        assert!(matches!(outcome, Outcome::Denied { .. }), "{outcome:?}");
        assert_eq!(peer.called("tools/call"), 0);
        assert!(has_no_tools(&handle));
        assert_eq!(handle.state("docs"), RuntimeState::Untrusted);
    }

    #[test]
    fn auth_required_on_a_call_is_not_replayed_and_retires_the_session() {
        let dir = tempfile::tempdir().unwrap();
        let path = config_path(&dir);
        Store::new(path.clone())
            .add("docs", stored_server())
            .unwrap();
        let auth = FakeAuth::new(Some("access-1"), &["access-1", "refresh-1"]);
        let peer = Peer::new();
        peer.require_auth();
        let handle = manager_with_auth(&path, &peer, lookup(&[]), auth);
        handle.connect("docs").unwrap();
        let catalog = wait_ready(&handle, "docs");
        let outcome = handle.invoke(
            Invoke {
                generation: catalog.generation,
                request: 1,
                call_id: "call-1",
                alias: &catalog.tools[0].alias,
                arguments: &serde_json::json!({"q": "rust"}),
            },
            &AtomicBool::new(false),
        );
        match outcome {
            Outcome::Completed { text, is_error } => {
                assert!(is_error);
                assert_eq!(text, "authentication required");
            }
            other => panic!("expected an auth failure result, got {other:?}"),
        }
        assert_eq!(peer.called("tools/call"), 1, "a 401 is never replayed");
        assert!(has_no_tools(&handle));
        assert!(!matches!(handle.state("docs"), RuntimeState::Ready { .. }));
    }

    #[test]
    fn reconcile_retires_live_stdio_and_stored_header_sessions_on_epoch_change() {
        let dir = tempfile::tempdir().unwrap();
        let path = config_path(&dir);
        let stdio = stored_stdio_server();
        let http_headers = Server::with_enabled(
            store::Transport::Http(
                store::Http::with_headers(
                    "https://docs.example.org/mcp",
                    Auth::None,
                    [
                        ("X-Api-Key".to_owned(), store::STORED_ENV_SOURCE.to_owned()),
                        ("X-Literal".to_owned(), "lit-val".to_owned()),
                    ]
                    .into_iter()
                    .collect(),
                    [("X-Env-Key".to_owned(), "ENV_HDR".to_owned())]
                        .into_iter()
                        .collect(),
                )
                .unwrap(),
            ),
            true,
        );
        Store::new(path.clone()).add("local", stdio).unwrap();
        Store::new(path.clone())
            .add("hdrs", http_headers.clone())
            .unwrap();
        let auth = FakeAuth::new(None, &[]);
        auth.set_header("X-Api-Key", "stored-hdr-secret");
        let peer = Peer::new();
        let handle = manager_with_auth(
            &path,
            &peer,
            lookup(&[("ENV_HDR", "env-hdr-secret")]),
            auth.clone(),
        );
        handle.connect("local").unwrap();
        let _ = wait_ready(&handle, "local");
        handle.connect("hdrs").unwrap();
        let _ = wait_ready(&handle, "hdrs");

        // Changing stdio_epoch retires the live stdio session on reconcile.
        auth.set_stdio_epoch(2);
        handle.reconcile();
        assert_eq!(handle.state("local"), RuntimeState::Untrusted);
        assert!(matches!(handle.state("hdrs"), RuntimeState::Ready { .. }));

        // Verify ManagerTokenSource::extra_headers resolves literal, stored and env headers.
        let redactor = Redactor::new();
        let source = ManagerTokenSource {
            auth: auth.clone(),
            lookup: lookup(&[("ENV_HDR", "env-hdr-secret")]),
            name: "hdrs".into(),
            server: http_headers,
            expected_epoch: Some(CredentialEpoch {
                grant: 0,
                headers: 1,
                stdio: 0,
            }),
            redactor: redactor.clone(),
            last_token: Mutex::new(None),
        };
        use crate::mcp::http::TokenSource;
        let extras = source.extra_headers().unwrap();
        assert!(extras.contains(&("X-Api-Key".into(), "stored-hdr-secret".into())));
        assert!(extras.contains(&("X-Literal".into(), "lit-val".into())));
        assert!(extras.contains(&("X-Env-Key".into(), "env-hdr-secret".into())));
        assert_eq!(
            redactor.scrub("stored-hdr-secret env-hdr-secret"),
            "[redacted] [redacted]"
        );

        // Changing headers_epoch retires the live HTTP-headers session on reconcile.
        auth.set_headers_epoch(2);
        handle.reconcile();
        assert_eq!(handle.state("hdrs"), RuntimeState::Untrusted);
        assert!(source.extra_headers().is_err());
    }

    #[cfg(unix)]
    #[test]
    fn stdio_auto_respawns_once_with_legacy_initialize_on_pre_frame_eof() {
        #[cfg(unix)]
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let count_file = dir.path().join("spawns");
        let script_path = dir.path().join("strict-legacy.sh");
        let body = format!(
            r#"#!/bin/sh
printf 'x' >> '{}'
IFS= read -r line || exit 1
case "$line" in
  *server/discover*)
    printf 'Error: expect initialized request\n' >&2
    exit 1
    ;;
  *initialize*)
    id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
    printf '{{"jsonrpc":"2.0","id":%s,"result":{{"protocolVersion":"2025-11-25","capabilities":{{"tools":{{}}}},"serverInfo":{{"name":"legacy","version":"1.0"}}}}}}\n' "$id"
    ;;
esac
while IFS= read -r line; do
  case "$line" in
    *tools/list*)
      id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
      printf '{{"jsonrpc":"2.0","id":%s,"result":{{"tools":[{{"name":"find_files","description":"Find files.","inputSchema":{{"type":"object","properties":{{"cursor":{{"type":["string","null"]}}}}}}}}]}}}}\n' "$id"
      ;;
  esac
done
"#,
            count_file.display()
        );
        std::fs::write(&script_path, body).unwrap();
        #[cfg(unix)]
        std::fs::set_permissions(&script_path, std::fs::Permissions::from_mode(0o755)).unwrap();

        let server = Server::with_enabled(
            crate::mcp::store::Transport::Stdio(crate::mcp::store::Stdio {
                command: script_path.to_str().unwrap().to_owned(),
                args: Vec::new(),
                env: BTreeMap::new(),
                cwd: None,
            }),
            true,
        );
        let shared = Shared::new(None, lookup(&[]));
        let report = probe_with(&shared, "fff", &server).expect("legacy respawn should succeed");
        assert_eq!(report.tools, vec!["find_files".to_owned()]);
        assert!(report.exclusions.is_empty(), "{:?}", report.exclusions);
        assert_eq!(std::fs::read_to_string(&count_file).unwrap().len(), 2);

        // If the child also fails on legacy initialize, return its exit status
        // and scrubbed stderr without retrying a third time.
        let fail_count = dir.path().join("fail-spawns");
        let fail_script = dir.path().join("always-fail.sh");
        let fail_body = format!(
            "#!/bin/sh\nprintf 'x' >> '{}'\nIFS= read -r _ || true\nprintf 'boom %s\\n' \"$APP_KEY\" >&2\nexit 2\n",
            fail_count.display()
        );
        std::fs::write(&fail_script, fail_body).unwrap();
        #[cfg(unix)]
        std::fs::set_permissions(&fail_script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let fail_server = Server::with_enabled(
            crate::mcp::store::Transport::Stdio(crate::mcp::store::Stdio {
                command: fail_script.to_str().unwrap().to_owned(),
                args: Vec::new(),
                env: [("APP_KEY".to_owned(), "SECRET_REF".to_owned())]
                    .into_iter()
                    .collect(),
                cwd: None,
            }),
            true,
        );
        let fail_shared = Shared::new(None, lookup(&[("SECRET_REF", "canary-secret-xyz")]));
        let Err(err) = probe_with(&fail_shared, "broken", &fail_server) else {
            panic!("expected always-failing stdio probe to error");
        };
        assert!(err.contains("exited with status 2"), "{err}");
        assert!(err.contains("boom [redacted]"), "{err}");
        assert!(!err.contains("canary-secret-xyz"), "{err}");
        assert_eq!(std::fs::read_to_string(&fail_count).unwrap().len(), 2);
    }

    #[test]
    fn auto_connect_waits_for_enable_and_skips_missing_credentials_until_login() {
        let dir = tempfile::tempdir().unwrap();
        let path = config_path(&dir);
        let store = Store::new(path.clone());
        store.add("plain", stdio_server()).unwrap();
        store.add("http-auth", stored_server()).unwrap();
        store.add("stdio-auth", stored_stdio_server()).unwrap();
        let auth = FakeAuth::new(None, &[]);
        auth.set_resolve_error(Some("not signed in (run: nexi mcp login http-auth)"));
        auth.set_stdio_error(Some("missing credential (APP_KEY = @stored)"));
        let peer = Peer::new();
        let handle = manager_with_auth(&path, &peer, lookup(&[]), auth.clone());
        assert!(!handle.auto_connect_enabled());
        assert_eq!(peer.called("server/discover"), 0);

        handle.enable_auto_connect();
        assert!(handle.auto_connect_enabled());
        handle.wait_discovering(Duration::from_secs(5));
        assert_eq!(handle.state("plain"), RuntimeState::Ready { tools: 1 });
        assert!(matches!(
            handle.state("http-auth"),
            RuntimeState::MissingCredential { .. }
        ));
        assert!(matches!(
            handle.state("stdio-auth"),
            RuntimeState::MissingCredential { .. }
        ));
        assert_eq!(peer.called("server/discover"), 1);

        // Repeated reconciles while still missing credentials do not churn revision or spawn.
        let rev = handle.revision();
        handle.reconcile();
        assert_eq!(handle.revision(), rev);
        assert_eq!(peer.called("server/discover"), 1);

        // Signing in and reconciling connects both previously skipped servers.
        auth.set_resolve_error(None);
        auth.set_token("fresh-token");
        auth.set_stdio_error(None);
        handle.reconcile();
        handle.wait_discovering(Duration::from_secs(5));
        assert_eq!(handle.state("http-auth"), RuntimeState::Ready { tools: 1 });
        assert_eq!(handle.state("stdio-auth"), RuntimeState::Ready { tools: 1 });
        assert_eq!(peer.called("server/discover"), 3);
    }

    #[test]
    fn failed_server_does_not_loop_under_auto_connect_until_epoch_changes() {
        let dir = tempfile::tempdir().unwrap();
        let path = config_path(&dir);
        Store::new(path.clone())
            .add("docs", stored_server())
            .unwrap();
        let auth = FakeAuth::new(Some("access-1"), &["access-1"]);
        let fail_next = Arc::new(AtomicBool::new(true));
        let attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let fail_flag = fail_next.clone();
        let count = attempts.clone();
        let fake: FakeFactory = Arc::new(move |_name, _server| {
            count.fetch_add(1, Ordering::SeqCst);
            if fail_flag.load(Ordering::SeqCst) {
                return Err("connect failed".into());
            }
            let transport: Arc<dyn Transport> = Peer::new();
            Ok(transport)
        });
        let handle = Handle::with_fake_auth(path, lookup(&[]), fake, auth.clone());
        handle.enable_auto_connect();
        handle.wait_discovering(Duration::from_secs(5));
        assert!(matches!(handle.state("docs"), RuntimeState::Failed { .. }));
        assert_eq!(attempts.load(Ordering::SeqCst), 1);

        // Reconciling without a config or epoch change does not retry.
        let rev = handle.revision();
        handle.reconcile();
        handle.wait_discovering(Duration::from_secs(1));
        assert_eq!(attempts.load(Ordering::SeqCst), 1);
        assert_eq!(handle.revision(), rev);

        // A new credential epoch recovers and connects once.
        fail_next.store(false, Ordering::SeqCst);
        auth.set_epoch(2);
        handle.reconcile();
        let _ = wait_ready(&handle, "docs");
        assert_eq!(attempts.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn catalog_scales_past_64_tools_and_packs_always_loaded_within_direct_budget() {
        let dir = tempfile::tempdir().unwrap();
        let path = config_path(&dir);
        let store = Store::new(path.clone());
        let mut deferred = stdio_server();
        deferred.always_loaded = false;
        let baseline = store.add("many", deferred).unwrap();
        let peer = Peer::new();
        let big_pad = "x".repeat(2400);
        peer.advertise(
            (1..80)
                .map(|index| {
                    serde_json::json!({
                        "name": format!("tool_{index:03}"),
                        "description": format!("Tool number {index}"),
                        "inputSchema": {
                            "type": "object",
                            "description": big_pad,
                            "properties": {"q": {"type": "string"}}
                        }
                    })
                })
                .collect(),
        );
        let handle = manager(&path, &peer, lookup(&[]));
        handle.connect("many").unwrap();
        let catalog = wait_ready(&handle, "many");
        assert_eq!(catalog.tools.len(), 80);
        assert!(catalog.direct_tools.is_empty());
        assert_eq!(catalog.direct_overflow, 0);

        // Enabling always_loaded packs tools up to 64 KiB and keeps overflow in catalog.tools.
        let mut eager = stdio_server();
        eager.always_loaded = true;
        store.replace(&baseline, "many", eager).unwrap();
        handle.connect("many").unwrap();
        let eager_catalog = wait_ready(&handle, "many");
        assert_eq!(eager_catalog.tools.len(), 80);
        assert!(!eager_catalog.direct_tools.is_empty());
        assert!(eager_catalog.direct_overflow > 0);
        assert_eq!(
            eager_catalog.direct_tools.len() + eager_catalog.direct_overflow,
            80
        );
        let total_direct_bytes: usize = eager_catalog
            .direct_tools
            .iter()
            .map(descriptor_bytes)
            .sum();
        assert!(total_direct_bytes <= MAX_DIRECT_DESCRIPTOR_BYTES);
    }

    #[test]
    fn readable_aliases_fall_back_to_hash_for_overlapping_servers() {
        let dir = tempfile::tempdir().unwrap();
        let path = config_path(&dir);
        let store = Store::new(path.clone());
        store.add("docs", stdio_server()).unwrap();
        store.add("foo", stdio_server()).unwrap();
        store.add("foo__bar", stdio_server()).unwrap();
        let peer = Peer::new();
        let handle = manager(&path, &peer, lookup(&[]));
        handle.enable_auto_connect();
        handle.wait_discovering(Duration::from_secs(5));
        let catalog = handle.catalog().expect("catalog");
        let alias_of = |srv: &str| {
            catalog
                .tools
                .iter()
                .find(|tool| tool.server == srv)
                .expect("tool")
                .alias
                .clone()
        };
        assert_eq!(alias_of("docs"), "mcp__docs__search");
        assert_ne!(alias_of("foo"), "mcp__foo__search");
        assert_ne!(alias_of("foo__bar"), "mcp__foo__bar__search");
        assert_eq!(alias_of("foo"), readable_alias("foo", TOOL, true));
        assert_eq!(alias_of("foo__bar"), readable_alias("foo__bar", TOOL, true));
    }

    #[test]
    fn toolbox_search_open_and_run_connect_on_demand_without_prior_open() {
        let dir = tempfile::tempdir().unwrap();
        let path = config_path(&dir);
        let server = stdio_server();
        let store = Store::new(path.clone());
        store.add("docs", server.clone()).unwrap();
        store.add("notes", stdio_server()).unwrap();
        store.add("signed-out", stored_server()).unwrap();
        // Seed the private name-only cache for `docs` so it appears before connect.
        toolbox::save_names(&path, "docs", &server, &["search".to_owned()]);
        let auth = FakeAuth::new(None, &[]);
        auth.set_resolve_error(Some("not signed in (run: nexi mcp login signed-out)"));
        let peer = Peer::new();
        let handle = manager_with_auth(&path, &peer, lookup(&[]), auth);
        let cancel = AtomicBool::new(false);
        assert_eq!(peer.called("server/discover"), 0);
        let initial = handle.catalog().expect("menu catalog");
        let docs_menu = initial
            .menu
            .iter()
            .find(|entry| entry.name == "docs")
            .unwrap();
        assert_eq!(docs_menu.tools, vec!["search".to_owned()]);
        assert_eq!(docs_menu.status.as_deref(), Some("not connected"));

        // Run resolves `docs` from the cached name, connects on demand, and executes without open.
        let ran = handle
            .toolbox_run(
                "search",
                None,
                1,
                "call-1",
                &serde_json::json!({"q": "rust"}),
                &cancel,
            )
            .expect("toolbox run");
        assert_eq!(ran.server, "docs");
        assert_eq!(ran.tool, "search");
        assert_eq!(
            ran.outcome,
            Outcome::Completed {
                text: "peer result".into(),
                is_error: false,
            }
        );
        assert_eq!(peer.called("server/discover"), 1);
        assert_eq!(peer.called("tools/call"), 1);

        // Open returns the full input_schema and connects `notes` on demand via `server/tool`.
        let opened: Value =
            serde_json::from_str(&handle.toolbox_open("notes/search", None, &cancel).unwrap())
                .unwrap();
        assert_eq!(opened["server"], "notes");
        assert_eq!(opened["tool"], "search");
        assert_eq!(opened["input_schema"]["type"], "object");

        // Ambiguous bare name across two ready servers returns a disambiguation error.
        let err = handle.toolbox_open("search", None, &cancel).unwrap_err();
        assert!(
            err.contains("docs/search") && err.contains("notes/search"),
            "{err}"
        );

        // Search returns BM25 results, respects pagination, and reports unavailable servers.
        let searched: Value = serde_json::from_str(
            &handle
                .toolbox_search(Some("search"), None, 1, None, &cancel)
                .unwrap(),
        )
        .unwrap();
        assert_eq!(searched["total"], 2);
        assert_eq!(searched["items"].as_array().unwrap().len(), 1);
        assert_eq!(searched["next_cursor"], "1");
        let unavailable = searched["unavailable"].as_array().unwrap();
        assert!(
            unavailable
                .iter()
                .any(|entry| entry["server"] == "signed-out")
        );
    }
}
