//! Per-session MCP manager: trust, reconciliation, catalog publication,
//! admission and single-use approvals (contract R1–R3).
//!
//! One manager belongs to one live supervisor session. It reads the shared
//! `mcp.toml` through [`crate::mcp::store`], never starts a server on file
//! discovery or a save alone, and publishes a catalog only for the current
//! trusted generation. [`Handle::invoke`] is the only path to `tools/call`.

use crate::mcp::protocol::{
    self, McpError, McpSession, ProtocolPreference, Redactor, SessionConfig, ToolCatalog, ToolDef,
    ToolFilter, Transport, sanitize_line, tool_alias,
};
use crate::mcp::store::{self, Auth, Health, Server, Store};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

/// Reserved alias prefix for every MCP provider tool.
pub(crate) const PREFIX: &str = "mcp__";
/// Default single-use approval window (default deny, bounded separately).
const APPROVAL_TIMEOUT: Duration = Duration::from_secs(60);
/// Cancellation and revocation poll slice.
const POLL: Duration = Duration::from_millis(20);
/// How often the configuration file is re-observed while work is in flight.
const POLL_CONFIG: Duration = Duration::from_millis(500);
/// Credential revision poll for stored stdio secrets (credential-store read).
const POLL_STORED: Duration = Duration::from_millis(1000);
const MAX_DESCRIPTION_CHARS: usize = 1024;
const MAX_REASON_CHARS: usize = 200;
const MAX_ARGUMENTS_DISPLAY_CHARS: usize = 2048;
const MAX_ADVERTISED_TOTAL: usize = 64;
const MAX_DESCRIPTOR_TOTAL_BYTES: usize = 256 * 1024;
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
}

fn has_http_auth(server: &Server) -> bool {
    matches!(
        server.http().map(|http| &http.auth),
        Some(Auth::Stored) | Some(Auth::OAuth { .. })
    )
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
    has_http_auth(server) || has_stored_stdio(server)
}

/// Per-request credential source handed to the HTTP transport.
///
/// Tokens are resolved at use, never cached beyond one request. The grant
/// epoch is re-checked before every request so a cross-process logout or
/// re-login fails closed even inside a live transport. Refresh rotation keeps
/// the epoch and therefore never retires a trusted session.
struct ManagerTokenSource {
    auth: Arc<dyn AuthOps>,
    name: String,
    server: Server,
    expected_epoch: Option<u64>,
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
        let current = self.auth.grant_epoch(&self.name, &self.server)?;
        if current == expected {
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
        let token = self.auth.resolve(&self.name, &self.server)?;
        Ok(self.register(token))
    }

    fn unauthorized(&self, failed_token: &str) -> Result<Option<String>, String> {
        let rotated = self
            .auth
            .unauthorized(&self.name, &self.server, failed_token)?;
        Ok(self.register(rotated))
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

/// Complete catalog for one trusted generation, sorted by (server, tool).
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Catalog {
    pub generation: u64,
    pub tools: Vec<ToolDescriptor>,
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

/// Pending single-use approval the UI shows and decides.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ApprovalRequest {
    pub id: u64,
    pub server: String,
    pub tool: String,
    pub alias: String,
    /// Exact destination (resolved executable and directory, or endpoint).
    pub destination: String,
    pub generation: u64,
    /// Sanitized, bounded, reviewable arguments.
    pub arguments: String,
    pub deadline: Instant,
}

/// One recorded single-use decision and the instant it was taken.
#[derive(Clone, Copy)]
struct Decision {
    approve: bool,
    at: Instant,
}

struct Ticket {
    id: u64,
    /// Provider request counter the approval is bound to.
    request: u64,
    /// Provider call id the approval is bound to.
    call_id: String,
    decision: Mutex<Option<Decision>>,
}

struct Pending {
    ticket: Arc<Ticket>,
    request: ApprovalRequest,
}

/// A connected, trusted server session with its discovered catalog.
struct Live {
    name: String,
    config: Server,
    destination: String,
    session: Arc<McpSession>,
    redactor: Redactor,
    catalog: ToolCatalog,
    discovered: Instant,
    /// Grant epoch or stored-secret revision captured at discovery. `None` for
    /// credentials that only live in the reviewed configuration or process
    /// environment and therefore cannot change cross-process.
    credential_epoch: Option<u64>,
}

#[derive(Default)]
struct Runtime {
    state: RuntimeState,
    /// Exact reviewed configuration value trusted in this session. Trust is
    /// never keyed to the server name alone and never inherited.
    trusted: Option<Server>,
    live: Option<Arc<Live>>,
    /// Transport of an in-flight discovery, closed when it is revoked.
    discovering: Option<Arc<dyn Transport>>,
    /// Distinguishes concurrent discoveries for the same entry.
    discovery_token: u64,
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
    catalog: Option<Catalog>,
    pending: Option<Pending>,
    next_approval: u64,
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

    approval_timeout: Duration,
    state: Mutex<Inner>,
    wake: Condvar,
    /// Serializes file observation with application so concurrent reconciles
    /// cannot apply an older snapshot after a newer one.
    observe: Mutex<()>,
    /// Lazily built Tokio runtime kept alive for the manager's lifetime, so
    /// transport clients never outlive their reactor.
    runtime: std::sync::OnceLock<Result<tokio::runtime::Runtime, String>>,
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
/// nothing and inherits no trust from an earlier session.
pub(crate) fn start() -> Handle {
    let store = store::default_path().ok().map(Store::new);
    let lookup: Lookup = Arc::new(|name| std::env::var(name).ok());
    Handle::with(store, lookup, APPROVAL_TIMEOUT)
}

impl Handle {
    fn with(store: Option<Store>, lookup: Lookup, approval_timeout: Duration) -> Self {
        let shared = Shared::new(store, lookup, approval_timeout);
        shared.reconcile_config();
        Handle(shared)
    }

    /// Manager bound to an explicit path, environment and fake transport.
    #[cfg(test)]
    /// Manager bound to an explicit path, environment and fake transport.
    #[cfg(test)]
    fn with_fake(
        path: std::path::PathBuf,
        lookup: Lookup,
        approval_timeout: Duration,
        fake: FakeFactory,
    ) -> Self {
        Self::with_fake_auth(path, lookup, approval_timeout, fake, Arc::new(SharedAuth))
    }

    /// Manager bound to an explicit auth backend (tests never touch the vault).
    #[cfg(test)]
    fn with_fake_auth(
        path: std::path::PathBuf,
        lookup: Lookup,
        approval_timeout: Duration,
        fake: FakeFactory,
        auth: Arc<dyn AuthOps>,
    ) -> Self {
        let shared = Arc::new(Shared {
            store: Some(Store::new(path)),
            lookup,
            auth,
            approval_timeout,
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

    /// Head of the single pending approval, if still live. An expired approval
    /// is cleared here so a slow host never shows a stale review.
    pub(crate) fn approval(&self) -> Option<ApprovalRequest> {
        let mut inner = self.0.lock();
        if clear_expired(&mut inner, Instant::now()) {
            drop(inner);
            self.0.wake.notify_all();
            return None;
        }
        inner
            .pending
            .as_ref()
            .map(|pending| pending.request.clone())
    }

    /// Single-use decision. False when the id is no longer pending.
    pub(crate) fn decide(&self, id: u64, approve: bool) -> bool {
        let mut inner = self.0.lock();
        let now = Instant::now();
        if clear_expired(&mut inner, now) {
            drop(inner);
            self.0.wake.notify_all();
            return false;
        }
        let Some(pending) = inner.pending.as_ref() else {
            return false;
        };
        if pending.ticket.id != id {
            return false;
        }
        let ticket = pending.ticket.clone();
        if !set_decision(&ticket, approve, now) {
            return false;
        }
        inner.pending = None;
        inner.revision += 1;
        drop(inner);
        self.0.wake.notify_all();
        true
    }
}
/// Write a ticket decision exactly once. The instant is recorded so a decision
/// taken before the deadline stays valid even if the waiter wakes late.
fn set_decision(ticket: &Ticket, approve: bool, at: Instant) -> bool {
    let mut slot = ticket
        .decision
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if slot.is_some() {
        return false;
    }
    *slot = Some(Decision { approve, at });
    true
}

/// Withdraw a pending approval that outlived its deadline. Returns true when a
/// stale view was cleared so the caller wakes waiters.
fn clear_expired(inner: &mut Inner, now: Instant) -> bool {
    let expired = inner
        .pending
        .as_ref()
        .is_some_and(|pending| now >= pending.request.deadline);
    if !expired {
        return false;
    }
    if let Some(pending) = inner.pending.take() {
        set_decision(&pending.ticket, false, now);
        inner.revision += 1;
        return true;
    }
    false
}

/// Deny and clear the single pending approval, if any.
fn revoke_pending(inner: &mut Inner) -> bool {
    match inner.pending.take() {
        Some(pending) => {
            set_decision(&pending.ticket, false, Instant::now());
            true
        }
        None => false,
    }
}

impl Shared {
    fn new(store: Option<Store>, lookup: Lookup, approval_timeout: Duration) -> Arc<Self> {
        Self::new_with_auth(store, lookup, approval_timeout, Arc::new(SharedAuth))
    }

    fn new_with_auth(
        store: Option<Store>,
        lookup: Lookup,
        approval_timeout: Duration,
        auth: Arc<dyn AuthOps>,
    ) -> Arc<Self> {
        Arc::new(Self {
            store,
            lookup,
            auth,
            approval_timeout,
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
    /// Manager-wide Tokio runtime, built on first use.
    fn tokio(&self) -> Result<&tokio::runtime::Runtime, String> {
        let slot = self.runtime.get_or_init(|| {
            tokio::runtime::Builder::new_multi_thread()
                .worker_threads(1)
                .enable_all()
                .thread_name("nexi-mcp")
                .build()
                .map_err(|_| "Could not start the MCP runtime".to_owned())
        });
        slot.as_ref().map_err(|reason| reason.clone())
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
    /// from another process: cheap grant epoch for Stored/OAuth, stored stdio
    /// revision for `@stored` bindings. Always called off the state lock.
    fn credential_epoch(&self, name: &str, server: &Server) -> Result<Option<u64>, String> {
        if has_stored_stdio(server) {
            return self.auth.stdio_epoch(name).map(Some);
        }
        if has_http_auth(server) {
            return self.auth.grant_epoch(name, server).map(Some);
        }
        Ok(None)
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
        runtime.discovery_token += 1;
        runtime.state = state;
        let closing = runtime.live.take().map(|current| current.session.clone());
        let transports: Vec<Arc<dyn Transport>> = runtime.discovering.take().into_iter().collect();
        inner.generation += 1;
        publish(&mut inner);
        inner.revision += 1;
        let revoked = revoke_pending(&mut inner);
        drop(inner);
        if revoked {
            self.wake.notify_all();
        }
        if let Some(session) = closing {
            self.close_session(session);
        }
        for transport in transports {
            self.close_transport(transport);
        }
    }

    /// Re-observe the configuration file and reconcile trust, connections,
    /// generation and the published catalog. Never spawns a server.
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
        // Health and cheap credential epochs are computed before taking the
        // state lock: the manager never performs lookup or file I/O while
        // holding it, and UI callers never touch the credential vault.
        let health: BTreeMap<String, Health> = config
            .iter()
            .map(|(name, server)| (name.clone(), self.health(server)))
            .collect();
        let grants: BTreeMap<String, Result<u64, String>> = config
            .iter()
            .filter(|(_, server)| has_http_auth(server))
            .map(|(name, server)| (name.clone(), self.auth.grant_epoch(name, server)))
            .collect();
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
        // Health changes block (and revoke) only their own server: a missing
        // credential or a disabled entry retires trust and live aliases, and a
        // recovered credential restores the base state of an untrusted entry.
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
            if runtime.state != state {
                changed.insert(name.clone());
            }
        }
        // A cross-process login, logout or re-login changes the grant epoch
        // without changing the configuration file. Retire the trusted session
        // and any pending approval; token refresh rotation keeps the epoch and
        // is adopted in place by the request credential source.
        for (name, grant) in &grants {
            let Some(runtime) = inner.runtime.get(name) else {
                continue;
            };
            let Some(expected) = runtime.live.as_ref().and_then(|live| live.credential_epoch)
            else {
                continue;
            };
            if !matches!(grant, Ok(current) if *current == expected) {
                changed.insert(name.clone());
            }
        }
        if changed.is_empty() && file_ok == inner.file_ok && inner.observed == config {
            return;
        }
        inner.file_ok = file_ok;
        let (closing, transports) = self.apply_change(&mut inner, config, changed, &health);
        inner.revision += 1;
        let revoked = revoke_pending(&mut inner);
        drop(inner);
        if revoked {
            self.wake.notify_all();
        }
        for session in closing {
            self.close_session(session);
        }
        for transport in transports {
            self.close_transport(transport);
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

    /// Re-observe the configuration file. Never spawns, never grants trust.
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

/// Rebuild the published catalog for the current generation from trusted live
/// sessions. Complete catalogs only: a server over the shared budget fails
/// with a filter hint instead of being published partially.
fn publish(inner: &mut Inner) {
    let generation = inner.generation;
    let mut tools: Vec<ToolDescriptor> = Vec::new();
    let mut aliases: BTreeSet<String> = BTreeSet::new();
    let mut bytes = 0usize;
    let mut failed: Vec<(String, String)> = Vec::new();
    for (name, runtime) in inner.runtime.iter_mut() {
        let live = match (&runtime.state, &runtime.live) {
            (RuntimeState::Ready { .. }, Some(live)) => live.clone(),
            _ => continue,
        };
        let mut accepted: Vec<ToolDescriptor> = Vec::new();
        let mut fresh: Vec<String> = Vec::new();
        let mut added_bytes = 0usize;
        let mut overflow = false;
        for tool in &live.catalog.tools {
            let alias = tool_alias(name, &tool.name);
            if !protocol::is_valid_alias(&alias) || aliases.contains(&alias) {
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
            let descriptor = ToolDescriptor {
                alias: alias.clone(),
                server: name.clone(),
                tool: tool.name.clone(),
                description,
                schema: tool.input_schema.clone(),
            };
            let size = serde_json::to_string(&serde_json::json!({
                "name": &descriptor.alias,
                "description": &descriptor.description,
                "parameters": &descriptor.schema,
            }))
            .map(|text| text.len())
            .unwrap_or(usize::MAX);
            if tools.len() + accepted.len() + 1 > MAX_ADVERTISED_TOTAL
                || bytes + added_bytes + size > MAX_DESCRIPTOR_TOTAL_BYTES
            {
                overflow = true;
                break;
            }
            added_bytes = added_bytes.saturating_add(size);
            fresh.push(alias);
            accepted.push(descriptor);
        }
        if overflow {
            failed.push((
                name.clone(),
                "MCP tool budget exceeded; use allow_tools to filter tools".into(),
            ));
            continue;
        }
        aliases.extend(fresh);
        bytes = bytes.saturating_add(added_bytes);
        tools.extend(accepted);
    }
    for (name, reason) in failed {
        if let Some(runtime) = inner.runtime.get_mut(&name) {
            runtime.state = RuntimeState::Failed { reason };
        }
    }
    tools.sort_by(|left, right| {
        left.server
            .cmp(&right.server)
            .then_with(|| left.tool.cmp(&right.tool))
    });
    inner.catalog = if tools.is_empty() {
        None
    } else {
        Some(Catalog { generation, tools })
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
    ) -> (Vec<Arc<McpSession>>, Vec<Arc<dyn Transport>>) {
        let mut closing: Vec<Arc<McpSession>> = Vec::new();
        let mut transports: Vec<Arc<dyn Transport>> = Vec::new();
        // Any change advances the generation: every alias frozen for the
        // previous generation retires with it and is never redirected.
        inner.generation += 1;
        for name in &changed {
            if let Some(runtime) = inner.runtime.get_mut(name) {
                runtime.trusted = None;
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
                Some(state) => runtime.state = state,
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
    /// Deny approvals, release waits, drop every connection and reap owned
    /// children. Idempotent and safe from a drop path.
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
            // Never block an async context on a runtime drop.
            runtime.shutdown_background();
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
        revoke_pending(&mut inner);
        for runtime in inner.runtime.values_mut() {
            runtime.trusted = None;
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
        let (token, previous) = {
            let mut inner = shared.lock();
            if inner.shutdown {
                return Err("MCP manager is shut down".into());
            }
            let runtime = inner.runtime.entry(name.to_owned()).or_default();
            if runtime.trusted.as_ref() == Some(&server)
                && matches!(
                    runtime.state,
                    RuntimeState::Ready { .. } | RuntimeState::Discovering
                )
            {
                return Ok(());
            }
            let previous = runtime.live.take();
            runtime.trusted = Some(server.clone());
            runtime.state = RuntimeState::Discovering;
            runtime.discovery_token += 1;
            let token = runtime.discovery_token;
            inner.busy += 1;
            inner.revision += 1;
            (token, previous)
        };
        if let Some(live) = previous {
            self.0.close_session(live.session.clone());
        }
        let shared = shared.clone();
        let name = name.to_owned();
        std::thread::spawn(move || discovery_worker(shared, name, server, token));
        Ok(())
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

/// Sanitized single-line reason for a safe UI or error message.
fn reason(error: &McpError) -> String {
    sanitize_line(&error.to_string(), MAX_REASON_CHARS)
}
/// One opened MCP session with its resolved transport metadata.
struct Opened {
    session: Arc<McpSession>,
    catalog: ToolCatalog,
    destination: String,
    redactor: Redactor,
    credential_epoch: Option<u64>,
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
    let credential_epoch = shared.credential_epoch(name, server)?;
    let (transport, destination, redactor) =
        build_transport(shared, name, server, credential_epoch)?;
    match token {
        Some(token) => {
            let mut inner = shared.lock();
            if !inner.owns_discovery(name, server, token) {
                drop(inner);
                shared.close_transport(transport);
                return Err("Discovery was revoked before it started".into());
            }
            if let Some(runtime) = inner.runtime.get_mut(name) {
                runtime.discovering = Some(transport.clone());
            }
        }
        None => {
            if shared.is_shutdown() {
                shared.close_transport(transport);
                return Err("MCP manager is shut down".into());
            }
        }
    }
    let config = SessionConfig {
        server: name.to_owned(),
        preference,
        // Negotiation shares the remaining startup budget instead of starting
        // a fresh one, so launch plus handshake stay inside one deadline.
        startup_timeout: deadline.saturating_duration_since(Instant::now()),
        redactor: redactor.clone(),
    };
    let runtime = shared.tokio()?;
    let session = match runtime.block_on(McpSession::connect(transport, config)) {
        Ok(session) => Arc::new(session),
        Err(error) => return Err(reason(&error)),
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
        destination,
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

/// Runs one trusted discovery: publish a complete catalog or a safe failure.
/// Results for a revoked or replaced generation are discarded.
fn discovery_worker(shared: Arc<Shared>, name: String, server: Server, token: u64) {
    let result = open_session(&shared, &name, &server, Some(token));
    let mut inner = shared.lock();
    inner.busy = inner.busy.saturating_sub(1);
    let ours = inner.owns_discovery(&name, &server, token);
    if let Some(runtime) = inner.runtime.get_mut(&name)
        && runtime.discovery_token == token
    {
        runtime.discovering = None;
    }
    match result {
        Ok(opened) if ours => {
            let tools = opened.catalog.tools.len();
            let previous = inner.runtime.get_mut(&name).and_then(|runtime| {
                runtime.state = RuntimeState::Ready { tools };
                runtime.live.replace(Arc::new(Live {
                    name: name.clone(),
                    config: server,
                    destination: opened.destination,
                    session: opened.session,
                    redactor: opened.redactor,
                    catalog: opened.catalog,
                    discovered: Instant::now(),
                    credential_epoch: opened.credential_epoch,
                }))
            });
            publish(&mut inner);
            inner.revision += 1;
            drop(inner);
            if let Some(live) = previous {
                shared.close_session(live.session.clone());
            }
        }
        Ok(opened) => {
            drop(inner);
            shared.close_session(opened.session);
        }
        Err(reason) if ours => {
            if let Some(runtime) = inner.runtime.get_mut(&name) {
                runtime.state = RuntimeState::Failed { reason };
            }
            inner.revision += 1;
        }
        Err(_) => {}
    }
}

/// Build one transport for `server`. Credentials resolve at use and their
/// literal values are registered for redaction; nothing is logged.
fn build_transport(
    shared: &Shared,
    name: &str,
    server: &Server,
    credential_epoch: Option<u64>,
) -> Result<(Arc<dyn Transport>, String, Redactor), String> {
    if let Some(stdio) = server.stdio() {
        let config = stdio_config(stdio);
        let destination = crate::mcp::stdio::destination(&config).map_err(|e| reason(&e))?;
        #[cfg(test)]
        if let Some(fake) = &shared.fake {
            let transport = fake(name, server)?;
            let redactor = Redactor::with_secrets(crate::mcp::stdio::secrets(&stdio.env));
            return Ok((transport, destination, redactor));
        }
        // One resolution for child environment and redaction values.
        let prepared = crate::mcp::stdio::prepare_for(name, &config).map_err(|e| reason(&e))?;
        let redactor = Redactor::with_secrets(prepared.secrets().to_vec());
        let transport = crate::mcp::stdio::spawn_prepared(prepared).map_err(|e| reason(&e))?;
        return Ok((transport, destination, redactor));
    }
    let Some(http) = server.http() else {
        return Err("Server has no usable transport".into());
    };
    let destination =
        crate::mcp::http::destination(&http.url, &http.auth).map_err(|e| reason(&e))?;
    let redactor = if has_http_auth(server) {
        Redactor::with_secrets(shared.auth.redaction_secrets(name, server))
    } else {
        Redactor::new()
    };
    let config = if has_http_auth(server) {
        // Tokens resolve at use and every request re-checks the grant epoch.
        let source = Arc::new(ManagerTokenSource {
            auth: shared.auth.clone(),
            name: name.to_owned(),
            server: server.clone(),
            expected_epoch: credential_epoch,
            redactor: redactor.clone(),
            last_token: Mutex::new(None),
        });
        crate::mcp::http::HttpConfig::with_source(name.to_owned(), http.url.clone(), source)
            .map_err(|e| reason(&e))?
    } else {
        let token = http
            .auth
            .resolve(|key| (shared.lookup)(key))
            .map_err(|error| error.to_string())?
            .map(|secret| secret.into_string());
        if let Some(token) = &token {
            redactor.include(token.clone());
        }
        crate::mcp::http::HttpConfig::new(name.to_owned(), http.url.clone(), token)
            .map_err(|e| reason(&e))?
    };
    #[cfg(test)]
    if let Some(fake) = &shared.fake {
        let transport = fake(name, server)?;
        return Ok((transport, destination, redactor));
    }
    let transport = crate::mcp::http::spawn(config).map_err(|e| reason(&e))?;
    Ok((transport, destination, redactor))
}
fn deny(message: impl Into<String>) -> Outcome {
    Outcome::Denied {
        message: message.into(),
    }
}

/// Admission result: validated, approved-pending and bound to an immutable
/// copy of the reviewed arguments and the live trusted session.
struct Admitted {
    ticket: Arc<Ticket>,
    live: Arc<Live>,
    tool: ToolDef,
    arguments: Value,
    generation: u64,
    server: Server,
    deadline: Instant,
}

impl Handle {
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
        if cancel.load(Ordering::SeqCst) {
            return deny("MCP tool call cancelled");
        }
        // Re-observe the file at admission: an unreadable file revokes all.
        self.reconcile_config();
        let admitted = match self.admit(&request) {
            Ok(admitted) => admitted,
            Err(message) => return Outcome::Denied { message },
        };
        // The single-use ticket is bound to this request and call id.
        if admitted.ticket.request != request.request || admitted.ticket.call_id != request.call_id
        {
            return deny("MCP approval does not match this call");
        }
        if !self.wait_approval(&admitted, cancel) {
            return deny("MCP tool call not approved");
        }
        if cancel.load(Ordering::SeqCst) {
            return deny("MCP tool call cancelled");
        }
        // A cross-process logout or re-login during approval retires the
        // session and denies before anything is sent.
        if let Err(message) = self.live_epoch_ok(&admitted.live) {
            self.invalidate_credentials(&admitted.live, RuntimeState::Untrusted);
            return Outcome::Denied { message };
        }
        // Recheck the configuration under the cooperating lock at send
        // admission, then consume the single-use approval.
        self.reconcile_config();
        if let Err(message) = self.admit_send(&admitted) {
            return Outcome::Denied { message };
        }
        self.dispatch(&admitted, cancel)
    }

    /// Re-verify generation, trust and the live session under the cooperating
    /// configuration lock right before sending. The single-use approval is
    /// consumed only here; nothing is sent if any check fails.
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

/// Reviewable, sanitized, bounded rendering of the immutable arguments.
fn display_arguments(arguments: &Value) -> String {
    let text = serde_json::to_string_pretty(arguments).unwrap_or_else(|_| "{}".to_owned());
    let line = sanitize_line(&text, MAX_ARGUMENTS_DISPLAY_CHARS);
    if line.is_empty() {
        "{}".to_owned()
    } else {
        line
    }
}

impl Shared {
    /// Local admission before approval: generation, live alias, trust,
    /// argument shape and schema. Never sends anything.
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
        // Re-check the grant epoch off the lock before approval; logout or
        // re-login must never bind an approval to a stale credential.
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
        self.request_approval(
            live,
            tool,
            server,
            arguments,
            generation,
            request.request,
            request.call_id,
        )
    }
}

fn unknown_alias(alias: &str) -> String {
    format!("Unknown MCP tool: {}", sanitize_line(alias, 64))
}

impl Shared {
    /// Zero or expired TTL: revalidate the selected tool against fresh
    /// discovery before approval; a changed descriptor is rejected.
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
        // call deadlines so a stale catalog cannot stall approval for a full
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
            Err(error) => Err(format!("Could not revalidate the tool: {}", reason(&error))),
        }
    }

    /// Bind the immutable arguments to a single-use approval ticket.
    #[allow(clippy::too_many_arguments, reason = "one approval ticket per field")]
    fn request_approval(
        self: &Arc<Self>,
        live: Arc<Live>,
        tool: ToolDef,
        server: Server,
        arguments: Value,
        generation: u64,
        request: u64,
        call_id: &str,
    ) -> Result<Admitted, String> {
        let mut inner = self.lock();
        if inner.shutdown {
            return Err("MCP manager is shut down".into());
        }
        if inner.generation != generation {
            return Err("MCP tool catalog changed; call denied".into());
        }
        let ready = inner.observed.get(&live.name) == Some(&server)
            && inner.runtime.get(&live.name).is_some_and(|runtime| {
                matches!(runtime.state, RuntimeState::Ready { .. })
                    && runtime.trusted.as_ref() == Some(&server)
                    && runtime
                        .live
                        .as_ref()
                        .is_some_and(|current| Arc::ptr_eq(current, &live))
            });
        if !ready {
            return Err("MCP server changed; call denied".into());
        }
        // A pending view that outlived its deadline never blocks a new call.
        if clear_expired(&mut inner, Instant::now()) {
            self.wake.notify_all();
        }
        if inner.pending.is_some() {
            return Err("Another MCP approval is already pending".into());
        }
        inner.next_approval += 1;
        let id = inner.next_approval;
        let deadline = Instant::now() + self.approval_timeout;
        let ticket = Arc::new(Ticket {
            id,
            request,
            call_id: call_id.to_owned(),
            decision: Mutex::new(None),
        });
        let view = ApprovalRequest {
            id,
            server: live.name.clone(),
            tool: tool.name.clone(),
            alias: tool_alias(&live.name, &tool.name),
            destination: live.destination.clone(),
            generation,
            arguments: display_arguments(&arguments),
            deadline,
        };
        inner.pending = Some(Pending {
            ticket: ticket.clone(),
            request: view,
        });
        inner.revision += 1;
        drop(inner);
        Ok(Admitted {
            ticket,
            live,
            tool,
            arguments,
            generation,
            server,
            deadline,
        })
    }
}

impl Shared {
    /// Wait for the single-use decision, polling cancellation, the
    /// configuration and the credential epoch. A revocation or credential
    /// change clears the ticket and denies without sending.
    fn wait_approval(self: &Arc<Self>, admitted: &Admitted, cancel: &AtomicBool) -> bool {
        let ticket = &admitted.ticket;
        let deadline = admitted.deadline;
        let live = &admitted.live;
        let credential_interval =
            if has_stored_stdio(&admitted.server) && !has_http_auth(&admitted.server) {
                POLL_STORED
            } else {
                POLL_CONFIG
            };
        let mut inner = self.lock();
        let mut observed_at = Instant::now();
        let mut credential_at = Instant::now();
        let mut invalidate = false;
        loop {
            {
                let slot = ticket
                    .decision
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                if let Some(decision) = *slot {
                    // The decision's own instant decides expiry: an approval
                    // taken before the deadline survives a late wake-up.
                    return decision.approve
                        && decision.at <= deadline
                        && !inner.shutdown
                        && !cancel.load(Ordering::SeqCst);
                }
            }
            if inner.shutdown || cancel.load(Ordering::SeqCst) || Instant::now() >= deadline {
                break;
            }
            if observed_at.elapsed() >= POLL_CONFIG {
                drop(inner);
                // Config or grant-epoch changes invalidate the pending ticket
                // through reconcile; the loop top observes the denial.
                self.reconcile_config();
                inner = self.lock();
                observed_at = Instant::now();
                continue;
            }
            if credential_at.elapsed() >= credential_interval {
                drop(inner);
                let changed = self.live_epoch_ok(live).is_err();
                inner = self.lock();
                credential_at = Instant::now();
                if changed {
                    invalidate = true;
                    break;
                }
                continue;
            }
            let slice = POLL.min(deadline.saturating_duration_since(Instant::now()));
            let (guard, _) = self
                .wake
                .wait_timeout(inner, slice)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            inner = guard;
        }
        if invalidate {
            drop(inner);
            self.invalidate_credentials(live, RuntimeState::Untrusted);
            inner = self.lock();
        }
        // Withdraw locally: deny, clear the UI view and free the slot.
        let mut slot = ticket
            .decision
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if slot.is_none() {
            *slot = Some(Decision {
                approve: false,
                at: Instant::now(),
            });
            if inner
                .pending
                .as_ref()
                .is_some_and(|pending| pending.ticket.id == ticket.id)
            {
                inner.pending = None;
                inner.revision += 1;
            }
        }
        drop(slot);
        drop(inner);
        self.wake.notify_all();
        false
    }

    /// Mark a server failed and revoke everything bound to its session: trust,
    /// live aliases, pending approvals and the generation. No automatic retry,
    /// and never a replacement session by name.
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
        runtime.discovery_token += 1;
        runtime.state = RuntimeState::Failed {
            reason: why.to_owned(),
        };
        let closing = runtime.live.take().map(|current| current.session.clone());
        inner.generation += 1;
        publish(&mut inner);
        inner.revision += 1;
        let revoked = revoke_pending(&mut inner);
        drop(inner);
        if revoked {
            self.wake.notify_all();
        }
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
        let key = admitted.ticket.id;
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
            runtime.discovery_token += 1;
            runtime.state = RuntimeState::Discovering;
            let previous = runtime.live.take().map(|live| live.session.clone());
            (server, previous, runtime.discovery_token)
        };
        inner.generation += 1;
        publish(&mut inner);
        inner.busy += 1;
        inner.revision += 1;
        let revoked = revoke_pending(&mut inner);
        drop(inner);
        if revoked {
            self.wake.notify_all();
        }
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
    let shared = Shared::new(None, plan.lookup.clone(), APPROVAL_TIMEOUT);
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
    crate::mcp::http::destination(&http.url, &http.auth).map_err(|error| reason(&error))
}

/// stdio launch configuration from one reviewed entry.
fn stdio_config(stdio: &crate::mcp::store::Stdio) -> crate::mcp::stdio::StdioConfig {
    crate::mcp::stdio::StdioConfig {
        command: stdio.command.clone(),
        args: stdio.args.clone(),
        env: stdio.env.clone(),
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
        approval_timeout: APPROVAL_TIMEOUT,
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

    fn stdio_server() -> Server {
        Server::new_stdio("/bin/true", Vec::new(), BTreeMap::new(), true)
    }

    fn manager(path: &std::path::Path, peer: &Arc<Peer>, env: Lookup) -> Handle {
        manager_with(path, peer, env, Duration::from_millis(900))
    }

    fn manager_with(
        path: &std::path::Path,
        peer: &Arc<Peer>,
        env: Lookup,
        approval_timeout: Duration,
    ) -> Handle {
        let peer = peer.clone();
        let fake: FakeFactory = Arc::new(move |_name, _server| {
            let transport: Arc<dyn Transport> = peer.clone();
            Ok(transport)
        });
        Handle::with_fake(path.to_path_buf(), env, approval_timeout, fake)
    }

    fn manager_with_auth(
        path: &std::path::Path,
        peer: &Arc<Peer>,
        env: Lookup,
        approval_timeout: Duration,
        auth: Arc<dyn AuthOps>,
    ) -> Handle {
        let peer = peer.clone();
        let fake: FakeFactory = Arc::new(move |_name, _server| {
            let transport: Arc<dyn Transport> = peer.clone();
            Ok(transport)
        });
        Handle::with_fake_auth(path.to_path_buf(), env, approval_timeout, fake, auth)
    }

    fn wait_ready(handle: &Handle, name: &str) -> Catalog {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(catalog) = handle.catalog() {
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

    fn wait_approval(handle: &Handle) -> ApprovalRequest {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(request) = handle.approval() {
                return request;
            }
            assert!(Instant::now() < deadline, "no approval appeared");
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
                Server::new_stdio("/bin/true", Vec::new(), BTreeMap::new(), false),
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
        assert!(handle.catalog().is_none());
        assert!(!handle.busy());
        assert!(handle.approval().is_none());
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
        assert!(handle.catalog().is_none());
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
        assert_eq!(tool.alias, protocol::tool_alias("docs", TOOL));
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

        // Re-enabling requires fresh trust and yields a newer generation.
        store.set_enabled("docs", true).unwrap();
        handle.reconcile();
        assert_eq!(handle.state("docs"), RuntimeState::Untrusted);
        assert!(handle.catalog().is_none());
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
    fn invoke_requires_one_single_use_approval_and_sends_once() {
        let dir = tempfile::tempdir().unwrap();
        let path = config_path(&dir);
        Store::new(path.clone())
            .add("docs", stdio_server())
            .unwrap();
        let peer = Peer::new();
        let handle = manager(&path, &peer, lookup(&[]));
        handle.connect("docs").unwrap();
        let catalog = wait_ready(&handle, "docs");

        let (join, _cancel) = start_call(&handle, &catalog, serde_json::json!({"q": "rust"}));
        let request = wait_approval(&handle);
        assert_eq!(request.server, "docs");
        assert_eq!(request.tool, TOOL);
        assert_eq!(request.alias, catalog.tools[0].alias);
        assert_eq!(request.generation, catalog.generation);
        assert!(
            request.destination.contains("working directory"),
            "{}",
            request.destination
        );
        assert!(request.arguments.contains("rust"), "{}", request.arguments);
        assert!(request.deadline > Instant::now());
        assert_eq!(peer.called("tools/call"), 0, "no send before approval");

        assert!(handle.decide(request.id, true));
        assert!(!handle.decide(request.id, true), "ticket is single use");
        assert!(!handle.decide(request.id + 1, true));
        let outcome = join.join().unwrap();
        assert_eq!(
            outcome,
            Outcome::Completed {
                text: "peer result".into(),
                is_error: false
            }
        );
        assert_eq!(peer.called("tools/call"), 1);
        assert!(handle.approval().is_none());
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
            "mcp__docs__search".to_owned(),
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
        assert!(handle.approval().is_none(), "no approval for a denial");
        assert_eq!(peer.called("tools/call"), 0);

        // Denying the approval sends nothing.
        let (join, _cancel) = start_call(&handle, &catalog, arguments.clone());
        let request = wait_approval(&handle);
        assert!(handle.decide(request.id, false));
        assert!(matches!(join.join().unwrap(), Outcome::Denied { .. }));
        assert_eq!(peer.called("tools/call"), 0);
        assert!(handle.approval().is_none());

        // A pre-set cancel flag denies before any approval is shown.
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
    fn an_expired_approval_denies_and_clears_the_view() {
        let dir = tempfile::tempdir().unwrap();
        let path = config_path(&dir);
        Store::new(path.clone())
            .add("docs", stdio_server())
            .unwrap();
        let peer = Peer::new();
        let handle = manager_with(&path, &peer, lookup(&[]), Duration::from_millis(150));
        handle.connect("docs").unwrap();
        let catalog = wait_ready(&handle, "docs");
        let (join, _cancel) = start_call(&handle, &catalog, serde_json::json!({"q": "rust"}));
        let request = wait_approval(&handle);
        std::thread::sleep(Duration::from_millis(400));
        assert!(handle.approval().is_none());
        assert!(!handle.decide(request.id, true), "late approve is refused");
        assert!(matches!(join.join().unwrap(), Outcome::Denied { .. }));
        assert_eq!(peer.called("tools/call"), 0);
    }

    #[test]
    fn cancelling_during_approval_clears_the_pending_view() {
        let dir = tempfile::tempdir().unwrap();
        let path = config_path(&dir);
        Store::new(path.clone())
            .add("docs", stdio_server())
            .unwrap();
        let peer = Peer::new();
        let handle = manager(&path, &peer, lookup(&[]));
        handle.connect("docs").unwrap();
        let catalog = wait_ready(&handle, "docs");
        let (join, cancel) = start_call(&handle, &catalog, serde_json::json!({"q": "rust"}));
        let request = wait_approval(&handle);
        cancel.store(true, Ordering::SeqCst);
        let outcome = join.join().unwrap();
        assert!(matches!(outcome, Outcome::Denied { .. }), "{outcome:?}");
        assert!(handle.approval().is_none());
        assert!(!handle.decide(request.id, true));
        assert_eq!(peer.called("tools/call"), 0);
    }

    #[test]
    fn revoking_during_approval_denies_before_sending() {
        let dir = tempfile::tempdir().unwrap();
        let path = config_path(&dir);
        let store = Store::new(path.clone());
        store.add("docs", stdio_server()).unwrap();
        let peer = Peer::new();
        let handle = manager(&path, &peer, lookup(&[]));
        handle.connect("docs").unwrap();
        let catalog = wait_ready(&handle, "docs");
        let (join, _cancel) = start_call(&handle, &catalog, serde_json::json!({"q": "rust"}));
        let request = wait_approval(&handle);
        store.set_enabled("docs", false).unwrap();
        handle.reconcile();
        assert!(handle.approval().is_none());
        assert!(!handle.decide(request.id, true));
        assert!(matches!(join.join().unwrap(), Outcome::Denied { .. }));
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
        let request = wait_approval(&handle);
        assert!(handle.decide(request.id, true));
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
        assert!(handle.catalog().is_none());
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
        assert!(handle.catalog().is_none());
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
    fn an_approval_taken_before_the_deadline_is_honored_after_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = config_path(&dir);
        Store::new(path.clone())
            .add("docs", stdio_server())
            .unwrap();
        let peer = Peer::new();
        let handle = manager_with(&path, &peer, lookup(&[]), Duration::from_millis(200));
        handle.connect("docs").unwrap();
        let catalog = wait_ready(&handle, "docs");
        let (join, _cancel) = start_call(&handle, &catalog, serde_json::json!({"q": "rust"}));
        let request = wait_approval(&handle);
        let ticket = {
            let inner = handle.0.lock();
            inner
                .pending
                .as_ref()
                .expect("pending approval")
                .ticket
                .clone()
        };
        // Hold the state lock so the waiter cannot observe the decision until
        // the approval deadline has passed.
        let inner = handle.0.lock();
        let taken_at = Instant::now();
        assert!(taken_at < request.deadline);
        assert!(set_decision(&ticket, true, taken_at));
        std::thread::sleep(Duration::from_millis(300));
        drop(inner);
        handle.0.wake.notify_all();
        assert_eq!(
            join.join().unwrap(),
            Outcome::Completed {
                text: "peer result".into(),
                is_error: false,
            }
        );
        assert_eq!(peer.called("tools/call"), 1);
    }

    #[test]
    fn an_expired_pending_approval_never_blocks_the_next_call() {
        let dir = tempfile::tempdir().unwrap();
        let path = config_path(&dir);
        Store::new(path.clone())
            .add("docs", stdio_server())
            .unwrap();
        let peer = Peer::new();
        let handle = manager(&path, &peer, lookup(&[]));
        handle.connect("docs").unwrap();
        let catalog = wait_ready(&handle, "docs");
        // A review whose deadline passed before any waiter withdrew it.
        let stale = {
            let mut inner = handle.0.lock();
            let ticket = Arc::new(Ticket {
                id: 999,
                request: 1,
                call_id: "stale".into(),
                decision: Mutex::new(None),
            });
            inner.pending = Some(Pending {
                ticket: ticket.clone(),
                request: ApprovalRequest {
                    id: 999,
                    server: "docs".into(),
                    tool: TOOL.into(),
                    alias: "mcp__docs__stale".into(),
                    destination: "stdio /bin/true".into(),
                    generation: catalog.generation,
                    arguments: "{}".into(),
                    deadline: Instant::now()
                        .checked_sub(Duration::from_millis(1))
                        .unwrap(),
                },
            });
            ticket
        };
        let (join, _cancel) = start_call(&handle, &catalog, serde_json::json!({"q": "rust"}));
        let request = wait_approval(&handle);
        assert_ne!(request.id, 999, "the expired view is replaced, not kept");
        assert!(request.deadline > Instant::now());
        assert!(handle.decide(request.id, true));
        assert!(matches!(join.join().unwrap(), Outcome::Completed { .. }));
        assert_eq!(peer.called("tools/call"), 1);
        let slot = stale.decision.lock().unwrap_or_else(|p| p.into_inner());
        assert!(
            matches!(*slot, Some(Decision { approve: false, .. })),
            "the stale ticket is denied"
        );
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
        assert!(handle.catalog().is_none());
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
            ticket: Arc::new(Ticket {
                id: 7,
                request: 1,
                call_id: "call-1".into(),
                decision: Mutex::new(Some(Decision {
                    approve: true,
                    at: Instant::now(),
                })),
            }),
            live,
            tool,
            arguments: serde_json::json!({"q": "rust"}),
            generation: catalog.generation,
            server: stdio_server(),
            deadline: Instant::now() + Duration::from_secs(5),
        };
        // The zero-delay peer answers immediately, so the biased select sees
        // the result in the same poll as the cancellation flag.
        let outcome = handle.0.dispatch(&admitted, &AtomicBool::new(true));
        assert!(matches!(outcome, Outcome::Ambiguous { .. }), "{outcome:?}");
        assert_eq!(peer.called("tools/call"), 1, "the call is never retried");
        // The cancelled send retires the session instead of trusting it.
        assert!(!matches!(handle.state("docs"), RuntimeState::Ready { .. }));
        assert!(handle.catalog().is_none());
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
        let handle = Handle::with_fake(path.clone(), lookup(&[]), Duration::from_millis(900), fake);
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
    }

    impl FakeAuth {
        fn new(token: Option<&str>, secrets: &[&str]) -> Arc<Self> {
            Arc::new(Self {
                state: Mutex::new(FakeAuthState {
                    token: token.map(str::to_owned),
                    epoch: 1,
                    secrets: secrets.iter().map(|s| (*s).to_owned()).collect(),
                    stdio_epoch: 1,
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
        Server::new_stdio("/bin/true", Vec::new(), env, true)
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
        let handle = manager_with_auth(
            &path,
            &peer,
            lookup(&[]),
            Duration::from_millis(900),
            auth.clone(),
        );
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

        let (_, destination, redactor) =
            build_transport(&handle.0, "docs", &stored_server(), Some(1)).unwrap();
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
            name: "docs".into(),
            server: stored_server(),
            expected_epoch: Some(1),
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
        let handle = manager_with_auth(&path, &peer, lookup(&[]), Duration::from_millis(900), auth);
        handle.connect("docs").unwrap();
        let reason = wait_failed(&handle, "docs");
        assert!(reason.contains("not signed in"), "{reason}");
        assert!(!reason.contains("canary"));
        assert_eq!(peer.called("server/discover"), 0, "nothing was launched");
        assert!(handle.catalog().is_none());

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
    fn cross_process_grant_change_during_approval_denies_without_sending() {
        let dir = tempfile::tempdir().unwrap();
        let path = config_path(&dir);
        Store::new(path.clone())
            .add("docs", stored_server())
            .unwrap();
        let auth = FakeAuth::new(Some("access-1"), &["access-1", "refresh-1"]);
        let peer = Peer::new();
        let handle = manager_with_auth(
            &path,
            &peer,
            lookup(&[]),
            Duration::from_millis(900),
            auth.clone(),
        );
        handle.connect("docs").unwrap();
        let catalog = wait_ready(&handle, "docs");
        let generation = catalog.generation;
        let (join, _cancel) = start_call(&handle, &catalog, serde_json::json!({"q": "rust"}));
        let request = wait_approval(&handle);
        assert!(request.destination.contains("stored credential"));
        assert!(!request.destination.contains("access-1"));
        assert!(!request.destination.contains("refresh-1"));

        // Simulate a login/logout in another process while approval is pending.
        auth.set_epoch(2);
        let outcome = join.join().unwrap();
        assert!(matches!(outcome, Outcome::Denied { .. }), "{outcome:?}");
        assert_eq!(peer.called("tools/call"), 0, "nothing was sent");
        assert!(handle.approval().is_none());
        assert!(handle.catalog().is_none());
        assert_eq!(handle.state("docs"), RuntimeState::Untrusted);
        assert!(!handle.decide(request.id, true));

        // The fresh grant connects only with new trust and a new generation.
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
        let handle = manager_with_auth(
            &path,
            &peer,
            lookup(&[]),
            Duration::from_millis(900),
            auth.clone(),
        );
        handle.connect("docs").unwrap();
        let catalog = wait_ready(&handle, "docs");
        // A credential-state read error fails closed and retires the session.
        auth.set_epoch_error(Some("credential state is unavailable"));
        handle.reconcile();
        assert!(handle.catalog().is_none());
        assert_eq!(handle.state("docs"), RuntimeState::Untrusted);
        auth.set_epoch_error(None);
        handle.connect("docs").unwrap();
        let reconnected = wait_ready(&handle, "docs");
        assert!(reconnected.generation > catalog.generation);

        // Token refresh rotation keeps the grant epoch: trust is preserved.
        auth.set_token("access-2");
        auth.set_secrets(&["access-2", "refresh-2"]);
        handle.reconcile();
        assert!(handle.catalog().is_some());
        assert!(matches!(handle.state("docs"), RuntimeState::Ready { .. }));
        auth.set_epoch(2);
        handle.reconcile();
        assert!(handle.catalog().is_none());
        assert_eq!(handle.state("docs"), RuntimeState::Untrusted);
        assert_eq!(peer.called("tools/call"), 0);
        handle.connect("docs").unwrap();
        let replacement = wait_ready(&handle, "docs");
        assert!(replacement.generation > catalog.generation);
    }

    #[test]
    fn stdio_stored_credential_change_during_approval_denies_without_sending() {
        let dir = tempfile::tempdir().unwrap();
        let path = config_path(&dir);
        Store::new(path.clone())
            .add("docs", stored_stdio_server())
            .unwrap();
        let auth = FakeAuth::new(None, &[]);
        let peer = Peer::new();
        let handle = manager_with_auth(
            &path,
            &peer,
            lookup(&[]),
            Duration::from_millis(2500),
            auth.clone(),
        );
        handle.connect("docs").unwrap();
        let catalog = wait_ready(&handle, "docs");
        let (join, _cancel) = start_call(&handle, &catalog, serde_json::json!({"q": "rust"}));
        let _request = wait_approval(&handle);
        auth.set_stdio_epoch(2);
        let outcome = join.join().unwrap();
        assert!(matches!(outcome, Outcome::Denied { .. }), "{outcome:?}");
        assert_eq!(peer.called("tools/call"), 0);
        assert!(handle.catalog().is_none());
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
        let handle = manager_with_auth(&path, &peer, lookup(&[]), Duration::from_millis(900), auth);
        handle.connect("docs").unwrap();
        let catalog = wait_ready(&handle, "docs");
        let (join, _cancel) = start_call(&handle, &catalog, serde_json::json!({"q": "rust"}));
        let request = wait_approval(&handle);
        assert!(handle.decide(request.id, true));
        let outcome = join.join().unwrap();
        match outcome {
            Outcome::Completed { text, is_error } => {
                assert!(is_error);
                assert_eq!(text, "authentication required");
            }
            other => panic!("expected an auth failure result, got {other:?}"),
        }
        assert_eq!(peer.called("tools/call"), 1, "a 401 is never replayed");
        assert!(handle.catalog().is_none());
        assert!(!matches!(handle.state("docs"), RuntimeState::Ready { .. }));
        assert!(handle.approval().is_none());
    }
}
