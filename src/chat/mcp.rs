//! `/mcp` composer wizard seam: deep-link parsing, the UI-facing backend
//! contract and the approval view types.
//!
//! The wizard and the approval overlay never touch `mcp.toml`, trust state or
//! transport clients directly. They drive a [`McpBackend`] that the runtime
//! installs with [`crate::chat::Chat::attach_mcp`]; the backend owns validation,
//! serialized commits, discovery and single-use approvals. Everything crossing
//! this seam is already safe to render: English, single-line messages and no
//! secret values.

use crate::mcp::store;
use std::sync::Arc;
use std::time::Instant;

const USAGE: &str = "Usage: /mcp [list|add [NAME]|edit NAME|auth NAME|login NAME|logout NAME|enable NAME|disable NAME|remove NAME|test NAME|reload]";
const NAME_USAGE: &str = "Server names match [a-z][a-z0-9_-]{0,31}";

/// Server names from the file contract `[a-z][a-z0-9_-]{0,31}`. Delegates to
/// the shared store so slash syntax, CLI and composer never diverge.
pub fn valid_server_name(name: &str) -> bool {
    crate::mcp::store::validate_name(name).is_ok()
}

/// A parsed `/mcp` deep link. Only names are operands; nothing else is
/// accepted as slash syntax.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DeepLink {
    List,
    Add { name: Option<String> },
    Edit(String),
    Auth(String),
    Login(String),
    Logout(String),
    Enable(String),
    Disable(String),
    Remove(String),
    Test(String),
    Reload,
}

/// Parse the text after the `/mcp` token into a deep link. Errors are static
/// English text and never echo the rejected input.
pub fn parse_deep_link(args: &str) -> Result<DeepLink, &'static str> {
    if args.chars().any(char::is_control) {
        return Err(MULTILINE);
    }
    let mut tokens = args.split_whitespace();
    let Some(verb) = tokens.next() else {
        return Ok(DeepLink::List);
    };
    let first = tokens.next();
    let extra = tokens.next().is_some();
    match verb {
        "list" => {
            if first.is_some() {
                return Err("Usage: /mcp list");
            }
            Ok(DeepLink::List)
        }
        "reload" => {
            if first.is_some() {
                return Err("Usage: /mcp reload");
            }
            Ok(DeepLink::Reload)
        }
        "add" => match first {
            None => Ok(DeepLink::Add { name: None }),
            Some(_) if extra => Err("Usage: /mcp add [NAME]"),
            Some(operand) => {
                if !valid_server_name(operand) {
                    return Err(NAME_USAGE);
                }
                Ok(DeepLink::Add {
                    name: Some(operand.to_owned()),
                })
            }
        },
        "edit" | "auth" | "login" | "logout" | "enable" | "disable" | "remove" | "test" => {
            let usage = match verb {
                "edit" => "Usage: /mcp edit NAME",
                "auth" => "Usage: /mcp auth NAME",
                "login" => "Usage: /mcp login NAME",
                "logout" => "Usage: /mcp logout NAME",
                "enable" => "Usage: /mcp enable NAME",
                "disable" => "Usage: /mcp disable NAME",
                "remove" => "Usage: /mcp remove NAME",
                _ => "Usage: /mcp test NAME",
            };
            let Some(operand) = first else {
                return Err(usage);
            };
            if extra {
                return Err(usage);
            }
            if !valid_server_name(operand) {
                return Err(NAME_USAGE);
            }
            let name = operand.to_owned();
            Ok(match verb {
                "edit" => DeepLink::Edit(name),
                "auth" => DeepLink::Auth(name),
                "login" => DeepLink::Login(name),
                "logout" => DeepLink::Logout(name),
                "enable" => DeepLink::Enable(name),
                "disable" => DeepLink::Disable(name),
                "remove" => DeepLink::Remove(name),
                _ => DeepLink::Test(name),
            })
        }
        _ => Err(USAGE),
    }
}

/// Parse a whole composer draft that starts with the `/mcp` token.
pub fn parse_command(draft: &str) -> Result<DeepLink, &'static str> {
    let trimmed = draft.trim_start();
    if trimmed.contains('\n') {
        return Err(MULTILINE);
    }
    let Some(rest) = trimmed.strip_prefix("/mcp") else {
        return Err(USAGE);
    };
    if !rest.is_empty() && !rest.starts_with(char::is_whitespace) {
        return Err(USAGE);
    }
    parse_deep_link(rest)
}

const MULTILINE: &str = "Management commands are single-line";

/// Transport kind of a configured server.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Transport {
    Stdio,
    Http,
}

impl Transport {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Stdio => "stdio",
            Self::Http => "http",
        }
    }
}

/// Protocol revision selection from the file contract.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Protocol {
    Auto,
    Modern,
    Legacy,
}

impl Protocol {
    pub const ALL: [Protocol; 3] = [Protocol::Auto, Protocol::Modern, Protocol::Legacy];

    pub const fn label(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Modern => "2026-07-28",
            Self::Legacy => "2025-11-25",
        }
    }

    pub const fn description(self) -> &'static str {
        match self {
            Self::Auto => "Try 2026-07-28 discovery, then fall back once",
            Self::Modern => "Pin 2026-07-28 discovery only",
            Self::Legacy => "Pin the 2025-11-25 handshake only",
        }
    }
}

/// Authentication kind of an HTTP server, or the stored-secret marker of a
/// stdio environment binding. The wizard edits a reference, never the
/// resolved value.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DraftAuth {
    None,
    BearerEnv(String),
    /// Token held by the OS credential store; the operator signs in with a
    /// masked entry that never enters the draft.
    Stored,
    /// Browser sign-in with an optional pre-registered public client id. An
    /// empty id lets the server register a client automatically.
    OAuth {
        client_id: String,
    },
}

impl DraftAuth {
    pub fn label(&self) -> String {
        match self {
            Self::None => "No authentication".to_owned(),
            Self::BearerEnv(source) if source.is_empty() => {
                "Bearer token from environment".to_owned()
            }
            Self::BearerEnv(source) => format!("Bearer token from {source}"),
            Self::Stored => "Saved token (OS keyring)".to_owned(),
            Self::OAuth { client_id } if client_id.trim().is_empty() => {
                "OAuth (browser)".to_owned()
            }
            Self::OAuth { client_id } => {
                format!("OAuth (browser), client {}", client_id.trim())
            }
        }
    }
}

/// Editable draft of one server entry. Field-scoped validation belongs to the
/// backend; this type only carries the values the wizard edits.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct McpDraft {
    pub name: String,
    pub transport: Transport,
    pub command: String,
    pub args: Vec<String>,
    /// Child environment name → source environment name (never a value).
    pub env: Vec<(String, String)>,
    pub url: String,
    pub auth: DraftAuth,
    pub enabled: bool,
    pub protocol: Protocol,
    /// Text fields so an inline editor can round-trip invalid input.
    pub startup_timeout_ms: String,
    pub call_timeout_ms: String,
    /// `true` omits `allow_tools` (all eligible tools); `false` keeps the list.
    pub allow_all_tools: bool,
    pub allow_tools: Vec<String>,
}

impl McpDraft {
    /// A new-server draft for the add flow.
    pub fn new(name: &str) -> Self {
        Self {
            name: name.to_owned(),
            transport: Transport::Stdio,
            command: String::new(),
            args: Vec::new(),
            env: Vec::new(),
            url: String::new(),
            auth: DraftAuth::None,
            enabled: true,
            protocol: Protocol::Auto,
            startup_timeout_ms: "15000".to_owned(),
            call_timeout_ms: "60000".to_owned(),
            allow_all_tools: true,
            allow_tools: Vec::new(),
        }
    }

    /// Clear the fields that belong to the other transport.
    pub fn clear_for(&mut self, transport: Transport) {
        self.transport = transport;
        match transport {
            Transport::Stdio => {
                self.url.clear();
                self.auth = DraftAuth::None;
            }
            Transport::Http => {
                self.command.clear();
                self.args.clear();
                self.env.clear();
            }
        }
    }

    /// Editable draft of an existing committed entry.
    pub fn from_server(name: &str, server: &store::Server) -> Self {
        let mut draft = Self::new(name);
        draft.enabled = server.enabled;
        draft.protocol = match server.protocol {
            store::Protocol::Auto => Protocol::Auto,
            store::Protocol::V2026_07_28 => Protocol::Modern,
            store::Protocol::V2025_11_25 => Protocol::Legacy,
        };
        draft.startup_timeout_ms = server.startup_timeout_ms.to_string();
        draft.call_timeout_ms = server.call_timeout_ms.to_string();
        draft.allow_all_tools = server.allow_tools.is_none();
        draft.allow_tools = server.allow_tools.clone().unwrap_or_default();
        match &server.transport {
            store::Transport::Stdio(stdio) => {
                draft.transport = Transport::Stdio;
                draft.command = stdio.command.clone();
                draft.args = stdio.args.clone();
                draft.env = stdio
                    .env
                    .iter()
                    .map(|(child, source)| (child.clone(), source.clone()))
                    .collect();
            }
            store::Transport::Http(http) => {
                draft.transport = Transport::Http;
                draft.url = http.url.clone();
                draft.auth = match &http.auth {
                    store::Auth::None => DraftAuth::None,
                    store::Auth::BearerEnv { source } => DraftAuth::BearerEnv(source.clone()),
                    store::Auth::Stored => DraftAuth::Stored,
                    store::Auth::OAuth { client_id } => DraftAuth::OAuth {
                        client_id: client_id.clone().unwrap_or_default(),
                    },
                };
            }
        }
        draft
    }
    /// Transport kind of a committed entry, for list and state rows.
    pub fn kind_of(server: &store::Server) -> Transport {
        match &server.transport {
            store::Transport::Stdio(_) => Transport::Stdio,
            store::Transport::Http(_) => Transport::Http,
        }
    }

    /// Auth label of a committed entry, reference only.
    pub fn auth_label(server: &store::Server) -> String {
        match &server.transport {
            store::Transport::Stdio(stdio) => {
                let stored = stdio
                    .env
                    .values()
                    .filter(|source| store::is_stored_env_source(source))
                    .count();
                match stored {
                    0 => DraftAuth::None.label(),
                    1 => "Stored credential".to_owned(),
                    _ => "Stored credentials".to_owned(),
                }
            }
            store::Transport::Http(http) => match &http.auth {
                store::Auth::None => DraftAuth::None.label(),
                store::Auth::BearerEnv { source } => DraftAuth::BearerEnv(source.clone()).label(),
                store::Auth::Stored => DraftAuth::Stored.label(),
                store::Auth::OAuth { client_id } => DraftAuth::OAuth {
                    client_id: client_id.clone().unwrap_or_default(),
                }
                .label(),
            },
        }
    }

    /// What sign-in (if any) this committed entry needs, derived from the
    /// exact reviewed configuration only.
    pub fn login_mode_of(server: &store::Server) -> LoginMode {
        match &server.transport {
            store::Transport::Stdio(stdio) => {
                let children: Vec<String> = stdio
                    .env
                    .iter()
                    .filter(|(_, source)| store::is_stored_env_source(source))
                    .map(|(child, _)| child.clone())
                    .collect();
                if children.is_empty() {
                    LoginMode::NotAvailable
                } else {
                    LoginMode::StoredChildren(children)
                }
            }
            store::Transport::Http(http) => match &http.auth {
                store::Auth::None | store::Auth::BearerEnv { .. } => LoginMode::NotAvailable,
                store::Auth::Stored => LoginMode::StoredToken,
                store::Auth::OAuth { client_id } => LoginMode::OAuth {
                    client_id: client_id.clone(),
                },
            },
        }
    }

    /// Sign-in method the editable draft would need once saved.
    pub fn login_mode(&self) -> LoginMode {
        match self.transport {
            Transport::Stdio => {
                let children: Vec<String> = self
                    .env
                    .iter()
                    .filter(|(_, source)| store::is_stored_env_source(source))
                    .map(|(child, _)| child.clone())
                    .collect();
                if children.is_empty() {
                    LoginMode::NotAvailable
                } else {
                    LoginMode::StoredChildren(children)
                }
            }
            Transport::Http => match &self.auth {
                DraftAuth::None | DraftAuth::BearerEnv(_) => LoginMode::NotAvailable,
                DraftAuth::Stored => LoginMode::StoredToken,
                DraftAuth::OAuth { client_id } => {
                    let trimmed = client_id.trim();
                    LoginMode::OAuth {
                        client_id: (!trimmed.is_empty()).then(|| trimmed.to_owned()),
                    }
                }
            },
        }
    }

    /// Validate this editable draft through the shared store validators and
    /// build the typed store operation. Nothing is written here.
    pub fn operation(&self, existing: bool) -> Result<store::Operation, Vec<DraftFieldError>> {
        let mut errors = Vec::new();
        if let Err(error) = store::validate_name(&self.name) {
            errors.push(draft_error(&error, DraftField::Name));
        }
        let startup_timeout_ms = self.timeout(
            &self.startup_timeout_ms,
            DraftField::StartupTimeout,
            &mut errors,
        );
        let call_timeout_ms =
            self.timeout(&self.call_timeout_ms, DraftField::CallTimeout, &mut errors);
        let transport = match self.transport {
            Transport::Stdio => {
                let env = match store::validate_env_bindings(self.env.clone()) {
                    Ok(env) => env,
                    Err(error) => {
                        errors.push(draft_error(&error, DraftField::Env));
                        Default::default()
                    }
                };
                store::Transport::Stdio(store::Stdio {
                    command: self.command.clone(),
                    args: self.args.clone(),
                    env,
                })
            }
            Transport::Http => {
                let auth = match &self.auth {
                    DraftAuth::None => store::Auth::None,
                    DraftAuth::BearerEnv(source) => match store::Auth::new_bearer_env(source) {
                        Ok(auth) => auth,
                        Err(error) => {
                            errors.push(draft_error(&error, DraftField::Auth));
                            store::Auth::None
                        }
                    },
                    DraftAuth::Stored => store::Auth::new_stored(),
                    DraftAuth::OAuth { client_id } => {
                        let trimmed = client_id.trim();
                        let id = if trimmed.is_empty() {
                            None
                        } else {
                            Some(trimmed)
                        };
                        match store::Auth::new_oauth(id) {
                            Ok(auth) => auth,
                            Err(error) => {
                                errors.push(draft_error(&error, DraftField::Auth));
                                store::Auth::None
                            }
                        }
                    }
                };
                match store::Http::new(self.url.clone(), auth) {
                    Ok(http) => store::Transport::Http(http),
                    Err(error) => {
                        errors.push(draft_error(&error, DraftField::Url));
                        return Err(errors);
                    }
                }
            }
        };
        let protocol = match self.protocol {
            Protocol::Auto => store::Protocol::Auto,
            Protocol::Modern => store::Protocol::V2026_07_28,
            Protocol::Legacy => store::Protocol::V2025_11_25,
        };
        let allow_tools = if self.allow_all_tools {
            None
        } else {
            Some(self.allow_tools.clone())
        };
        let server = store::Server {
            transport,
            enabled: self.enabled,
            protocol,
            startup_timeout_ms: startup_timeout_ms.unwrap_or(store::DEFAULT_STARTUP_TIMEOUT_MS),
            call_timeout_ms: call_timeout_ms.unwrap_or(store::DEFAULT_CALL_TIMEOUT_MS),
            allow_tools,
        };
        if let Err(error) = server.validate() {
            errors.push(draft_error(&error, DraftField::Command));
        }
        if !errors.is_empty() {
            return Err(errors);
        }
        let operation = if existing {
            store::Operation::Replace {
                name: self.name.clone(),
                server,
            }
        } else {
            store::Operation::Add {
                name: self.name.clone(),
                server,
            }
        };
        Ok(operation)
    }

    fn timeout(
        &self,
        text: &str,
        field: DraftField,
        errors: &mut Vec<DraftFieldError>,
    ) -> Option<u64> {
        match text.trim().parse::<u64>() {
            Ok(value) => Some(value),
            Err(_) => {
                errors.push(DraftFieldError {
                    field,
                    message: format!(
                        "Enter milliseconds between {} and {}",
                        store::MIN_TIMEOUT_MS,
                        store::MAX_TIMEOUT_MS
                    ),
                });
                None
            }
        }
    }
}

/// Map a store validation error onto the wizard field that owns it.
fn draft_error(error: &store::Error, fallback: DraftField) -> DraftFieldError {
    let field = error.field().map_or(fallback, draft_field);
    let message = match error {
        store::Error::Usage { message, .. }
        | store::Error::Invalid { message, .. }
        | store::Error::Conflict { message, .. }
        | store::Error::Unsafe { message, .. } => message.clone(),
        other => other.to_string(),
    };
    DraftFieldError { field, message }
}

fn draft_field(field: &str) -> DraftField {
    match field {
        "name" => DraftField::Name,
        "command" | "transport" => DraftField::Command,
        "args" => DraftField::Args,
        "env" => DraftField::Env,
        "url" => DraftField::Url,
        "auth" => DraftField::Auth,
        "protocol" => DraftField::Protocol,
        "startup_timeout_ms" => DraftField::StartupTimeout,
        "call_timeout_ms" => DraftField::CallTimeout,
        "allow_tools" => DraftField::AllowTools,
        "enabled" => DraftField::Enabled,
        _ => DraftField::Name,
    }
}

/// Field a validation error refers to, so the wizard can stay on the page that
/// owns it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DraftField {
    Name,
    Command,
    Args,
    Env,
    Url,
    Auth,
    Protocol,
    StartupTimeout,
    CallTimeout,
    AllowTools,
    Enabled,
}

/// Safe, field-scoped English validation error.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DraftFieldError {
    pub field: DraftField,
    pub message: String,
}

/// Opaque handle to the exact file snapshot a draft was started from. The
/// backend issues it in [`McpBackend::draft`] and compares it under the
/// cooperating lock when saving, so a concurrent edit is a conflict rather
/// than a silent overwrite.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct BaselineToken(pub u64);

/// A draft plus the snapshot it started from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DraftSession {
    pub draft: McpDraft,
    pub baseline: BaselineToken,
    /// True when the draft edits an existing entry (rename is remove + add).
    pub existing: bool,
}

/// Outcome of a save attempt.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SaveError {
    /// The file changed (or appeared/disappeared) since the draft started.
    Conflict,
    Invalid(Vec<DraftFieldError>),
    Failed(String),
}

/// Observable state of one server. Health reasons are already sanitized.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ServerState {
    Disabled,
    Untrusted,
    MissingCredential { source: String },
    Discovering,
    Ready { tools: usize },
    Failed { reason: String },
}

impl ServerState {
    /// Short label shown on the server list row.
    pub fn label(&self) -> String {
        match self {
            Self::Disabled => "disabled".to_owned(),
            Self::Untrusted => "untrusted".to_owned(),
            Self::MissingCredential { source } => format!("missing {source}"),
            Self::Discovering => "discovering…".to_owned(),
            Self::Ready { tools } => format!(
                "ready · {tools} {}",
                if *tools == 1 { "tool" } else { "tools" }
            ),
            Self::Failed { reason } => format!("failed · {reason}"),
        }
    }
}

/// What native sign-in (if any) an entry requires. Derived from the exact
/// reviewed configuration, never from a token or secret value.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LoginMode {
    NotAvailable,
    /// HTTP `auth = { kind = "stored" }`: a pasted bearer token.
    StoredToken,
    /// HTTP `auth = { kind = "oauth" }`: browser sign-in.
    OAuth {
        client_id: Option<String>,
    },
    /// stdio child variables bound to `@stored`, in name order.
    StoredChildren(Vec<String>),
}

impl LoginMode {
    /// True when this entry can sign in natively.
    pub fn needs_login(&self) -> bool {
        !matches!(self, Self::NotAvailable)
    }

    /// Short method description for notes and next-step hints.
    pub fn method_label(&self) -> String {
        match self {
            Self::NotAvailable => String::new(),
            Self::StoredToken => "saved token".to_owned(),
            Self::OAuth { .. } => "OAuth (browser)".to_owned(),
            Self::StoredChildren(children) if children.len() == 1 => {
                format!("stored secret for {}", children[0])
            }
            Self::StoredChildren(children) => format!("{} stored secrets", children.len()),
        }
    }
}

/// Saved-credential state of one entry. Never carries a secret value.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LoginState {
    NotRequired,
    /// The background status worker has not answered yet.
    Checking,
    NotSignedIn,
    SignedIn {
        expires_at: Option<u64>,
    },
    Expired,
    Unavailable {
        reason: String,
    },
}

impl LoginState {
    /// Short label shown in list and action notes; empty when not applicable.
    pub fn label(&self) -> String {
        match self {
            Self::NotRequired | Self::Checking => String::new(),
            Self::NotSignedIn => "not signed in".to_owned(),
            Self::SignedIn { .. } => "signed in".to_owned(),
            Self::Expired => "signed-in token expired".to_owned(),
            Self::Unavailable { .. } => "credentials unavailable".to_owned(),
        }
    }

    /// Full safe reason when saved credentials cannot be checked.
    pub fn reason(&self) -> Option<&str> {
        match self {
            Self::Unavailable { reason } => Some(reason),
            _ => None,
        }
    }

    /// True when a saved credential exists and can be removed.
    pub fn signed_in(&self) -> bool {
        matches!(self, Self::SignedIn { .. } | Self::Expired)
    }
}

/// Background OAuth sign-in progress for one server. Display lines and the
/// browser URL are already safe text; tokens never pass through here.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OAuthView {
    /// True while the sign-in worker is running.
    pub pending: bool,
    /// Authorization URL offered as a browser fallback, when known.
    pub url: Option<String>,
    /// Safe display lines emitted by the flow (bounded).
    pub lines: Vec<String>,
    /// Outcome once finished; cleared when taken.
    pub outcome: Option<Result<(), String>>,
}

/// One row of the server list: safe display fields only.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ServerSummary {
    pub name: String,
    pub transport: Transport,
    pub auth: String,
    pub state: ServerState,
    /// Last safe outcome text, e.g. `Connected · 4 tools`.
    pub note: Option<String>,
    /// Native sign-in method for the reviewed configuration.
    pub login_mode: LoginMode,
    /// Saved-credential state; checked off the render thread.
    pub login: LoginState,
    /// Per-child state for stdio `@stored` bindings, in name order.
    pub children: Vec<(String, bool)>,
}

impl ServerSummary {
    /// Note column shown on the list row: state first, then the extra note.
    pub fn row_note(&self) -> String {
        let mut note = self.state.label();
        if let Some(extra) = &self.note
            && !extra.is_empty()
            && *extra != note
        {
            note.push_str(" · ");
            note.push_str(extra);
        }
        note
    }

    /// Login state label for the list row, when the entry can sign in.
    pub fn login_label(&self) -> Option<String> {
        if !self.login_mode.needs_login() {
            return None;
        }
        let label = self.login.label();
        (!label.is_empty()).then_some(label)
    }

    /// Full list row note: transport, state, then login state.
    pub fn list_note(&self) -> String {
        let mut note = format!("{} · {}", self.transport.label(), self.row_note());
        if let Some(login) = self.login_label() {
            note.push_str(" · ");
            note.push_str(&login);
        }
        note
    }
}

/// A pending single-use approval the UI must show. The manager denies it on
/// timeout, revocation or loss of the UI.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ApprovalView {
    pub id: u64,
    pub server: String,
    pub tool: String,
    pub alias: String,
    /// Exact destination, e.g. `https://docs.example.org/mcp` or a stdio path.
    pub destination: String,
    pub generation: u64,
    /// Reviewable, sanitized arguments (bounded, already safe to render).
    pub arguments: String,
    pub deadline: Instant,
}

impl ApprovalView {
    /// Whole seconds left before the manager denies the request.
    pub fn remaining_secs(&self, now: Instant) -> u64 {
        self.deadline.saturating_duration_since(now).as_secs()
    }
}

/// A committed management change the host must apply to the session runtime.
/// Separate from the provider `Config` save path.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum McpChange {
    /// mcp.toml changed (save, enable/disable, remove) or a reload was asked
    /// for: reconcile the configuration without granting trust.
    Reload,
}

/// UI-facing MCP backend. Implemented by the runtime manager (and by
/// [`FakeMcp`] in tests). All methods must return promptly: probes and
/// discovery run on the backend's own worker and surface through
/// [`McpBackend::revision`] plus [`McpBackend::servers`].
pub trait McpBackend: Send + Sync {
    /// Monotonic counter bumped on any observable change (server state, saved
    /// configuration, pending approval).
    fn revision(&self) -> u64;

    /// Servers sorted by name. Never performs I/O or starts a process.
    fn servers(&self) -> Vec<ServerSummary>;

    /// Destination shown on the review page, e.g. `~/.config/nexi-agent/mcp.toml`.
    fn config_path(&self) -> String;

    /// Safe load/validation error for the configuration file when the last
    /// observation failed. The server list stays empty while this is set, so
    /// the wizard shows this message instead of claiming nothing is configured.
    fn config_error(&self) -> Option<String> {
        None
    }

    /// Load the draft for `name`, or a fresh-server draft when `None`.
    fn draft(&self, name: Option<&str>) -> Result<DraftSession, String>;

    /// Validate every field of `draft`; English messages only.
    fn validate(&self, draft: &McpDraft) -> Vec<DraftFieldError>;

    /// Commit the draft against its baseline. Never overwrites a changed file.
    fn save(&self, session: &DraftSession) -> Result<(), SaveError>;

    /// Patch only the `enabled` flag of a committed entry.
    fn set_enabled(&self, name: &str, enabled: bool) -> Result<(), String>;

    /// Delete exactly this entry.
    fn remove(&self, name: &str) -> Result<(), String>;

    /// Reconcile the file without granting trust or starting anything.
    fn reload(&self) -> Result<(), String>;

    /// Explicit trust for a saved server plus discovery. Safe to call when the
    /// server is already trusted (`Ready` re-discovers or reports the reason).
    fn connect(&self, name: &str) -> Result<(), String>;

    /// Probe the committed configuration; never calls a tool or grants trust.
    fn test(&self, name: &str) -> Result<(), String>;

    /// Head of the single queued approval, if any.
    fn approval(&self) -> Option<ApprovalView>;

    /// Single-use decision. Returns `false` when the id is no longer pending
    /// (already decided, expired or revoked).
    fn decide(&self, id: u64, approve: bool) -> bool;

    /// Whether a probe/discovery or background sign-in will change state.
    fn busy(&self) -> bool;

    /// Store a pasted bearer token for HTTP `Auth::Stored`. Blocks on the OS
    /// credential store, so callers run it on a worker thread. The token is
    /// never echoed, cached or placed in a draft.
    fn login_stored(&self, _name: &str, _token: String) -> Result<(), String> {
        Err("Saved-token sign-in is not available".to_owned())
    }

    /// Store one secret for a stdio `@stored` child binding. Blocks; callers
    /// run it on a worker thread.
    fn login_child(&self, _name: &str, _child: &str, _token: String) -> Result<(), String> {
        Err("Stored-secret sign-in is not available".to_owned())
    }

    /// Start a background OAuth sign-in. Returns promptly; progress and the
    /// browser URL surface through [`McpBackend::oauth_view`].
    fn oauth_start(&self, _name: &str) -> Result<(), String> {
        Err("Browser sign-in is not available".to_owned())
    }

    /// Current OAuth view for `name`, if a run is pending or its outcome has
    /// not been taken yet.
    fn oauth_view(&self, _name: &str) -> Option<OAuthView> {
        None
    }

    /// Ask the background OAuth sign-in for `name` to stop. Cancellation
    /// writes no credential.
    fn oauth_cancel(&self, _name: &str) {}

    /// Take the finished OAuth outcome exactly once. Returns `None` while the
    /// run is still pending or when nothing ran.
    fn oauth_take(&self, _name: &str) -> Option<Result<(), String>> {
        None
    }

    /// Remove saved credentials for exactly this entry. Idempotent; never
    /// touches `mcp.toml`.
    fn logout(&self, _name: &str) -> Result<(), String> {
        Err("Sign-out is not available".to_owned())
    }
}

/// Shared handle installed in [`crate::chat::Chat`].
pub type McpHandle = Arc<dyn McpBackend>;

/// Concrete backend installed by [`crate::chat::Chat::attach_mcp`]: drafts,
/// validation and persistence go through the shared [`store::Store`]; trust,
/// discovery, runtime state, admission and single-use approvals stay in the
/// session's manager [`crate::mcp::manager::Handle`]. No rule is re-implemented
/// here.
/// Exact file snapshot a draft or confirmation was opened against.
struct Baseline {
    generation: u64,
    /// Server the baseline belongs to; `None` for a new-entry draft.
    name: Option<String>,
    snapshot: store::Snapshot,
}

/// Cached login view of one configured server.
#[derive(Clone, Debug, Default)]
struct LoginCache {
    state: Option<LoginState>,
    children: Vec<(String, bool)>,
}

/// One name and exact config entry handed to the status worker.
type LoginSnapshot = Vec<(String, store::Server)>;
type StatusSender = std::sync::mpsc::Sender<LoginSnapshot>;

const MAX_PROGRESS_LINES: usize = 12;
const MAX_PROGRESS_LINE_CHARS: usize = 512;

/// One background OAuth sign-in, bound to the exact reviewed entry.
struct OAuthRun {
    /// Exact entry the sign-in started against; a config change cancels it.
    server: store::Server,
    cancel: Arc<std::sync::atomic::AtomicBool>,
    state: Arc<std::sync::Mutex<OAuthRunState>>,
}

#[derive(Default)]
struct OAuthRunState {
    finished: bool,
    /// Set when mcp.toml changed while the run was pending: discard the result.
    stale: bool,
    url: Option<String>,
    lines: Vec<String>,
    outcome: Option<Result<(), String>>,
}

/// Single-flight guard for blocking credential writes.
struct LoginGuard {
    set: Arc<std::sync::Mutex<std::collections::BTreeSet<String>>>,
    key: String,
}

impl LoginGuard {
    fn acquire(
        set: &Arc<std::sync::Mutex<std::collections::BTreeSet<String>>>,
        key: String,
        name: &str,
    ) -> Result<Self, String> {
        let mut guard = set.lock().unwrap();
        if !guard.insert(key.clone()) {
            return Err(format!("Sign-in is already in progress for {name}"));
        }
        Ok(Self {
            set: set.clone(),
            key,
        })
    }
}

impl Drop for LoginGuard {
    fn drop(&mut self) {
        self.set.lock().unwrap().remove(&self.key);
    }
}

fn sanitize_progress(text: &str) -> String {
    text.chars()
        .filter(|ch| !ch.is_control())
        .take(MAX_PROGRESS_LINE_CHARS)
        .collect::<String>()
        .trim()
        .to_owned()
}

/// Fallback browser URL: only a line that itself starts with `http(s)://` counts.
/// `Resource:` and `Issuer:` lines also contain URLs and must never become the
/// fallback link, so labelled URLs are ignored here.
fn extract_url(line: &str) -> Option<String> {
    let trimmed = line.trim();
    if !(trimmed.starts_with("https://") || trimmed.starts_with("http://")) {
        return None;
    }
    let token = trimmed.split_whitespace().next()?;
    Some(
        token
            .trim_matches(|ch: char| matches!(ch, '<' | '>' | '"' | '\'' | '(' | ')'))
            .to_owned(),
    )
}

fn start_status_worker(
    cache: Arc<std::sync::Mutex<std::collections::BTreeMap<String, LoginCache>>>,
    revision: Arc<std::sync::atomic::AtomicU64>,
) -> StatusSender {
    let (sender, receiver) = std::sync::mpsc::channel::<LoginSnapshot>();
    std::thread::spawn(move || {
        while let Ok(mut snapshot) = receiver.recv() {
            while let Ok(newer) = receiver.try_recv() {
                snapshot = newer;
            }
            let mut next = std::collections::BTreeMap::new();
            for (name, server) in &snapshot {
                next.insert(name.clone(), compute_login(name, server));
            }
            *cache.lock().unwrap() = next;
            revision.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
    });
    sender
}

/// True when replacing `old` with `new` orphans HTTP credentials bound to
/// the previous auth kind, client ID or URL.
fn http_credentials_orphaned(old: &store::Server, new: &store::Server) -> bool {
    match (old.http(), new.http()) {
        (Some(old), Some(new)) => old.auth != new.auth || old.url != new.url,
        (Some(_), None) => true,
        _ => false,
    }
}

/// True when replacing a stdio entry with HTTP orphans stored child secrets.
fn stdio_credentials_orphaned(old: &store::Server, new: &store::Server) -> bool {
    old.stdio().is_some() && new.http().is_some()
}
/// Read the saved-credential state of one entry. Blocking (OS keyring), so it
/// runs only on the status worker thread.
fn compute_login(name: &str, server: &store::Server) -> LoginCache {
    match &server.transport {
        store::Transport::Stdio(stdio) => {
            let children = crate::mcp::childkey::stored_children(&stdio.env);
            if children.is_empty() {
                return LoginCache {
                    state: Some(LoginState::NotRequired),
                    children: Vec::new(),
                };
            }
            let mut states = Vec::with_capacity(children.len());
            let mut unavailable = false;
            for child in &children {
                match crate::mcp::childkey::status(name, stdio, child) {
                    crate::mcp::childkey::StoredStatus::Present => {
                        states.push((child.clone(), true));
                    }
                    crate::mcp::childkey::StoredStatus::Missing
                    | crate::mcp::childkey::StoredStatus::Invalid => {
                        states.push((child.clone(), false));
                    }
                    crate::mcp::childkey::StoredStatus::Unavailable => {
                        states.push((child.clone(), false));
                        unavailable = true;
                    }
                }
            }
            let state = if unavailable {
                LoginState::Unavailable {
                    reason: "OS credential store is unavailable".to_owned(),
                }
            } else if states.iter().all(|(_, present)| *present) {
                LoginState::SignedIn { expires_at: None }
            } else {
                LoginState::NotSignedIn
            };
            LoginCache {
                state: Some(state),
                children: states,
            }
        }
        store::Transport::Http(_) => {
            if !McpDraft::login_mode_of(server).needs_login() {
                return LoginCache {
                    state: Some(LoginState::NotRequired),
                    children: Vec::new(),
                };
            }
            let state = match crate::mcp::auth::status(name, server) {
                crate::mcp::auth::Status::SignedIn { expires_at } => {
                    LoginState::SignedIn { expires_at }
                }
                crate::mcp::auth::Status::NotSignedIn => LoginState::NotSignedIn,
                crate::mcp::auth::Status::Expired => LoginState::Expired,
                crate::mcp::auth::Status::Unavailable { reason } => {
                    LoginState::Unavailable { reason }
                }
                crate::mcp::auth::Status::Anonymous | crate::mcp::auth::Status::Env { .. } => {
                    LoginState::NotRequired
                }
            };
            LoginCache {
                state: Some(state),
                children: Vec::new(),
            }
        }
    }
}

pub struct Backend {
    handle: crate::mcp::manager::Handle,
    store: Option<store::Store>,
    store_error: Option<String>,
    /// Last observed configuration, kept for cheap list rendering.
    snapshot: std::sync::Mutex<Option<store::Snapshot>>,
    /// Last safe load/validation failure, cleared by a successful load.
    config_error: std::sync::Mutex<Option<String>>,
    /// One reviewed baseline: the composer is exclusive, so there is never more
    /// than one open draft or confirmation. Mutations commit against it, so a
    /// concurrent edit becomes a conflict instead of touching a replacement
    /// entry.
    baseline: std::sync::Mutex<Option<Baseline>>,
    local_revision: Arc<std::sync::atomic::AtomicU64>,
    handle_revision: std::sync::atomic::AtomicU64,
    /// Saved-credential state filled by the status worker.
    login_cache: Arc<std::sync::Mutex<std::collections::BTreeMap<String, LoginCache>>>,
    /// Coalescing queue to the single status worker.
    status_tx: std::sync::Mutex<Option<StatusSender>>,
    /// Background OAuth sign-ins keyed by server name.
    oauth_runs: Arc<std::sync::Mutex<std::collections::BTreeMap<String, OAuthRun>>>,
    /// Single-flight guards for blocking credential writes.
    active_logins: Arc<std::sync::Mutex<std::collections::BTreeSet<String>>>,
}

impl Backend {
    /// Wrap the session's manager handle and the shared configuration store.
    pub fn new(handle: crate::mcp::manager::Handle) -> Self {
        let (store, store_error) = match store::default_path() {
            Ok(path) => (Some(store::Store::new(path)), None),
            Err(error) => (None, Some(error.to_string())),
        };
        let backend = Self {
            handle,
            store,
            store_error,
            snapshot: std::sync::Mutex::new(None),
            config_error: std::sync::Mutex::new(None),
            baseline: std::sync::Mutex::new(None),
            local_revision: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            handle_revision: std::sync::atomic::AtomicU64::new(u64::MAX),
            login_cache: Arc::new(std::sync::Mutex::new(std::collections::BTreeMap::new())),
            status_tx: std::sync::Mutex::new(None),
            oauth_runs: Arc::new(std::sync::Mutex::new(std::collections::BTreeMap::new())),
            active_logins: Arc::new(std::sync::Mutex::new(std::collections::BTreeSet::new())),
        };
        backend.refresh();
        backend
    }

    /// Send the current entries to the status worker (never blocks the UI on
    /// the OS credential store).
    fn request_status_refresh(&self) {
        let entries: Vec<(String, store::Server)> = self
            .snapshot
            .lock()
            .unwrap()
            .as_ref()
            .map(|snapshot| {
                snapshot
                    .entries()
                    .map(|(name, server)| (name.to_owned(), server.clone()))
                    .collect()
            })
            .unwrap_or_default();
        let mut guard = self.status_tx.lock().unwrap();
        if guard.is_none() {
            *guard = Some(start_status_worker(
                self.login_cache.clone(),
                self.local_revision.clone(),
            ));
        }
        if let Some(sender) = guard.as_ref() {
            let _ = sender.send(entries);
        }
    }

    /// Cancel OAuth runs whose exact reviewed entry disappeared or changed.
    fn reconcile_oauth_runs(&self) {
        let snapshot = self.snapshot.lock().unwrap().clone();
        for (name, run) in self.oauth_runs.lock().unwrap().iter() {
            let current = snapshot.as_ref().and_then(|snapshot| snapshot.get(name));
            if current != Some(&run.server) {
                run.state.lock().unwrap().stale = true;
                run.cancel.store(true, std::sync::atomic::Ordering::SeqCst);
            }
        }
    }

    /// Reload the file and return the exact current configuration.
    fn current_snapshot(&self) -> Result<store::Snapshot, String> {
        let store = self.store()?;
        match store.load() {
            Ok(snapshot) => {
                *self.config_error.lock().unwrap() = None;
                *self.snapshot.lock().unwrap() = Some(snapshot.clone());
                Ok(snapshot)
            }
            Err(error) => {
                let message = error.to_string();
                *self.config_error.lock().unwrap() = Some(message.clone());
                Err(message)
            }
        }
    }

    /// Record the eager result of a credential write, then let the status
    /// worker re-check the exact store state.
    fn mark_login(&self, name: &str, state: LoginState) {
        {
            let mut cache = self.login_cache.lock().unwrap();
            cache.entry(name.to_owned()).or_default().state = Some(state);
        }
        self.local_revision
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.request_status_refresh();
    }

    fn mark_child_saved(&self, name: &str, child: &str) {
        {
            let mut cache = self.login_cache.lock().unwrap();
            let entry = cache.entry(name.to_owned()).or_default();
            if let Some(slot) = entry.children.iter_mut().find(|(item, _)| item == child) {
                slot.1 = true;
            } else {
                entry.children.push((child.to_owned(), true));
            }
            let all =
                !entry.children.is_empty() && entry.children.iter().all(|(_, present)| *present);
            entry.state = Some(if all {
                LoginState::SignedIn { expires_at: None }
            } else {
                LoginState::NotSignedIn
            });
        }
        self.local_revision
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.request_status_refresh();
    }

    fn store(&self) -> Result<&store::Store, String> {
        self.store.as_ref().ok_or_else(|| {
            self.store_error
                .clone()
                .unwrap_or_else(|| "MCP configuration is unavailable".to_owned())
        })
    }

    /// Remove stored stdio secrets for `name` before an entry or binding is
    /// removed. An unavailable credential store must not block an entry that
    /// has no `@stored` bindings; a stale index is still cleared best-effort.
    fn purge_stdio_secrets(&self, name: &str, server: &store::Server) -> Result<(), String> {
        let has_bindings = server
            .stdio()
            .is_some_and(|stdio| !crate::mcp::childkey::stored_children(&stdio.env).is_empty());
        match crate::mcp::childkey::purge(name) {
            Ok(_) => Ok(()),
            Err(error) => {
                let unavailable =
                    matches!(&error, crate::mcp::childkey::ChildKeyError::Unavailable(_))
                        || error
                            .to_string()
                            .starts_with("OS credential store is unavailable:");
                if !has_bindings && unavailable {
                    Ok(())
                } else {
                    Err(error.to_string())
                }
            }
        }
    }

    /// Re-read the configuration file into the cached list. An unreadable or
    /// invalid file clears the list instead of showing stale entries.
    fn refresh(&self) {
        let Ok(store) = self.store() else { return };
        let loaded = store.load();
        let mut cache = self.snapshot.lock().unwrap();
        let changed = match &loaded {
            Ok(snapshot) => cache.as_ref() != Some(snapshot),
            Err(_) => cache.is_some(),
        };
        *cache = loaded.as_ref().ok().cloned();
        drop(cache);
        *self.config_error.lock().unwrap() = loaded.err().map(|error| error.to_string());
        if changed {
            self.local_revision
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
        self.reconcile_oauth_runs();
        self.request_status_refresh();
    }

    /// Publish a freshly committed snapshot and ask the manager to reconcile.
    fn publish(&self, snapshot: store::Snapshot) {
        *self.snapshot.lock().unwrap() = Some(snapshot);
        *self.config_error.lock().unwrap() = None;
        self.local_revision
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.handle.reconcile();
        self.reconcile_oauth_runs();
        self.request_status_refresh();
    }

    /// Remember the snapshot the current draft or confirmation is based on.
    fn remember(&self, name: Option<&str>, snapshot: store::Snapshot) {
        *self.baseline.lock().unwrap() = Some(Baseline {
            generation: snapshot.generation(),
            name: name.map(str::to_owned),
            snapshot,
        });
    }

    fn clear_baseline(&self) {
        *self.baseline.lock().unwrap() = None;
    }

    /// Snapshot a mutation must commit against: the reviewed one when the
    /// confirmation was opened for this exact server, otherwise the last
    /// observed configuration.
    fn reviewed(&self, name: &str) -> Result<store::Snapshot, String> {
        if let Some(baseline) = self.baseline.lock().unwrap().as_ref()
            && baseline.name.as_deref() == Some(name)
        {
            return Ok(baseline.snapshot.clone());
        }
        self.snapshot
            .lock()
            .unwrap()
            .clone()
            .ok_or_else(|| "MCP configuration is unavailable".to_owned())
    }

    /// Exact entry the user reviewed: the confirmation baseline when one was
    /// captured for this server, otherwise the entry the list currently shows.
    fn reviewed_server(&self, name: &str) -> Result<store::Server, String> {
        if let Some(baseline) = self.baseline.lock().unwrap().as_ref()
            && baseline.name.as_deref() == Some(name)
            && let Some(server) = baseline.snapshot.get(name)
        {
            return Ok(server.clone());
        }
        self.snapshot
            .lock()
            .unwrap()
            .as_ref()
            .and_then(|snapshot| snapshot.get(name))
            .cloned()
            .ok_or_else(|| format!("Unknown server: {name}"))
    }

    /// Commit one operation against the reviewed baseline under the store lock.
    fn commit_reviewed(&self, name: &str, operation: store::Operation) -> Result<(), String> {
        let store = self.store()?;
        let baseline = self.reviewed(name)?;
        match store.commit(Some(&baseline), operation) {
            Ok(snapshot) => {
                self.clear_baseline();
                self.publish(snapshot);
                Ok(())
            }
            Err(store::Error::Conflict { .. }) => {
                Err("configuration changed on disk; reload and retry".to_owned())
            }
            Err(error) => Err(error.to_string()),
        }
    }

    /// Last probe outcome for a row, if one ran this session.
    fn test_note(&self, name: &str) -> Option<String> {
        self.handle.last_test(name).map(|result| match result {
            Ok(tools) => format!(
                "probe · {tools} {}",
                if tools == 1 { "tool" } else { "tools" }
            ),
            Err(reason) => format!("probe failed · {reason}"),
        })
    }

    fn state_of(&self, name: &str, server: &store::Server) -> ServerState {
        if !server.enabled {
            return ServerState::Disabled;
        }
        match self.handle.state(name) {
            crate::mcp::manager::RuntimeState::Disabled => ServerState::Disabled,
            crate::mcp::manager::RuntimeState::Untrusted => ServerState::Untrusted,
            crate::mcp::manager::RuntimeState::MissingCredential { source } => {
                ServerState::MissingCredential { source }
            }
            crate::mcp::manager::RuntimeState::Discovering => ServerState::Discovering,
            crate::mcp::manager::RuntimeState::Ready { tools } => ServerState::Ready { tools },
            crate::mcp::manager::RuntimeState::Failed { reason } => ServerState::Failed { reason },
        }
    }
}

impl McpBackend for Backend {
    fn revision(&self) -> u64 {
        let current = self.handle.revision();
        let previous = self
            .handle_revision
            .swap(current, std::sync::atomic::Ordering::SeqCst);
        if current != previous {
            self.refresh();
        }
        current.wrapping_add(
            self.local_revision
                .load(std::sync::atomic::Ordering::SeqCst),
        )
    }

    fn servers(&self) -> Vec<ServerSummary> {
        let snapshot = self.snapshot.lock().unwrap().clone();
        let Some(snapshot) = snapshot else {
            return Vec::new();
        };
        let cache = self.login_cache.lock().unwrap().clone();
        snapshot
            .entries()
            .map(|(name, server)| {
                let login_mode = McpDraft::login_mode_of(server);
                let cached = cache.get(name);
                let login = if login_mode.needs_login() {
                    cached
                        .and_then(|entry| entry.state.clone())
                        .unwrap_or(LoginState::Checking)
                } else {
                    LoginState::NotRequired
                };
                let children = match &login_mode {
                    LoginMode::StoredChildren(names) => names
                        .iter()
                        .map(|child| {
                            let present = cached
                                .and_then(|entry| {
                                    entry.children.iter().find(|(item, _)| item == child)
                                })
                                .is_some_and(|(_, present)| *present);
                            (child.clone(), present)
                        })
                        .collect(),
                    _ => Vec::new(),
                };
                ServerSummary {
                    name: name.to_owned(),
                    transport: McpDraft::kind_of(server),
                    auth: McpDraft::auth_label(server),
                    state: self.state_of(name, server),
                    note: self.test_note(name),
                    login_mode,
                    login,
                    children,
                }
            })
            .collect()
    }

    fn config_path(&self) -> String {
        self.store.as_ref().map_or_else(
            || "mcp.toml".to_owned(),
            |store| store.path().display().to_string(),
        )
    }

    fn config_error(&self) -> Option<String> {
        if let Some(error) = &self.store_error {
            return Some(error.clone());
        }
        self.config_error.lock().unwrap().clone()
    }

    fn draft(&self, name: Option<&str>) -> Result<DraftSession, String> {
        let store = self.store()?;
        let snapshot = match store.load() {
            Ok(snapshot) => {
                *self.config_error.lock().unwrap() = None;
                snapshot
            }
            Err(error) => {
                let message = error.to_string();
                *self.config_error.lock().unwrap() = Some(message.clone());
                return Err(message);
            }
        };
        let (draft, existing) = match name {
            Some(name) => {
                let server = snapshot
                    .get(name)
                    .ok_or_else(|| format!("Unknown server: {name}"))?;
                (McpDraft::from_server(name, server), true)
            }
            None => (McpDraft::new(""), false),
        };
        let baseline = BaselineToken(snapshot.generation());
        self.remember(name, snapshot.clone());
        *self.snapshot.lock().unwrap() = Some(snapshot);
        self.local_revision
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(DraftSession {
            draft,
            baseline,
            existing,
        })
    }

    fn validate(&self, draft: &McpDraft) -> Vec<DraftFieldError> {
        match draft.operation(false) {
            Ok(_) => Vec::new(),
            Err(errors) => errors,
        }
    }

    fn save(&self, session: &DraftSession) -> Result<(), SaveError> {
        let operation = session
            .draft
            .operation(session.existing)
            .map_err(SaveError::Invalid)?;
        let store = self.store().map_err(SaveError::Failed)?;
        let baseline = self.baseline.lock().unwrap().as_ref().and_then(|baseline| {
            (baseline.generation == session.baseline.0).then(|| baseline.snapshot.clone())
        });
        let Some(baseline) = baseline else {
            return Err(SaveError::Conflict);
        };
        if let Some(old) = baseline.get(&session.draft.name)
            && let store::Operation::Replace { server: new, .. } = &operation
        {
            if http_credentials_orphaned(old, new) {
                self.oauth_cancel(&session.draft.name);
                crate::mcp::auth::purge_at(store.path(), &session.draft.name)
                    .map_err(SaveError::Failed)?;
            } else if stdio_credentials_orphaned(old, new) {
                self.purge_stdio_secrets(&session.draft.name, old)
                    .map_err(SaveError::Failed)?;
            }
        }
        match store.commit(Some(&baseline), operation) {
            Ok(snapshot) => {
                self.clear_baseline();
                self.publish(snapshot);
                Ok(())
            }
            Err(store::Error::Conflict { .. }) => Err(SaveError::Conflict),
            Err(
                error @ (store::Error::Usage { .. }
                | store::Error::NotFound { .. }
                | store::Error::AlreadyExists { .. }),
            ) => Err(SaveError::Invalid(vec![draft_error(
                &error,
                DraftField::Name,
            )])),
            Err(error) => Err(SaveError::Failed(error.to_string())),
        }
    }

    fn set_enabled(&self, name: &str, enabled: bool) -> Result<(), String> {
        let operation = if enabled {
            store::Operation::Enable {
                name: name.to_owned(),
            }
        } else {
            store::Operation::Disable {
                name: name.to_owned(),
            }
        };
        self.commit_reviewed(name, operation)
    }

    fn remove(&self, name: &str) -> Result<(), String> {
        let store = self.store()?;
        let snapshot = self.reviewed(name)?;
        if let Some(server) = snapshot.get(name) {
            if server.http().is_some() {
                self.oauth_cancel(name);
                crate::mcp::auth::purge_at(store.path(), name)?;
            } else if server.stdio().is_some() {
                self.purge_stdio_secrets(name, server)?;
            }
        }
        self.commit_reviewed(
            name,
            store::Operation::Remove {
                name: name.to_owned(),
            },
        )
    }

    fn reload(&self) -> Result<(), String> {
        let store = self.store()?;
        let snapshot = match store.load() {
            Ok(snapshot) => {
                *self.config_error.lock().unwrap() = None;
                snapshot
            }
            Err(error) => {
                let message = error.to_string();
                *self.config_error.lock().unwrap() = Some(message.clone());
                return Err(message);
            }
        };
        self.clear_baseline();
        self.publish(snapshot);
        Ok(())
    }

    fn connect(&self, name: &str) -> Result<(), String> {
        let reviewed = self.reviewed_server(name)?;
        self.handle.connect_reviewed(name, &reviewed)
    }

    fn test(&self, name: &str) -> Result<(), String> {
        let reviewed = self.reviewed_server(name)?;
        self.handle.test_reviewed(name, &reviewed)
    }

    fn approval(&self) -> Option<ApprovalView> {
        self.handle.approval().map(|request| ApprovalView {
            id: request.id,
            server: request.server,
            tool: request.tool,
            alias: request.alias,
            destination: request.destination,
            generation: request.generation,
            arguments: request.arguments,
            deadline: request.deadline,
        })
    }

    fn decide(&self, id: u64, approve: bool) -> bool {
        self.handle.decide(id, approve)
    }

    fn login_stored(&self, name: &str, token: String) -> Result<(), String> {
        let _guard = LoginGuard::acquire(&self.active_logins, format!("stored:{name}"), name)?;
        let snapshot = self.current_snapshot()?;
        let server = snapshot
            .get(name)
            .ok_or_else(|| format!("Unknown server: {name}"))?;
        if McpDraft::login_mode_of(server) != LoginMode::StoredToken {
            return Err(format!("{name} does not use a saved token"));
        }
        let mut present = |_line: &str| {};
        let cancel = std::sync::atomic::AtomicBool::new(false);
        crate::mcp::auth::login(name, Some(token), &mut present, &cancel)?;
        self.mark_login(name, LoginState::SignedIn { expires_at: None });
        Ok(())
    }

    fn login_child(&self, name: &str, child: &str, token: String) -> Result<(), String> {
        let _guard =
            LoginGuard::acquire(&self.active_logins, format!("child:{name}:{child}"), name)?;
        let snapshot = self.current_snapshot()?;
        let server = snapshot
            .get(name)
            .ok_or_else(|| format!("Unknown server: {name}"))?;
        let store::Transport::Stdio(stdio) = &server.transport else {
            return Err(format!("{name} does not use stored secrets"));
        };
        let target = crate::mcp::childkey::target_child(&stdio.env, Some(child))
            .map_err(|error| error.to_string())?;
        if target != child {
            return Err(format!("{child} is not an @stored binding"));
        }
        crate::mcp::childkey::save(name, stdio, child, &token)
            .map_err(|error| error.to_string())?;
        self.mark_child_saved(name, child);
        Ok(())
    }

    fn oauth_start(&self, name: &str) -> Result<(), String> {
        let snapshot = self.current_snapshot()?;
        let server = snapshot
            .get(name)
            .cloned()
            .ok_or_else(|| format!("Unknown server: {name}"))?;
        if !matches!(McpDraft::login_mode_of(&server), LoginMode::OAuth { .. }) {
            return Err(format!("{name} does not use browser sign-in"));
        }
        let cancel = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let state = Arc::new(std::sync::Mutex::new(OAuthRunState::default()));
        {
            let mut runs = self.oauth_runs.lock().unwrap();
            // A second browser sign-in supersedes any run still pending for
            // the same server: cancel it and bind the view to the new run.
            if let Some(existing) = runs.get(name) {
                existing
                    .cancel
                    .store(true, std::sync::atomic::Ordering::SeqCst);
            }
            runs.insert(
                name.to_owned(),
                OAuthRun {
                    server,
                    cancel: cancel.clone(),
                    state: state.clone(),
                },
            );
        }
        let run_name = name.to_owned();
        let revision = self.local_revision.clone();
        std::thread::spawn(move || {
            let mut present = |line: &str| {
                let safe = sanitize_progress(line);
                if safe.is_empty() {
                    return;
                }
                {
                    let mut guard = state.lock().unwrap();
                    if let Some(url) = extract_url(&safe) {
                        guard.url = Some(url);
                    }
                    if guard.lines.len() < MAX_PROGRESS_LINES {
                        guard.lines.push(safe);
                    }
                }
                revision.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            };
            let result = crate::mcp::auth::login(&run_name, None, &mut present, &cancel);
            {
                let mut guard = state.lock().unwrap();
                guard.finished = true;
                guard.outcome = Some(if guard.stale {
                    Err("sign-in cancelled: server configuration changed".to_owned())
                } else {
                    result
                });
            }
            revision.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        });
        Ok(())
    }

    fn oauth_view(&self, name: &str) -> Option<OAuthView> {
        let runs = self.oauth_runs.lock().unwrap();
        let run = runs.get(name)?;
        let state = run.state.lock().unwrap();
        Some(OAuthView {
            pending: !state.finished,
            url: state.url.clone(),
            lines: state.lines.clone(),
            outcome: if state.finished {
                state.outcome.clone()
            } else {
                None
            },
        })
    }

    fn oauth_cancel(&self, name: &str) {
        if let Some(run) = self.oauth_runs.lock().unwrap().get(name) {
            run.cancel.store(true, std::sync::atomic::Ordering::SeqCst);
        }
    }

    fn oauth_take(&self, name: &str) -> Option<Result<(), String>> {
        let mut runs = self.oauth_runs.lock().unwrap();
        let finished = runs
            .get(name)
            .is_some_and(|run| run.state.lock().unwrap().finished);
        if !finished {
            return None;
        }
        let run = runs.remove(name)?;
        run.state.lock().unwrap().outcome.clone()
    }

    fn logout(&self, name: &str) -> Result<(), String> {
        let _guard = LoginGuard::acquire(&self.active_logins, format!("logout:{name}"), name)?;
        let snapshot = self.current_snapshot()?;
        let server = snapshot
            .get(name)
            .ok_or_else(|| format!("Unknown server: {name}"))?;
        let mode = McpDraft::login_mode_of(server);
        match &server.transport {
            store::Transport::Http(_) => {
                if !matches!(mode, LoginMode::StoredToken | LoginMode::OAuth { .. }) {
                    return Err(format!("{name} does not use a saved sign-in"));
                }
                self.oauth_cancel(name);
                let result = crate::mcp::auth::logout(name);
                let signed_out = result.is_ok()
                    || result
                        .as_ref()
                        .err()
                        .is_some_and(|message| message.starts_with("signed out locally;"));
                if signed_out {
                    self.mark_login(name, LoginState::NotSignedIn);
                }
                result
            }
            store::Transport::Stdio(stdio) => {
                if !matches!(mode, LoginMode::StoredChildren(_)) {
                    return Err(format!("{name} does not use stored secrets"));
                }
                crate::mcp::childkey::logout(name, stdio).map_err(|error| error.to_string())?;
                self.mark_login(name, LoginState::NotSignedIn);
                Ok(())
            }
        }
    }

    fn busy(&self) -> bool {
        if self.handle.busy() {
            return true;
        }
        self.oauth_runs.lock().unwrap().values().any(|run| {
            !run.state.lock().unwrap().finished
                && !run.cancel.load(std::sync::atomic::Ordering::SeqCst)
        })
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::sync::Mutex;

    #[test]
    fn deep_links_accept_only_exact_names_and_shapes() {
        assert_eq!(parse_deep_link(""), Ok(DeepLink::List));
        assert_eq!(parse_deep_link("   "), Ok(DeepLink::List));
        assert_eq!(parse_deep_link(" list"), Ok(DeepLink::List));
        assert_eq!(parse_deep_link(" reload"), Ok(DeepLink::Reload));
        assert_eq!(parse_deep_link(" add"), Ok(DeepLink::Add { name: None }));
        assert_eq!(
            parse_deep_link(" add docs-1_a"),
            Ok(DeepLink::Add {
                name: Some("docs-1_a".into())
            })
        );
        for (text, link) in [
            (" auth docs", DeepLink::Auth("docs".into())),
            (" login docs", DeepLink::Login("docs".into())),
            (" logout docs", DeepLink::Logout("docs".into())),
            (" enable docs", DeepLink::Enable("docs".into())),
            (" enable docs", DeepLink::Enable("docs".into())),
            (" disable docs", DeepLink::Disable("docs".into())),
            (" remove docs", DeepLink::Remove("docs".into())),
            (" test docs", DeepLink::Test("docs".into())),
        ] {
            assert_eq!(parse_deep_link(text), Ok(link), "{text}");
        }
    }

    #[test]
    fn deep_links_reject_extra_operands_unknown_verbs_and_bad_names() {
        for (text, expected) in [
            (" list docs", "Usage: /mcp list"),
            (" reload now", "Usage: /mcp reload"),
            (" add one two", "Usage: /mcp add [NAME]"),
            (" edit", "Usage: /mcp edit NAME"),
            (" edit docs extra", "Usage: /mcp edit NAME"),
            (" login", "Usage: /mcp login NAME"),
            (" login docs extra", "Usage: /mcp login NAME"),
            (" logout", "Usage: /mcp logout NAME"),
            (" logout docs extra", "Usage: /mcp logout NAME"),
            (" login https://x", NAME_USAGE),
            (" remove https://x", NAME_USAGE),
            (" edit ./x", NAME_USAGE),
            (" add D", NAME_USAGE),
            (" add docs\nremove docs", MULTILINE),
            (" frobnicate docs", USAGE),
            (" --flag", USAGE),
        ] {
            assert_eq!(parse_deep_link(text), Err(expected), "{text:?}");
        }
    }

    #[test]
    fn whole_draft_requires_the_exact_first_token() {
        assert_eq!(parse_command("/mcp"), Ok(DeepLink::List));
        assert_eq!(parse_command("  /mcp list"), Ok(DeepLink::List));
        assert_eq!(
            parse_command("/mcp edit docs"),
            Ok(DeepLink::Edit("docs".into()))
        );
        assert_eq!(
            parse_command("/mcp login docs"),
            Ok(DeepLink::Login("docs".into()))
        );
        assert_eq!(
            parse_command("/mcp logout docs"),
            Ok(DeepLink::Logout("docs".into()))
        );
        assert!(parse_command("/mcp login docs token").is_err());
        assert!(parse_command("/mcp\nlist").is_err());
        assert!(parse_command("hi /mcp").is_err());
        assert!(parse_command("/mcp add docs now").is_err());
        assert!(parse_command("/mcp remove docs\nmore").is_err());
        assert!(parse_command("/mcpx list").is_err());
    }

    #[test]
    fn names_match_the_file_contract() {
        for good in [
            "a",
            "docs",
            "docs-1",
            "my_server",
            "a0",
            &"a".repeat(32),
            // The file contract `[a-z][a-z0-9_-]{0,31}` permits a trailing
            // separator; the shared store enforces exactly that pattern.
            "docs-",
            "docs_",
        ] {
            assert!(valid_server_name(good), "{good}");
        }
        for bad in [
            "",
            "A",
            "1docs",
            "-docs",
            "docs.toml",
            "docs/x",
            "docs x",
            "d\u{00e9}",
            &"a".repeat(33),
        ] {
            assert!(!valid_server_name(bad), "{bad:?}");
        }
    }

    #[test]
    fn state_and_summary_labels_are_single_line_english() {
        assert_eq!(ServerState::Disabled.label(), "disabled");
        assert_eq!(ServerState::Untrusted.label(), "untrusted");
        assert_eq!(
            ServerState::MissingCredential {
                source: "DOCS_TOKEN".into()
            }
            .label(),
            "missing DOCS_TOKEN"
        );
        assert_eq!(ServerState::Discovering.label(), "discovering…");
        assert_eq!(ServerState::Ready { tools: 1 }.label(), "ready · 1 tool");
        assert_eq!(ServerState::Ready { tools: 3 }.label(), "ready · 3 tools");
        assert_eq!(
            ServerState::Failed {
                reason: "401 Unauthorized".into()
            }
            .label(),
            "failed · 401 Unauthorized"
        );
        let summary = ServerSummary {
            name: "docs".into(),
            transport: Transport::Http,
            auth: "Bearer token from DOCS_TOKEN".into(),
            state: ServerState::Ready { tools: 2 },
            note: Some("Connected · 2 tools".into()),
            login_mode: LoginMode::NotAvailable,
            login: LoginState::NotRequired,
            children: Vec::new(),
        };
        assert_eq!(summary.row_note(), "ready · 2 tools · Connected · 2 tools");
        assert_eq!(summary.login_label(), None);
        let plain = ServerSummary {
            note: Some("ready · 2 tools".into()),
            ..summary
        };
        assert_eq!(plain.row_note(), "ready · 2 tools");
        let signed = ServerSummary {
            name: "docs".into(),
            transport: Transport::Http,
            auth: DraftAuth::Stored.label(),
            state: ServerState::Untrusted,
            note: None,
            login_mode: LoginMode::StoredToken,
            login: LoginState::NotSignedIn,
            children: Vec::new(),
        };
        assert_eq!(signed.login_label().as_deref(), Some("not signed in"));
        assert_eq!(signed.list_note(), "http · untrusted · not signed in");
        assert_eq!(
            ServerSummary {
                login: LoginState::SignedIn { expires_at: None },
                ..signed
            }
            .login_label()
            .as_deref(),
            Some("signed in")
        );
        assert_eq!(LoginState::Expired.label(), "signed-in token expired");
        let unavailable = LoginState::Unavailable {
            reason: "OS credential store is unavailable".into(),
        };
        assert_eq!(unavailable.label(), "credentials unavailable");
        assert_eq!(
            unavailable.reason(),
            Some("OS credential store is unavailable")
        );
        assert!(LoginState::Checking.label().is_empty());
        assert!(!LoginState::Checking.signed_in());
        assert!(LoginState::Expired.signed_in());
        assert_eq!(DraftAuth::None.label(), "No authentication");
        assert_eq!(DraftAuth::Stored.label(), "Saved token (OS keyring)");
        assert_eq!(
            DraftAuth::OAuth {
                client_id: String::new()
            }
            .label(),
            "OAuth (browser)"
        );
        assert_eq!(
            DraftAuth::OAuth {
                client_id: "nexi-client".into()
            }
            .label(),
            "OAuth (browser), client nexi-client"
        );
        assert_eq!(
            DraftAuth::BearerEnv("DOCS_TOKEN".into()).label(),
            "Bearer token from DOCS_TOKEN"
        );
        assert_eq!(LoginMode::StoredToken.method_label(), "saved token");
        assert_eq!(
            LoginMode::OAuth { client_id: None }.method_label(),
            "OAuth (browser)"
        );
        assert_eq!(
            LoginMode::StoredChildren(vec!["APP_KEY".into()]).method_label(),
            "stored secret for APP_KEY"
        );
        assert_eq!(
            LoginMode::StoredChildren(vec!["A".into(), "B".into()]).method_label(),
            "2 stored secrets"
        );
        assert!(!LoginMode::NotAvailable.needs_login());
    }

    /// In-memory backend for wizard, approval and Chat tests. Records every
    /// mutation so tests can assert that no unexpected write, connection or
    /// approval decision happened.
    pub(crate) struct FakeMcp {
        pub state: Mutex<FakeState>,
        pub path: String,
    }

    pub(crate) struct FakeState {
        pub rev: u64,
        pub servers: Vec<ServerSummary>,
        pub drafts: std::collections::BTreeMap<String, McpDraft>,
        pub baseline: BaselineToken,
        pub conflict: bool,
        pub invalid: Vec<DraftFieldError>,
        pub fail_save: Option<String>,
        pub fail_remove: Option<String>,
        pub fail_connect: Option<String>,
        pub fail_test: Option<String>,
        pub saved: Vec<McpDraft>,
        pub removed: Vec<String>,
        pub enabled_calls: Vec<(String, bool)>,
        pub reloads: usize,
        pub connects: Vec<String>,
        pub tests: Vec<String>,
        pub approval: Option<ApprovalView>,
        pub decisions: Vec<(u64, bool)>,
        pub busy: bool,
        pub config_error: Option<String>,
        /// Recorded native sign-in writes. Test-only, in memory.
        pub stored_tokens: Vec<(String, String)>,
        pub child_tokens: Vec<(String, String, String)>,
        pub oauth_starts: Vec<String>,
        pub oauth_runs: std::collections::BTreeMap<String, OAuthView>,
        pub oauth_cancels: Vec<String>,
        pub logouts: Vec<String>,
        pub fail_login: Option<String>,
        pub fail_logout: Option<String>,
    }

    impl FakeMcp {
        pub(crate) fn new() -> Arc<Self> {
            Arc::new(Self {
                state: Mutex::new(FakeState {
                    rev: 1,
                    servers: Vec::new(),
                    drafts: Default::default(),
                    baseline: BaselineToken(1),
                    conflict: false,
                    invalid: Vec::new(),
                    fail_save: None,
                    fail_remove: None,
                    fail_connect: None,
                    fail_test: None,
                    saved: Vec::new(),
                    removed: Vec::new(),
                    enabled_calls: Vec::new(),
                    reloads: 0,
                    connects: Vec::new(),
                    tests: Vec::new(),
                    approval: None,
                    decisions: Vec::new(),
                    busy: false,
                    config_error: None,
                    stored_tokens: Vec::new(),
                    child_tokens: Vec::new(),
                    oauth_starts: Vec::new(),
                    oauth_runs: Default::default(),
                    oauth_cancels: Vec::new(),
                    logouts: Vec::new(),
                    fail_login: None,
                    fail_logout: None,
                }),
                path: "~/.config/nexi-agent/mcp.toml".to_owned(),
            })
        }

        pub(crate) fn with_server(
            self: &Arc<Self>,
            name: &str,
            transport: Transport,
            state: ServerState,
        ) -> Arc<Self> {
            let mut guard = self.state.lock().unwrap();
            guard.servers.push(ServerSummary {
                name: name.to_owned(),
                transport,
                auth: "No authentication".to_owned(),
                state,
                note: None,
                login_mode: LoginMode::NotAvailable,
                login: LoginState::NotRequired,
                children: Vec::new(),
            });
            guard.servers.sort_by(|a, b| a.name.cmp(&b.name));
            self.clone()
        }

        pub(crate) fn with_draft(self: &Arc<Self>, draft: McpDraft) -> Arc<Self> {
            self.state
                .lock()
                .unwrap()
                .drafts
                .insert(draft.name.clone(), draft);
            self.clone()
        }

        /// Mark a server as login-capable with its saved-credential state.
        pub(crate) fn with_login(
            self: &Arc<Self>,
            name: &str,
            mode: LoginMode,
            state: LoginState,
        ) -> Arc<Self> {
            let mut guard = self.state.lock().unwrap();
            if let Some(server) = guard.servers.iter_mut().find(|s| s.name == name) {
                if let LoginMode::StoredChildren(children) = &mode {
                    server.children = children
                        .iter()
                        .map(|child| (child.clone(), false))
                        .collect();
                }
                server.login_mode = mode;
                server.login = state;
            }
            guard.rev += 1;
            self.clone()
        }

        pub(crate) fn set_login_state(self: &Arc<Self>, name: &str, state: LoginState) {
            let mut guard = self.state.lock().unwrap();
            if let Some(server) = guard.servers.iter_mut().find(|s| s.name == name) {
                server.login = state;
            }
            guard.rev += 1;
        }

        /// Simulate progress and completion of a background OAuth run.
        pub(crate) fn finish_oauth(self: &Arc<Self>, name: &str, result: Result<(), String>) {
            let mut guard = self.state.lock().unwrap();
            if let Some(view) = guard.oauth_runs.get_mut(name) {
                view.pending = false;
                view.outcome = Some(result);
            }
            guard.rev += 1;
        }

        pub(crate) fn set_oauth_progress(self: &Arc<Self>, name: &str, url: Option<String>) {
            let mut guard = self.state.lock().unwrap();
            if let Some(view) = guard.oauth_runs.get_mut(name) {
                view.url = url;
            }
            guard.rev += 1;
        }

        pub(crate) fn set_conflict(self: &Arc<Self>, conflict: bool) -> Arc<Self> {
            self.state.lock().unwrap().conflict = conflict;
            self.clone()
        }

        pub(crate) fn set_invalid(self: &Arc<Self>, errors: Vec<DraftFieldError>) -> Arc<Self> {
            self.state.lock().unwrap().invalid = errors;
            self.clone()
        }

        pub(crate) fn set_approval(self: &Arc<Self>, approval: Option<ApprovalView>) -> Arc<Self> {
            let mut guard = self.state.lock().unwrap();
            guard.approval = approval;
            guard.rev += 1;
            self.clone()
        }

        pub(crate) fn set_busy(self: &Arc<Self>, busy: bool) -> Arc<Self> {
            let mut guard = self.state.lock().unwrap();
            guard.busy = busy;
            guard.rev += 1;
            self.clone()
        }

        pub(crate) fn bump(&self) {
            self.state.lock().unwrap().rev += 1;
        }
    }

    impl McpBackend for FakeMcp {
        fn revision(&self) -> u64 {
            self.state.lock().unwrap().rev
        }

        fn servers(&self) -> Vec<ServerSummary> {
            self.state.lock().unwrap().servers.clone()
        }

        fn config_path(&self) -> String {
            self.path.clone()
        }

        fn config_error(&self) -> Option<String> {
            self.state.lock().unwrap().config_error.clone()
        }

        fn draft(&self, name: Option<&str>) -> Result<DraftSession, String> {
            let guard = self.state.lock().unwrap();
            let Some(name) = name else {
                return Ok(DraftSession {
                    draft: McpDraft::new(""),
                    baseline: guard.baseline,
                    existing: false,
                });
            };
            let Some(draft) = guard.drafts.get(name) else {
                return Err(format!("Unknown server: {name}"));
            };
            Ok(DraftSession {
                draft: draft.clone(),
                baseline: guard.baseline,
                existing: true,
            })
        }

        fn validate(&self, draft: &McpDraft) -> Vec<DraftFieldError> {
            let guard = self.state.lock().unwrap();
            if !guard.invalid.is_empty() {
                return guard.invalid.clone();
            }
            if !valid_server_name(&draft.name) {
                return vec![DraftFieldError {
                    field: DraftField::Name,
                    message: NAME_USAGE.to_owned(),
                }];
            }
            Vec::new()
        }

        fn save(&self, session: &DraftSession) -> Result<(), SaveError> {
            let mut guard = self.state.lock().unwrap();
            if let Some(message) = guard.fail_save.clone() {
                return Err(SaveError::Failed(message));
            }
            if guard.conflict || session.baseline != guard.baseline {
                return Err(SaveError::Conflict);
            }
            if !guard.invalid.is_empty() {
                return Err(SaveError::Invalid(guard.invalid.clone()));
            }
            if !valid_server_name(&session.draft.name) {
                return Err(SaveError::Invalid(vec![DraftFieldError {
                    field: DraftField::Name,
                    message: NAME_USAGE.to_owned(),
                }]));
            }
            guard.saved.push(session.draft.clone());
            guard
                .drafts
                .insert(session.draft.name.clone(), session.draft.clone());
            guard.rev += 1;
            Ok(())
        }

        fn set_enabled(&self, name: &str, enabled: bool) -> Result<(), String> {
            let mut guard = self.state.lock().unwrap();
            if !guard.servers.iter().any(|s| s.name == name) {
                return Err(format!("Unknown server: {name}"));
            }
            guard.enabled_calls.push((name.to_owned(), enabled));
            guard.rev += 1;
            Ok(())
        }

        fn remove(&self, name: &str) -> Result<(), String> {
            let mut guard = self.state.lock().unwrap();
            if let Some(message) = guard.fail_remove.clone() {
                return Err(message);
            }
            if !guard.servers.iter().any(|s| s.name == name) {
                return Err(format!("Unknown server: {name}"));
            }
            guard.removed.push(name.to_owned());
            guard.rev += 1;
            Ok(())
        }

        fn reload(&self) -> Result<(), String> {
            let mut guard = self.state.lock().unwrap();
            guard.reloads += 1;
            guard.rev += 1;
            Ok(())
        }

        fn connect(&self, name: &str) -> Result<(), String> {
            let mut guard = self.state.lock().unwrap();
            if let Some(message) = guard.fail_connect.clone() {
                return Err(message);
            }
            guard.connects.push(name.to_owned());
            guard.rev += 1;
            Ok(())
        }

        fn test(&self, name: &str) -> Result<(), String> {
            let mut guard = self.state.lock().unwrap();
            if let Some(message) = guard.fail_test.clone() {
                return Err(message);
            }
            guard.tests.push(name.to_owned());
            guard.rev += 1;
            Ok(())
        }

        fn approval(&self) -> Option<ApprovalView> {
            self.state.lock().unwrap().approval.clone()
        }

        fn decide(&self, id: u64, approve: bool) -> bool {
            let mut guard = self.state.lock().unwrap();
            guard.decisions.push((id, approve));
            if guard.approval.as_ref().is_some_and(|a| a.id == id) {
                guard.approval = None;
                guard.rev += 1;
                true
            } else {
                false
            }
        }

        fn busy(&self) -> bool {
            let guard = self.state.lock().unwrap();
            guard.busy || guard.oauth_runs.values().any(|view| view.pending)
        }

        fn login_stored(&self, name: &str, token: String) -> Result<(), String> {
            let mut guard = self.state.lock().unwrap();
            if let Some(message) = guard.fail_login.clone() {
                return Err(message);
            }
            if let Some(server) = guard.servers.iter_mut().find(|s| s.name == name) {
                server.login = LoginState::SignedIn { expires_at: None };
            }
            guard.stored_tokens.push((name.to_owned(), token));
            guard.rev += 1;
            Ok(())
        }

        fn login_child(&self, name: &str, child: &str, token: String) -> Result<(), String> {
            let mut guard = self.state.lock().unwrap();
            if let Some(message) = guard.fail_login.clone() {
                return Err(message);
            }
            if let Some(server) = guard.servers.iter_mut().find(|s| s.name == name) {
                if let Some(slot) = server.children.iter_mut().find(|(item, _)| item == child) {
                    slot.1 = true;
                }
                let all = !server.children.is_empty()
                    && server.children.iter().all(|(_, present)| *present);
                server.login = if all {
                    LoginState::SignedIn { expires_at: None }
                } else {
                    LoginState::NotSignedIn
                };
            }
            guard
                .child_tokens
                .push((name.to_owned(), child.to_owned(), token));
            guard.rev += 1;
            Ok(())
        }

        fn oauth_start(&self, name: &str) -> Result<(), String> {
            let mut guard = self.state.lock().unwrap();
            if let Some(message) = guard.fail_login.clone() {
                return Err(message);
            }
            if let Some(existing) = guard.oauth_runs.get_mut(name)
                && existing.pending
            {
                existing.pending = false;
                existing.outcome = Some(Err("sign-in was cancelled".to_owned()));
                guard.oauth_cancels.push(name.to_owned());
            }
            guard.oauth_starts.push(name.to_owned());
            let url = "https://auth.example.org/authorize?state=abc".to_owned();
            guard.oauth_runs.insert(
                name.to_owned(),
                OAuthView {
                    pending: true,
                    url: Some(url.clone()),
                    lines: vec![
                        "Resource: https://docs.example.org/mcp".to_owned(),
                        "Issuer: https://issuer.example.org".to_owned(),
                        "Scopes: openid profile".to_owned(),
                        url,
                        "Waiting for browser sign-in…".to_owned(),
                    ],
                    outcome: None,
                },
            );
            guard.rev += 1;
            Ok(())
        }

        fn oauth_view(&self, name: &str) -> Option<OAuthView> {
            self.state.lock().unwrap().oauth_runs.get(name).cloned()
        }

        fn oauth_cancel(&self, name: &str) {
            let mut guard = self.state.lock().unwrap();
            guard.oauth_cancels.push(name.to_owned());
            if let Some(view) = guard.oauth_runs.get_mut(name)
                && view.pending
            {
                view.pending = false;
                view.outcome = Some(Err("sign-in was cancelled".to_owned()));
            }
            guard.rev += 1;
        }

        fn oauth_take(&self, name: &str) -> Option<Result<(), String>> {
            let mut guard = self.state.lock().unwrap();
            let finished = guard.oauth_runs.get(name).is_some_and(|view| !view.pending);
            if !finished {
                return None;
            }
            guard.oauth_runs.remove(name).and_then(|view| view.outcome)
        }

        fn logout(&self, name: &str) -> Result<(), String> {
            let mut guard = self.state.lock().unwrap();
            if let Some(message) = guard.fail_logout.clone() {
                return Err(message);
            }
            guard.logouts.push(name.to_owned());
            if let Some(server) = guard.servers.iter_mut().find(|s| s.name == name) {
                server.login = LoginState::NotSignedIn;
                for (_, present) in &mut server.children {
                    *present = false;
                }
            }
            if let Some(view) = guard.oauth_runs.get_mut(name) {
                view.pending = false;
                view.outcome = Some(Err("sign-in was cancelled".to_owned()));
            }
            guard.rev += 1;
            Ok(())
        }
    }

    #[test]
    fn draft_validation_delegates_to_the_shared_store() {
        let mut draft = McpDraft::new("docs");
        draft.command = "/opt/bin/docs-mcp".into();
        draft.args = vec!["--read-only".into()];
        let operation = draft.operation(false).unwrap();
        match operation {
            store::Operation::Add { name, server } => {
                assert_eq!(name, "docs");
                assert_eq!(server.transport_kind(), "stdio");
                assert_eq!(server.startup_timeout_ms, 15000);
                assert_eq!(server.allow_tools, None);
            }
            other => panic!("{other:?}"),
        }
        let mut bad = draft.clone();
        bad.name = "Docs".into();
        assert_eq!(bad.operation(false).unwrap_err()[0].field, DraftField::Name);
        let mut bad = draft.clone();
        bad.command.clear();
        assert_eq!(
            bad.operation(false).unwrap_err()[0].field,
            DraftField::Command
        );
        let mut bad = draft.clone();
        bad.env = vec![
            ("APP_KEY".into(), "LOCAL_KEY".into()),
            ("APP_KEY".into(), "OTHER".into()),
        ];
        assert_eq!(bad.operation(false).unwrap_err()[0].field, DraftField::Env);
        let mut bad = draft.clone();
        bad.startup_timeout_ms = "fast".into();
        assert_eq!(
            bad.operation(false).unwrap_err()[0].field,
            DraftField::StartupTimeout
        );
        let mut bad = draft.clone();
        bad.call_timeout_ms = "10".into();
        assert_eq!(
            bad.operation(false).unwrap_err()[0].field,
            DraftField::CallTimeout
        );
        let mut bad = draft.clone();
        bad.allow_all_tools = false;
        bad.allow_tools = vec!["search".into(), "search".into()];
        assert_eq!(
            bad.operation(false).unwrap_err()[0].field,
            DraftField::AllowTools
        );
        let mut none = draft.clone();
        none.allow_all_tools = false;
        none.allow_tools = Vec::new();
        assert!(none.operation(false).is_ok(), "empty allow list means none");

        let mut http = McpDraft::new("remote");
        http.clear_for(Transport::Http);
        http.url = "https://docs.example.org/mcp".into();
        http.auth = DraftAuth::BearerEnv("DOCS_TOKEN".into());
        match http.operation(true).unwrap() {
            store::Operation::Replace { name, server } => {
                assert_eq!(name, "remote");
                assert_eq!(server.transport_kind(), "http");
                assert_eq!(server.auth_kind(), "bearer_env");
            }
            other => panic!("{other:?}"),
        }
        let mut bad = http.clone();
        bad.url = "http://docs.example.org/mcp".into();
        assert_eq!(bad.operation(false).unwrap_err()[0].field, DraftField::Url);
        let mut bad = http.clone();
        bad.auth = DraftAuth::BearerEnv("not a name".into());
        assert_eq!(bad.operation(false).unwrap_err()[0].field, DraftField::Auth);
        let mut bad = http.clone();
        bad.url = "ftp://docs.example.org/mcp".into();
        assert_eq!(bad.operation(false).unwrap_err()[0].field, DraftField::Url);

        // Native auth selections build the store auth table from the draft.
        let mut stored = http.clone();
        stored.auth = DraftAuth::Stored;
        match stored.operation(false).unwrap() {
            store::Operation::Add { server, .. } => {
                assert_eq!(server.auth_kind(), "stored");
            }
            other => panic!("{other:?}"),
        }
        let mut oauth = http.clone();
        oauth.auth = DraftAuth::OAuth {
            client_id: String::new(),
        };
        match oauth.operation(false).unwrap() {
            store::Operation::Add { server, .. } => {
                assert_eq!(server.auth_kind(), "oauth");
                assert_eq!(server.http().unwrap().auth.client_id(), None);
            }
            other => panic!("{other:?}"),
        }
        let mut oauth = http.clone();
        oauth.auth = DraftAuth::OAuth {
            client_id: " nexi-client ".into(),
        };
        match oauth.operation(false).unwrap() {
            store::Operation::Add { server, .. } => {
                assert_eq!(server.http().unwrap().auth.client_id(), Some("nexi-client"));
            }
            other => panic!("{other:?}"),
        }
        let mut bad = http.clone();
        bad.auth = DraftAuth::OAuth {
            client_id: "has space".into(),
        };
        assert_eq!(bad.operation(false).unwrap_err()[0].field, DraftField::Auth);
        let mut bad = stored.clone();
        bad.url = "http://127.0.0.1:9/mcp".into();
        assert_eq!(bad.operation(false).unwrap_err()[0].field, DraftField::Url);
        assert_eq!(http.login_mode(), LoginMode::NotAvailable);
        assert_eq!(stored.login_mode(), LoginMode::StoredToken);
        assert_eq!(
            oauth.login_mode(),
            LoginMode::OAuth {
                client_id: Some("nexi-client".into())
            }
        );
        let mut local = draft.clone();
        local.env = vec![("APP_KEY".into(), store::STORED_ENV_SOURCE.into())];
        assert!(local.operation(false).is_ok());
        assert_eq!(
            local.login_mode(),
            LoginMode::StoredChildren(vec!["APP_KEY".into()])
        );
    }

    #[test]
    fn drafts_round_trip_committed_servers() {
        let server = store::Server::new_stdio(
            "/opt/bin/docs-mcp",
            vec!["--read-only".into()],
            std::collections::BTreeMap::from([("APP_KEY".to_owned(), "LOCAL_KEY".to_owned())]),
            false,
        );
        let draft = McpDraft::from_server("docs", &server);
        assert_eq!(draft.name, "docs");
        assert_eq!(draft.transport, Transport::Stdio);
        assert!(!draft.enabled);
        assert_eq!(draft.env, vec![("APP_KEY".into(), "LOCAL_KEY".into())]);
        let endpoint = store::Endpoint::parse("https://docs.example.org/mcp").unwrap();
        let auth = store::Auth::new_bearer_env("DOCS_TOKEN").unwrap();
        let server = store::Server::new_http("https://docs.example.org/mcp", endpoint, auth, true);
        let draft = McpDraft::from_server("docs", &server);
        assert_eq!(draft.transport, Transport::Http);
        assert_eq!(draft.auth, DraftAuth::BearerEnv("DOCS_TOKEN".into()));
        assert!(draft.allow_all_tools && draft.allow_tools.is_empty());

        let endpoint = store::Endpoint::parse("https://docs.example.org/mcp").unwrap();
        let stored = store::Server::new_http(
            "https://docs.example.org/mcp",
            endpoint.clone(),
            store::Auth::new_stored(),
            true,
        );
        let draft = McpDraft::from_server("docs", &stored);
        assert_eq!(draft.auth, DraftAuth::Stored);
        assert_eq!(draft.login_mode(), LoginMode::StoredToken);
        assert_eq!(McpDraft::auth_label(&stored), "Saved token (OS keyring)");
        let oauth = store::Server::new_http(
            "https://docs.example.org/mcp",
            endpoint.clone(),
            store::Auth::new_oauth(Some("nexi-client")).unwrap(),
            true,
        );
        let draft = McpDraft::from_server("docs", &oauth);
        assert_eq!(
            draft.auth,
            DraftAuth::OAuth {
                client_id: "nexi-client".into()
            }
        );
        assert_eq!(
            draft.login_mode(),
            LoginMode::OAuth {
                client_id: Some("nexi-client".into())
            }
        );
        let oauth = store::Server::new_http(
            "https://docs.example.org/mcp",
            endpoint,
            store::Auth::new_oauth(None).unwrap(),
            true,
        );
        let draft = McpDraft::from_server("docs", &oauth);
        assert_eq!(
            draft.auth,
            DraftAuth::OAuth {
                client_id: String::new()
            }
        );
        assert_eq!(draft.login_mode(), LoginMode::OAuth { client_id: None });

        let server = store::Server::new_stdio(
            "/opt/bin/docs-mcp",
            Vec::new(),
            std::collections::BTreeMap::from([(
                "APP_KEY".to_owned(),
                store::STORED_ENV_SOURCE.to_owned(),
            )]),
            true,
        );
        let draft = McpDraft::from_server("local", &server);
        assert_eq!(
            draft.env,
            vec![("APP_KEY".into(), store::STORED_ENV_SOURCE.into())]
        );
        assert_eq!(
            draft.login_mode(),
            LoginMode::StoredChildren(vec!["APP_KEY".into()])
        );
        assert_eq!(McpDraft::auth_label(&server), "Stored credential");
    }

    #[test]
    fn credential_purge_is_required_only_when_the_binding_is_orphaned() {
        let server = |draft: McpDraft| match draft.operation(true).unwrap() {
            store::Operation::Replace { server, .. } => server,
            _ => unreachable!(),
        };
        let mut http = McpDraft::new("docs");
        http.clear_for(Transport::Http);
        http.url = "https://docs.example.org/mcp".to_owned();
        http.auth = DraftAuth::Stored;
        let stored = server(http.clone());
        assert!(!http_credentials_orphaned(&stored, &stored));
        let mut other_url = http.clone();
        other_url.url = "https://other.example.org/mcp".to_owned();
        assert!(http_credentials_orphaned(&stored, &server(other_url)));
        let mut oauth = http.clone();
        oauth.auth = DraftAuth::OAuth {
            client_id: String::new(),
        };
        assert!(http_credentials_orphaned(&stored, &server(oauth)));
        let mut stdio = McpDraft::new("docs");
        stdio.command = "/bin/docs-mcp".to_owned();
        let local = server(stdio);
        assert!(http_credentials_orphaned(&stored, &local));
        assert!(stdio_credentials_orphaned(&local, &stored));
        assert!(!stdio_credentials_orphaned(&stored, &stored));
    }
}
