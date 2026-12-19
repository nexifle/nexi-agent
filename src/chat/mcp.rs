//! `/mcp` composer wizard seam: deep-link parsing and the UI-facing backend
//! contract.
//!
//! The wizard never touches `mcp.toml` or transport clients directly. It drives
//! a [`McpBackend`] that the runtime installs with
//! [`crate::chat::Chat::attach_mcp`]; the backend owns validation, serialized
//! commits and discovery. Everything crossing this seam is already safe to
//! render: English, single-line messages and no secret values.

use crate::mcp::{oauth, store};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, mpsc};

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
    BearerEnv {
        source: String,
        header: String,
        prefix: String,
    },
    /// Token held by the credential store; the operator signs in with a masked
    /// entry that never enters the draft.
    Stored {
        header: String,
        prefix: String,
    },
    /// Browser sign-in with an optional pre-registered client id, optional
    /// client-secret environment variable name, optional scopes, optional
    /// fixed loopback callback port and optional login timeout (seconds).
    OAuth {
        client_id: String,
        client_secret_env: String,
        scopes: String,
        callback_port: String,
        login_timeout_secs: String,
    },
}

/// Split space- or comma-separated OAuth scope text into tokens.
pub fn parse_scopes(text: &str) -> Vec<String> {
    text.split(|ch: char| ch.is_whitespace() || ch == ',')
        .filter(|token| !token.is_empty())
        .map(str::to_owned)
        .collect()
}

fn non_empty_trimmed(text: &str) -> Option<&str> {
    let trimmed = text.trim();
    (!trimmed.is_empty()).then_some(trimmed)
}

fn non_empty_raw(text: &str) -> Option<&str> {
    (!text.is_empty()).then_some(text)
}

impl DraftAuth {
    /// Environment-backed credential with the default header and prefix.
    pub fn bearer_env(source: impl Into<String>) -> Self {
        Self::BearerEnv {
            source: source.into(),
            header: String::new(),
            prefix: String::new(),
        }
    }

    /// Stored credential with the default header and prefix.
    pub fn stored() -> Self {
        Self::Stored {
            header: String::new(),
            prefix: String::new(),
        }
    }

    /// OAuth credential with only an optional client id populated.
    pub fn oauth(client_id: impl Into<String>) -> Self {
        Self::OAuth {
            client_id: client_id.into(),
            client_secret_env: String::new(),
            scopes: String::new(),
            callback_port: String::new(),
            login_timeout_secs: String::new(),
        }
    }

    fn from_store(auth: &store::Auth) -> Self {
        match auth {
            store::Auth::None => Self::None,
            store::Auth::BearerEnv {
                source,
                header,
                prefix,
            } => Self::BearerEnv {
                source: source.clone(),
                header: header.clone().unwrap_or_default(),
                prefix: prefix.clone().unwrap_or_default(),
            },
            store::Auth::Stored { header, prefix } => Self::Stored {
                header: header.clone().unwrap_or_default(),
                prefix: prefix.clone().unwrap_or_default(),
            },
            store::Auth::OAuth {
                client_id,
                client_secret_env,
                scopes,
                callback_port,
                login_timeout_secs,
            } => Self::OAuth {
                client_id: client_id.clone().unwrap_or_default(),
                client_secret_env: client_secret_env.clone().unwrap_or_default(),
                scopes: scopes.join(" "),
                callback_port: callback_port.map_or_else(String::new, |port| port.to_string()),
                login_timeout_secs: login_timeout_secs
                    .map_or_else(String::new, |secs| secs.to_string()),
            },
        }
    }

    pub fn label(&self) -> String {
        match self {
            Self::None => "No authentication".to_owned(),
            Self::BearerEnv { source, header, .. } => {
                let header = header.trim();
                let custom = !header.is_empty() && !header.eq_ignore_ascii_case("authorization");
                if source.is_empty() {
                    if custom {
                        format!("Header {header} from environment")
                    } else {
                        "Bearer token from environment".to_owned()
                    }
                } else if custom {
                    format!("Header {header} from {source}")
                } else {
                    format!("Bearer token from {source}")
                }
            }
            Self::Stored { header, .. } => {
                let header = header.trim();
                if !header.is_empty() && !header.eq_ignore_ascii_case("authorization") {
                    format!("Saved token ({header})")
                } else {
                    "Saved token".to_owned()
                }
            }
            Self::OAuth { client_id, .. } if client_id.trim().is_empty() => {
                "OAuth (browser)".to_owned()
            }
            Self::OAuth { client_id, .. } => {
                format!("OAuth (browser), client {}", client_id.trim())
            }
        }
    }
}

/// Editable draft of one server entry. Field-scoped validation belongs to the
/// backend; this type only carries the values the wizard edits. `Debug`
/// redacts literal HTTP header values.
#[derive(Clone, PartialEq, Eq)]
pub struct McpDraft {
    pub name: String,
    pub transport: Transport,
    pub command: String,
    pub args: Vec<String>,
    /// Optional working directory for stdio servers (`None` uses default).
    pub cwd: Option<String>,
    /// Child environment name → source environment name (never a value).
    pub env: Vec<(String, String)>,
    pub url: String,
    pub auth: DraftAuth,
    /// Custom HTTP header name → literal value or `"@stored"`.
    pub headers: Vec<(String, String)>,
    /// Environment-backed HTTP header name → parent environment variable name.
    pub header_env: Vec<(String, String)>,
    pub enabled: bool,
    pub always_loaded: bool,
    pub protocol: Protocol,
    /// Text fields so an inline editor can round-trip invalid input.
    pub startup_timeout_ms: String,
    pub call_timeout_ms: String,
    /// `true` omits `allow_tools` (all eligible tools); `false` keeps the list.
    pub allow_all_tools: bool,
    pub allow_tools: Vec<String>,
}

impl fmt::Debug for McpDraft {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let headers: Vec<(&str, &str)> = self
            .headers
            .iter()
            .map(|(name, value)| {
                let safe = if store::is_stored_env_source(value) {
                    store::STORED_ENV_SOURCE
                } else {
                    "<redacted>"
                };
                (name.as_str(), safe)
            })
            .collect();
        f.debug_struct("McpDraft")
            .field("name", &self.name)
            .field("transport", &self.transport)
            .field("command", &self.command)
            .field("args", &self.args)
            .field("cwd", &self.cwd)
            .field("env", &self.env)
            .field("url", &self.url)
            .field("auth", &self.auth)
            .field("headers", &headers)
            .field("header_env", &self.header_env)
            .field("enabled", &self.enabled)
            .field("always_loaded", &self.always_loaded)
            .field("protocol", &self.protocol)
            .field("startup_timeout_ms", &self.startup_timeout_ms)
            .field("call_timeout_ms", &self.call_timeout_ms)
            .field("allow_all_tools", &self.allow_all_tools)
            .field("allow_tools", &self.allow_tools)
            .finish()
    }
}

impl McpDraft {
    /// A new-server draft for the add flow.
    pub fn new(name: &str) -> Self {
        Self {
            name: name.to_owned(),
            transport: Transport::Stdio,
            command: String::new(),
            args: Vec::new(),
            cwd: None,
            env: Vec::new(),
            url: String::new(),
            auth: DraftAuth::None,
            headers: Vec::new(),
            header_env: Vec::new(),
            enabled: true,
            always_loaded: false,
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
                self.headers.clear();
                self.header_env.clear();
            }
            Transport::Http => {
                self.command.clear();
                self.args.clear();
                self.cwd = None;
                self.env.clear();
            }
        }
    }

    /// Editable draft of an existing committed entry.
    pub fn from_server(name: &str, server: &store::Server) -> Self {
        let mut draft = Self::new(name);
        draft.enabled = server.enabled;
        draft.always_loaded = server.always_loaded;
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
                draft.cwd = stdio.cwd.clone();
                draft.env = stdio
                    .env
                    .iter()
                    .map(|(child, source)| (child.clone(), source.clone()))
                    .collect();
            }
            store::Transport::Http(http) => {
                draft.transport = Transport::Http;
                draft.url = http.url.clone();
                draft.auth = DraftAuth::from_store(&http.auth);
                draft.headers = http
                    .headers
                    .iter()
                    .map(|(key, value)| (key.clone(), value.clone()))
                    .collect();
                draft.header_env = http
                    .header_env
                    .iter()
                    .map(|(key, value)| (key.clone(), value.clone()))
                    .collect();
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
            store::Transport::Http(http) => DraftAuth::from_store(&http.auth).label(),
        }
    }

    /// Configured `@stored` HTTP header names of a committed entry, sorted.
    pub fn stored_headers_of(server: &store::Server) -> Vec<String> {
        server.http().map_or_else(Vec::new, |http| {
            http.stored_header_names()
                .into_iter()
                .map(str::to_owned)
                .collect()
        })
    }

    /// Configured `@stored` HTTP header names of this draft, sorted.
    pub fn stored_headers(&self) -> Vec<String> {
        if self.transport != Transport::Http {
            return Vec::new();
        }
        let mut names: Vec<String> = self
            .headers
            .iter()
            .filter(|(_, value)| store::is_stored_env_source(value))
            .map(|(name, _)| name.clone())
            .collect();
        names.sort();
        names.dedup();
        names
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
                store::Auth::None | store::Auth::BearerEnv { .. } => {
                    let headers = Self::stored_headers_of(server);
                    if headers.is_empty() {
                        LoginMode::NotAvailable
                    } else {
                        LoginMode::StoredHeaders(headers)
                    }
                }
                store::Auth::Stored { .. } => LoginMode::StoredToken,
                store::Auth::OAuth { client_id, .. } => LoginMode::OAuth {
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
                DraftAuth::None | DraftAuth::BearerEnv { .. } => {
                    let headers = self.stored_headers();
                    if headers.is_empty() {
                        LoginMode::NotAvailable
                    } else {
                        LoginMode::StoredHeaders(headers)
                    }
                }
                DraftAuth::Stored { .. } => LoginMode::StoredToken,
                DraftAuth::OAuth { client_id, .. } => {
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
                if let Some(cwd) = &self.cwd
                    && let Err(error) = store::validate_cwd(cwd)
                {
                    errors.push(draft_error(&error, DraftField::Command));
                }
                store::Transport::Stdio(store::Stdio {
                    command: self.command.clone(),
                    args: self.args.clone(),
                    env,
                    cwd: self.cwd.clone(),
                })
            }
            Transport::Http => {
                let auth = match &self.auth {
                    DraftAuth::None => store::Auth::None,
                    DraftAuth::BearerEnv {
                        source,
                        header,
                        prefix,
                    } => match store::Auth::new_bearer_env_with(
                        source,
                        non_empty_trimmed(header),
                        non_empty_raw(prefix),
                    ) {
                        Ok(auth) => auth,
                        Err(error) => {
                            errors.push(draft_error(&error, DraftField::Auth));
                            store::Auth::None
                        }
                    },
                    DraftAuth::Stored { header, prefix } => {
                        match store::Auth::new_stored_with(
                            non_empty_trimmed(header),
                            non_empty_raw(prefix),
                        ) {
                            Ok(auth) => auth,
                            Err(error) => {
                                errors.push(draft_error(&error, DraftField::Auth));
                                store::Auth::None
                            }
                        }
                    }
                    DraftAuth::OAuth {
                        client_id,
                        client_secret_env,
                        scopes,
                        callback_port,
                        login_timeout_secs,
                    } => {
                        let port = match non_empty_trimmed(callback_port) {
                            None => None,
                            Some(text) => match text.parse::<u16>() {
                                Ok(value) => Some(value),
                                Err(_) => {
                                    errors.push(DraftFieldError {
                                        field: DraftField::Auth,
                                        message:
                                            "callback_port must be an integer between 1 and 65535"
                                                .to_owned(),
                                    });
                                    None
                                }
                            },
                        };
                        let timeout = match non_empty_trimmed(login_timeout_secs) {
                            None => None,
                            Some(text) => match text.parse::<u64>() {
                                Ok(value) => Some(value),
                                Err(_) => {
                                    errors.push(DraftFieldError {
                                        field: DraftField::Auth,
                                        message: "login_timeout_secs must be an integer between 30 and 600"
                                            .to_owned(),
                                    });
                                    None
                                }
                            },
                        };
                        match store::Auth::new_oauth_with(
                            non_empty_trimmed(client_id),
                            non_empty_trimmed(client_secret_env),
                            parse_scopes(scopes),
                            port,
                            timeout,
                        ) {
                            Ok(auth) => auth,
                            Err(error) => {
                                errors.push(draft_error(&error, DraftField::Auth));
                                store::Auth::None
                            }
                        }
                    }
                };
                let headers =
                    collect_header_map(&self.headers, DraftField::Headers, false, &mut errors);
                let header_env =
                    collect_header_map(&self.header_env, DraftField::HeaderEnv, true, &mut errors);
                match store::Http::with_headers(self.url.clone(), auth, headers, header_env) {
                    Ok(http) => store::Transport::Http(http),
                    Err(error) => {
                        let mapped = draft_error(&error, DraftField::Url);
                        if !errors.iter().any(|existing| existing.field == mapped.field) {
                            errors.push(mapped);
                        }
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
            always_loaded: self.always_loaded,
            protocol,
            startup_timeout_ms: startup_timeout_ms.unwrap_or(store::DEFAULT_STARTUP_TIMEOUT_MS),
            call_timeout_ms: call_timeout_ms.unwrap_or(store::DEFAULT_CALL_TIMEOUT_MS),
            allow_tools,
        };
        if let Err(error) = server.validate() {
            let mapped = draft_error(&error, DraftField::Command);
            if !errors.contains(&mapped) {
                errors.push(mapped);
            }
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

/// Build a `BTreeMap` from draft header pairs while flagging case-insensitive
/// duplicates and invalid names/values with the owning field.
fn collect_header_map(
    entries: &[(String, String)],
    field: DraftField,
    env_source: bool,
    errors: &mut Vec<DraftFieldError>,
) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    let mut seen = BTreeSet::new();
    for (name, value) in entries {
        let lower = name.to_ascii_lowercase();
        if !seen.insert(lower) {
            if !errors.iter().any(|existing| existing.field == field) {
                errors.push(DraftFieldError {
                    field,
                    message: "duplicate header name (case-insensitive)".to_owned(),
                });
            }
            continue;
        }
        if let Err(message) = store::validate_header_name(name) {
            if !errors.iter().any(|existing| existing.field == field) {
                errors.push(DraftFieldError {
                    field,
                    message: message.to_owned(),
                });
            }
            continue;
        }
        if env_source {
            if let Err(error) = store::validate_env_name(value) {
                if !errors.iter().any(|existing| existing.field == field) {
                    errors.push(draft_error(&error, field));
                }
                continue;
            }
        } else if !store::is_stored_env_source(value)
            && let Err(message) = store::validate_header_value(value)
        {
            if !errors.iter().any(|existing| existing.field == field) {
                errors.push(DraftFieldError {
                    field,
                    message: message.to_owned(),
                });
            }
            continue;
        }
        map.insert(name.clone(), value.clone());
    }
    map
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
        "command" | "transport" | "cwd" => DraftField::Command,
        "args" => DraftField::Args,
        "env" => DraftField::Env,
        "url" => DraftField::Url,
        "auth" => DraftField::Auth,
        "headers" => DraftField::Headers,
        "header_env" => DraftField::HeaderEnv,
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
    Headers,
    HeaderEnv,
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
            Self::Untrusted => "not connected".to_owned(),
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
    /// HTTP headers bound to `@stored` when the server has no primary login.
    StoredHeaders(Vec<String>),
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
            Self::StoredHeaders(headers) if headers.len() == 1 => {
                format!("stored header {}", headers[0])
            }
            Self::StoredHeaders(headers) => format!("{} stored headers", headers.len()),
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
/// browser URL are already safe text; tokens never pass through here. `Debug`
/// redacts the authorization URL because it carries `state` and PKCE fields.
#[derive(Clone, PartialEq, Eq)]
pub struct OAuthView {
    /// True while the sign-in worker is running.
    pub pending: bool,
    /// Full authorization URL offered as a browser fallback, when known.
    pub url: Option<String>,
    /// Safe display lines emitted by the flow (bounded).
    pub lines: Vec<String>,
    /// True when the flow attempted to spawn the system browser opener.
    pub browser_attempted: bool,
    /// Outcome once the browser launch step ran (`None` until reported).
    pub browser_opened: Option<bool>,
    /// Outcome once finished; cleared when taken.
    pub outcome: Option<Result<(), String>>,
}

impl fmt::Debug for OAuthView {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OAuthView")
            .field("pending", &self.pending)
            .field("url", &self.url.as_ref().map(|_| "<redacted>"))
            .field("lines", &self.lines)
            .field("browser_attempted", &self.browser_attempted)
            .field("browser_opened", &self.browser_opened)
            .field("outcome", &self.outcome)
            .finish()
    }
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
    /// Per-header state for HTTP `@stored` headers, in name order.
    pub stored_headers: Vec<(String, bool)>,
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
    /// Monotonic counter bumped on any observable change (server state or saved
    /// configuration).
    fn revision(&self) -> u64;

    /// Servers sorted by name. Never performs I/O or starts a process.
    fn servers(&self) -> Vec<ServerSummary>;

    /// Active credential store label (e.g. `OS keyring` or `file (...)`).
    /// Never performs blocking I/O on the render thread.
    fn store_label(&self) -> String {
        "credential store".to_owned()
    }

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

    /// Probe the committed configuration; never calls a tool.
    fn test(&self, name: &str) -> Result<(), String>;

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

    /// Store one secret for an HTTP `@stored` header. Blocks; callers run it on
    /// a worker thread.
    fn login_header(&self, _name: &str, _header: &str, _value: String) -> Result<(), String> {
        Err("Stored-header sign-in is not available".to_owned())
    }

    /// Submit a manually pasted OAuth callback URL to a pending sign-in run.
    /// Returns `true` when the callback was handed to an active run.
    fn oauth_submit_callback(&self, _name: &str, _url: &str) -> bool {
        false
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
/// discovery, runtime state and admission stay in the session's manager
/// [`crate::mcp::manager::Handle`]. No rule is re-implemented here.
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
    headers: Vec<(String, bool)>,
}

/// One name and exact config entry handed to the status worker.
type LoginSnapshot = Vec<(String, store::Server)>;
type StatusSender = mpsc::Sender<LoginSnapshot>;

const MAX_PROGRESS_LINES: usize = 12;
const MAX_PROGRESS_LINE_CHARS: usize = 512;
/// Maximum preserved length for an OAuth authorization URL (in bytes).
pub(crate) const MAX_OAUTH_URL_BYTES: usize = 16_384;

/// One background OAuth sign-in, bound to the exact reviewed entry.
struct OAuthRun {
    /// Exact entry the sign-in started against; a config change cancels it.
    server: store::Server,
    cancel: Arc<AtomicBool>,
    callback_tx: Mutex<Option<mpsc::Sender<String>>>,
    state: Arc<Mutex<OAuthRunState>>,
}

#[derive(Default)]
struct OAuthRunState {
    finished: bool,
    /// Set when mcp.toml changed while the run was pending: discard the result.
    stale: bool,
    url: Option<String>,
    lines: Vec<String>,
    browser_attempted: bool,
    browser_opened: Option<bool>,
    outcome: Option<Result<(), String>>,
}

/// Single-flight guard for blocking credential writes.
struct LoginGuard {
    set: Arc<Mutex<BTreeSet<String>>>,
    key: String,
}

impl LoginGuard {
    fn acquire(
        set: &Arc<Mutex<BTreeSet<String>>>,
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

/// Strip control characters from an OAuth authorization URL and preserve up to
/// [`MAX_OAUTH_URL_BYTES`] bytes on a UTF-8 boundary (never capped at 512).
fn sanitize_oauth_url(url: &str) -> String {
    let mut out = String::with_capacity(url.len().min(MAX_OAUTH_URL_BYTES));
    for ch in url.trim().chars() {
        if ch.is_control() {
            continue;
        }
        if out.len() + ch.len_utf8() > MAX_OAUTH_URL_BYTES {
            break;
        }
        out.push(ch);
    }
    out
}

fn push_progress_line(lines: &mut Vec<String>, text: &str) {
    let safe = sanitize_progress(text);
    if !safe.is_empty() && lines.len() < MAX_PROGRESS_LINES {
        lines.push(safe);
    }
}

fn apply_oauth_event(state: &mut OAuthRunState, event: oauth::LoginEvent) {
    match event {
        oauth::LoginEvent::Prompt(prompt) => {
            let url = sanitize_oauth_url(&prompt.url);
            state.url = (!url.is_empty()).then_some(url);
            push_progress_line(&mut state.lines, &format!("Resource: {}", prompt.resource));
            push_progress_line(&mut state.lines, &format!("Issuer: {}", prompt.issuer));
            if prompt.scopes.is_empty() {
                push_progress_line(&mut state.lines, "Scopes: (none requested)");
            } else {
                push_progress_line(
                    &mut state.lines,
                    &format!("Scopes: {}", prompt.scopes.join(" ")),
                );
            }
        }
        oauth::LoginEvent::Browser { attempted, opened } => {
            state.browser_attempted = attempted;
            state.browser_opened = Some(opened);
        }
    }
}

/// Shared background status queue and cache, cloneable into OAuth worker
/// threads so sign-in completion refreshes saved-credential state promptly.
#[derive(Clone)]
struct StatusTracker {
    store_path: Option<PathBuf>,
    store_label: Arc<Mutex<String>>,
    cache: Arc<Mutex<BTreeMap<String, LoginCache>>>,
    revision: Arc<AtomicU64>,
    pending: Arc<AtomicUsize>,
    tx: Arc<Mutex<Option<StatusSender>>>,
}

impl StatusTracker {
    fn new(store_path: Option<PathBuf>) -> Self {
        let initial_label = if store_path.is_some() {
            "checking…".to_owned()
        } else {
            "unavailable".to_owned()
        };
        Self {
            store_path,
            store_label: Arc::new(Mutex::new(initial_label)),
            cache: Arc::new(Mutex::new(BTreeMap::new())),
            revision: Arc::new(AtomicU64::new(0)),
            pending: Arc::new(AtomicUsize::new(0)),
            tx: Arc::new(Mutex::new(None)),
        }
    }

    fn is_pending(&self) -> bool {
        self.pending.load(Ordering::SeqCst) > 0
    }

    fn request_refresh(&self, entries: LoginSnapshot) {
        let Some(store_path) = self.store_path.clone() else {
            return;
        };
        let mut guard = self.tx.lock().unwrap();
        if guard.is_none() {
            *guard = Some(start_status_worker(
                store_path,
                self.store_label.clone(),
                self.cache.clone(),
                self.revision.clone(),
                self.pending.clone(),
            ));
        }
        if let Some(sender) = guard.as_ref() {
            self.pending.fetch_add(1, Ordering::SeqCst);
            if sender.send(entries).is_err() {
                self.pending.fetch_sub(1, Ordering::SeqCst);
            }
        }
    }

    fn mark_login(&self, name: &str, state: LoginState, entries: LoginSnapshot) {
        {
            let mut cache = self.cache.lock().unwrap();
            cache.entry(name.to_owned()).or_default().state = Some(state);
        }
        self.revision.fetch_add(1, Ordering::SeqCst);
        self.request_refresh(entries);
    }

    fn mark_logged_out(&self, name: &str, entries: LoginSnapshot) {
        {
            let mut cache = self.cache.lock().unwrap();
            let entry = cache.entry(name.to_owned()).or_default();
            entry.state = Some(LoginState::NotSignedIn);
            for (_, present) in &mut entry.children {
                *present = false;
            }
            for (_, present) in &mut entry.headers {
                *present = false;
            }
        }
        self.revision.fetch_add(1, Ordering::SeqCst);
        self.request_refresh(entries);
    }

    fn mark_child_saved(&self, name: &str, child: &str, entries: LoginSnapshot) {
        {
            let mut cache = self.cache.lock().unwrap();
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
        self.revision.fetch_add(1, Ordering::SeqCst);
        self.request_refresh(entries);
    }

    fn mark_header_saved(&self, name: &str, header: &str, primary: bool, entries: LoginSnapshot) {
        {
            let mut cache = self.cache.lock().unwrap();
            let entry = cache.entry(name.to_owned()).or_default();
            if let Some(slot) = entry
                .headers
                .iter_mut()
                .find(|(item, _)| item.eq_ignore_ascii_case(header))
            {
                slot.1 = true;
            } else {
                entry.headers.push((header.to_owned(), true));
            }
            if primary {
                let all =
                    !entry.headers.is_empty() && entry.headers.iter().all(|(_, present)| *present);
                entry.state = Some(if all {
                    LoginState::SignedIn { expires_at: None }
                } else {
                    LoginState::NotSignedIn
                });
            }
        }
        self.revision.fetch_add(1, Ordering::SeqCst);
        self.request_refresh(entries);
    }
}

fn snapshot_entries(snapshot: &Mutex<Option<store::Snapshot>>) -> LoginSnapshot {
    snapshot
        .lock()
        .unwrap()
        .as_ref()
        .map(|snapshot| {
            snapshot
                .entries()
                .map(|(name, server)| (name.to_owned(), server.clone()))
                .collect()
        })
        .unwrap_or_default()
}

fn start_status_worker(
    store_path: PathBuf,
    store_label: Arc<Mutex<String>>,
    cache: Arc<Mutex<BTreeMap<String, LoginCache>>>,
    revision: Arc<AtomicU64>,
    pending: Arc<AtomicUsize>,
) -> StatusSender {
    let (sender, receiver) = mpsc::channel::<LoginSnapshot>();
    std::thread::spawn(move || {
        while let Ok(mut snapshot) = receiver.recv() {
            let mut drained = 1usize;
            while let Ok(newer) = receiver.try_recv() {
                snapshot = newer;
                drained += 1;
            }
            let label = match crate::mcp::auth::active_store_label_at(&store_path) {
                Ok(label) => label,
                Err(error) => {
                    let safe = sanitize_progress(&error);
                    if safe.is_empty() {
                        "unavailable".to_owned()
                    } else {
                        format!("unavailable ({safe})")
                    }
                }
            };
            *store_label.lock().unwrap() = label;
            let mut next = BTreeMap::new();
            for (name, server) in &snapshot {
                next.insert(name.clone(), compute_login(&store_path, name, server));
            }
            *cache.lock().unwrap() = next;
            revision.fetch_add(1, Ordering::SeqCst);
            pending.fetch_sub(drained, Ordering::SeqCst);
        }
    });
    sender
}

/// True when replacing `old` with `new` orphans HTTP credentials bound to
/// the previous auth kind, client ID, header/prefix or URL.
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

/// Read the saved-credential state of one entry. Blocking (credential store),
/// so it runs only on the status worker thread.
fn compute_login(store_path: &Path, name: &str, server: &store::Server) -> LoginCache {
    match &server.transport {
        store::Transport::Stdio(stdio) => {
            let children = crate::mcp::childkey::stored_children(&stdio.env);
            if children.is_empty() {
                return LoginCache {
                    state: Some(LoginState::NotRequired),
                    children: Vec::new(),
                    headers: Vec::new(),
                };
            }
            let mut states = Vec::with_capacity(children.len());
            let mut unavailable = false;
            for child in &children {
                match crate::mcp::childkey::status_at(store_path, name, stdio, child) {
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
                    reason: "Credential store is unavailable".to_owned(),
                }
            } else if states.iter().all(|(_, present)| *present) {
                LoginState::SignedIn { expires_at: None }
            } else {
                LoginState::NotSignedIn
            };
            LoginCache {
                state: Some(state),
                children: states,
                headers: Vec::new(),
            }
        }
        store::Transport::Http(http) => {
            let stored_headers = http.stored_header_names();
            let mut header_states = Vec::with_capacity(stored_headers.len());
            let mut header_unavailable: Option<String> = None;
            for header in stored_headers {
                match crate::mcp::auth::header_status_at(store_path, name, server, header) {
                    Ok(crate::mcp::auth::Status::SignedIn { .. }) => {
                        header_states.push((header.to_owned(), true));
                    }
                    Ok(crate::mcp::auth::Status::Unavailable { reason }) => {
                        header_states.push((header.to_owned(), false));
                        if header_unavailable.is_none() {
                            header_unavailable = Some(reason);
                        }
                    }
                    Ok(_) => header_states.push((header.to_owned(), false)),
                    Err(reason) => {
                        header_states.push((header.to_owned(), false));
                        if header_unavailable.is_none() {
                            header_unavailable = Some(reason);
                        }
                    }
                }
            }
            let mode = McpDraft::login_mode_of(server);
            let state = match mode {
                LoginMode::NotAvailable => LoginState::NotRequired,
                LoginMode::StoredHeaders(_) => {
                    if let Some(reason) = header_unavailable {
                        LoginState::Unavailable { reason }
                    } else if header_states.iter().all(|(_, present)| *present) {
                        LoginState::SignedIn { expires_at: None }
                    } else {
                        LoginState::NotSignedIn
                    }
                }
                LoginMode::StoredToken | LoginMode::OAuth { .. } | LoginMode::StoredChildren(_) => {
                    match crate::mcp::auth::status_at(store_path, name, server) {
                        crate::mcp::auth::Status::SignedIn { expires_at } => {
                            LoginState::SignedIn { expires_at }
                        }
                        crate::mcp::auth::Status::NotSignedIn => LoginState::NotSignedIn,
                        crate::mcp::auth::Status::Expired => LoginState::Expired,
                        crate::mcp::auth::Status::Unavailable { reason } => {
                            LoginState::Unavailable { reason }
                        }
                        crate::mcp::auth::Status::Anonymous
                        | crate::mcp::auth::Status::Env { .. } => LoginState::NotRequired,
                    }
                }
            };
            LoginCache {
                state: Some(state),
                children: Vec::new(),
                headers: header_states,
            }
        }
    }
}

pub struct Backend {
    handle: crate::mcp::manager::Handle,
    store: Option<store::Store>,
    store_error: Option<String>,
    /// Last observed configuration, kept for cheap list rendering.
    snapshot: Arc<Mutex<Option<store::Snapshot>>>,
    /// Last safe load/validation failure, cleared by a successful load.
    config_error: Mutex<Option<String>>,
    /// One reviewed baseline: the composer is exclusive, so there is never more
    /// than one open draft or confirmation. Mutations commit against it, so a
    /// concurrent edit becomes a conflict instead of touching a replacement
    /// entry.
    baseline: Mutex<Option<Baseline>>,
    handle_revision: AtomicU64,
    /// Saved-credential state and active backend label filled off the UI thread.
    status: StatusTracker,
    /// Background OAuth sign-ins keyed by server name.
    oauth_runs: Arc<Mutex<BTreeMap<String, OAuthRun>>>,
    /// Single-flight guards for blocking credential writes.
    active_logins: Arc<Mutex<BTreeSet<String>>>,
}

impl Backend {
    /// Wrap the session's manager handle and the shared configuration store.
    pub fn new(handle: crate::mcp::manager::Handle) -> Self {
        let (store, store_error) = match store::default_path() {
            Ok(path) => (Some(store::Store::new(path)), None),
            Err(error) => (None, Some(error.to_string())),
        };
        let store_path = store.as_ref().map(|store| store.path().to_path_buf());
        let backend = Self {
            handle,
            store,
            store_error,
            snapshot: Arc::new(Mutex::new(None)),
            config_error: Mutex::new(None),
            baseline: Mutex::new(None),
            handle_revision: AtomicU64::new(u64::MAX),
            status: StatusTracker::new(store_path),
            oauth_runs: Arc::new(Mutex::new(BTreeMap::new())),
            active_logins: Arc::new(Mutex::new(BTreeSet::new())),
        };
        backend.refresh();
        backend
    }

    /// Send the current entries to the status worker (never blocks the UI on
    /// the credential store).
    fn request_status_refresh(&self) {
        self.status
            .request_refresh(snapshot_entries(&self.snapshot));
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
        self.status
            .mark_login(name, state, snapshot_entries(&self.snapshot));
    }

    fn mark_logged_out(&self, name: &str) {
        self.status
            .mark_logged_out(name, snapshot_entries(&self.snapshot));
    }

    fn mark_child_saved(&self, name: &str, child: &str) {
        self.status
            .mark_child_saved(name, child, snapshot_entries(&self.snapshot));
    }

    fn mark_header_saved(&self, name: &str, header: &str, primary: bool) {
        self.status
            .mark_header_saved(name, header, primary, snapshot_entries(&self.snapshot));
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
    fn purge_stdio_secrets(
        &self,
        store_path: &Path,
        name: &str,
        server: &store::Server,
    ) -> Result<(), String> {
        let has_bindings = server
            .stdio()
            .is_some_and(|stdio| !crate::mcp::childkey::stored_children(&stdio.env).is_empty());
        match crate::mcp::childkey::purge_at(store_path, name) {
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
            self.status.revision.fetch_add(1, Ordering::SeqCst);
        }
        self.reconcile_oauth_runs();
        self.request_status_refresh();
    }

    /// Publish a freshly committed snapshot and ask the manager to reconcile.
    fn publish(&self, snapshot: store::Snapshot) {
        *self.snapshot.lock().unwrap() = Some(snapshot);
        *self.config_error.lock().unwrap() = None;
        self.status.revision.fetch_add(1, Ordering::SeqCst);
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
        current.wrapping_add(self.status.revision.load(Ordering::SeqCst))
    }

    fn servers(&self) -> Vec<ServerSummary> {
        let snapshot = self.snapshot.lock().unwrap().clone();
        let Some(snapshot) = snapshot else {
            return Vec::new();
        };
        let cache = self.status.cache.lock().unwrap().clone();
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
                let stored_headers = McpDraft::stored_headers_of(server)
                    .into_iter()
                    .map(|header| {
                        let present = cached
                            .and_then(|entry| {
                                entry
                                    .headers
                                    .iter()
                                    .find(|(item, _)| item.eq_ignore_ascii_case(&header))
                            })
                            .is_some_and(|(_, present)| *present);
                        (header, present)
                    })
                    .collect();
                ServerSummary {
                    name: name.to_owned(),
                    transport: McpDraft::kind_of(server),
                    auth: McpDraft::auth_label(server),
                    state: self.state_of(name, server),
                    note: self.test_note(name),
                    login_mode,
                    login,
                    children,
                    stored_headers,
                }
            })
            .collect()
    }

    fn store_label(&self) -> String {
        self.status.store_label.lock().unwrap().clone()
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
        self.status.revision.fetch_add(1, Ordering::SeqCst);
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
                self.purge_stdio_secrets(store.path(), &session.draft.name, old)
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
                self.purge_stdio_secrets(store.path(), name, server)?;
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

    fn login_stored(&self, name: &str, token: String) -> Result<(), String> {
        let _guard = LoginGuard::acquire(&self.active_logins, format!("stored:{name}"), name)?;
        let store_path = self.store()?.path().to_path_buf();
        let snapshot = self.current_snapshot()?;
        let server = snapshot
            .get(name)
            .ok_or_else(|| format!("Unknown server: {name}"))?;
        if McpDraft::login_mode_of(server) != LoginMode::StoredToken {
            return Err(format!("{name} does not use a saved token"));
        }
        let reviewed = crate::mcp::auth::review_at(&store_path, name)?;
        let cancel = AtomicBool::new(false);
        crate::mcp::auth::login_stored_at(&store_path, &reviewed, token, &cancel)?;
        self.mark_login(name, LoginState::SignedIn { expires_at: None });
        self.handle.reconcile();
        Ok(())
    }

    fn login_child(&self, name: &str, child: &str, token: String) -> Result<(), String> {
        let _guard =
            LoginGuard::acquire(&self.active_logins, format!("child:{name}:{child}"), name)?;
        let store_path = self.store()?.path().to_path_buf();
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
        crate::mcp::childkey::save_at(&store_path, name, stdio, child, &token)
            .map_err(|error| error.to_string())?;
        self.mark_child_saved(name, child);
        self.handle.reconcile();
        Ok(())
    }

    fn login_header(&self, name: &str, header: &str, value: String) -> Result<(), String> {
        let _guard = LoginGuard::acquire(
            &self.active_logins,
            format!("header:{name}:{}", header.to_ascii_lowercase()),
            name,
        )?;
        let store_path = self.store()?.path().to_path_buf();
        let snapshot = self.current_snapshot()?;
        let server = snapshot
            .get(name)
            .ok_or_else(|| format!("Unknown server: {name}"))?;
        if server.http().is_none() {
            return Err(format!("{name} does not use stored headers"));
        }
        let primary = matches!(McpDraft::login_mode_of(server), LoginMode::StoredHeaders(_));
        crate::mcp::auth::login_header_at(&store_path, name, server, header, &value)?;
        self.mark_header_saved(name, header, primary);
        self.handle.reconcile();
        Ok(())
    }

    fn oauth_start(&self, name: &str) -> Result<(), String> {
        let store_path = self.store()?.path().to_path_buf();
        let snapshot = self.current_snapshot()?;
        let server = snapshot
            .get(name)
            .cloned()
            .ok_or_else(|| format!("Unknown server: {name}"))?;
        if !matches!(McpDraft::login_mode_of(&server), LoginMode::OAuth { .. }) {
            return Err(format!("{name} does not use browser sign-in"));
        }
        let reviewed = crate::mcp::auth::review_at(&store_path, name)?;
        let (callback_tx, callback_rx) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let state = Arc::new(Mutex::new(OAuthRunState::default()));
        {
            let mut runs = self.oauth_runs.lock().unwrap();
            // A second browser sign-in supersedes any run still pending for
            // the same server: cancel it and bind the view to the new run.
            if let Some(existing) = runs.remove(name) {
                existing.cancel.store(true, Ordering::SeqCst);
                *existing.callback_tx.lock().unwrap() = None;
            }
            runs.insert(
                name.to_owned(),
                OAuthRun {
                    server,
                    cancel: cancel.clone(),
                    callback_tx: Mutex::new(Some(callback_tx)),
                    state: state.clone(),
                },
            );
        }
        let run_name = name.to_owned();
        let status = self.status.clone();
        let handle = self.handle.clone();
        let snapshot_ref = self.snapshot.clone();
        std::thread::spawn(move || {
            let mut on_event = |event: oauth::LoginEvent| -> Result<(), String> {
                if cancel.load(Ordering::SeqCst) {
                    return Err("sign-in was cancelled".to_owned());
                }
                {
                    let mut guard = state.lock().unwrap();
                    apply_oauth_event(&mut guard, event);
                }
                status.revision.fetch_add(1, Ordering::SeqCst);
                Ok(())
            };
            let params = crate::mcp::auth::OAuthLoginParams {
                open_browser: true,
                manual_callback: Some(callback_rx),
            };
            let result =
                crate::mcp::auth::login_oauth_with(&reviewed, params, &mut on_event, &cancel);
            let succeeded;
            {
                let mut guard = state.lock().unwrap();
                succeeded = !guard.stale && !cancel.load(Ordering::SeqCst) && result.is_ok();
                guard.finished = true;
                guard.outcome = Some(if guard.stale {
                    Err("sign-in cancelled: server configuration changed".to_owned())
                } else {
                    result
                });
            }
            let entries = snapshot_entries(&snapshot_ref);
            if succeeded {
                status.mark_login(
                    &run_name,
                    LoginState::SignedIn { expires_at: None },
                    entries,
                );
                handle.reconcile();
            } else {
                status.revision.fetch_add(1, Ordering::SeqCst);
                status.request_refresh(entries);
            }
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
            browser_attempted: state.browser_attempted,
            browser_opened: state.browser_opened,
            outcome: if state.finished {
                state.outcome.clone()
            } else {
                None
            },
        })
    }

    fn oauth_cancel(&self, name: &str) {
        if let Some(run) = self.oauth_runs.lock().unwrap().remove(name) {
            run.cancel.store(true, Ordering::SeqCst);
            *run.callback_tx.lock().unwrap() = None;
            self.status.revision.fetch_add(1, Ordering::SeqCst);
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
        *run.callback_tx.lock().unwrap() = None;
        run.state.lock().unwrap().outcome.clone()
    }

    fn oauth_submit_callback(&self, name: &str, url: &str) -> bool {
        let trimmed = url.trim();
        if trimmed.is_empty() {
            return false;
        }
        let runs = self.oauth_runs.lock().unwrap();
        let Some(run) = runs.get(name) else {
            return false;
        };
        if run.cancel.load(Ordering::SeqCst) || run.state.lock().unwrap().finished {
            return false;
        }
        let guard = run.callback_tx.lock().unwrap();
        guard
            .as_ref()
            .is_some_and(|tx| tx.send(trimmed.to_owned()).is_ok())
    }

    fn logout(&self, name: &str) -> Result<(), String> {
        let _guard = LoginGuard::acquire(&self.active_logins, format!("logout:{name}"), name)?;
        let store_path = self.store()?.path().to_path_buf();
        let snapshot = self.current_snapshot()?;
        let server = snapshot
            .get(name)
            .ok_or_else(|| format!("Unknown server: {name}"))?;
        let mode = McpDraft::login_mode_of(server);
        match &server.transport {
            store::Transport::Http(_) => {
                if !matches!(
                    mode,
                    LoginMode::StoredToken | LoginMode::OAuth { .. } | LoginMode::StoredHeaders(_)
                ) {
                    return Err(format!("{name} does not use a saved sign-in"));
                }
                self.oauth_cancel(name);
                let result = crate::mcp::auth::logout_at(&store_path, name);
                let signed_out = result.is_ok()
                    || result
                        .as_ref()
                        .err()
                        .is_some_and(|message| message.starts_with("signed out locally;"));
                if signed_out {
                    self.mark_logged_out(name);
                    self.handle.reconcile();
                }
                result
            }
            store::Transport::Stdio(stdio) => {
                if !matches!(mode, LoginMode::StoredChildren(_)) {
                    return Err(format!("{name} does not use stored secrets"));
                }
                crate::mcp::childkey::logout_at(&store_path, name, stdio)
                    .map_err(|error| error.to_string())?;
                self.mark_logged_out(name);
                self.handle.reconcile();
                Ok(())
            }
        }
    }

    fn busy(&self) -> bool {
        if self.handle.busy() || self.status.is_pending() {
            return true;
        }
        self.oauth_runs
            .lock()
            .unwrap()
            .values()
            .any(|run| !run.state.lock().unwrap().finished && !run.cancel.load(Ordering::SeqCst))
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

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
        assert_eq!(ServerState::Untrusted.label(), "not connected");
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
            stored_headers: Vec::new(),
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
            auth: DraftAuth::stored().label(),
            state: ServerState::Untrusted,
            note: None,
            login_mode: LoginMode::StoredToken,
            login: LoginState::NotSignedIn,
            children: Vec::new(),
            stored_headers: Vec::new(),
        };
        assert_eq!(signed.login_label().as_deref(), Some("not signed in"));
        assert_eq!(signed.list_note(), "http · not connected · not signed in");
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
        assert_eq!(DraftAuth::stored().label(), "Saved token");
        assert_eq!(
            DraftAuth::Stored {
                header: "X-API-Key".into(),
                prefix: String::new(),
            }
            .label(),
            "Saved token (X-API-Key)"
        );
        assert_eq!(DraftAuth::oauth("").label(), "OAuth (browser)");
        assert_eq!(
            DraftAuth::oauth("nexi-client").label(),
            "OAuth (browser), client nexi-client"
        );
        assert_eq!(
            DraftAuth::bearer_env("DOCS_TOKEN").label(),
            "Bearer token from DOCS_TOKEN"
        );
        assert_eq!(
            DraftAuth::BearerEnv {
                source: "DOCS_KEY".into(),
                header: "X-API-Key".into(),
                prefix: String::new(),
            }
            .label(),
            "Header X-API-Key from DOCS_KEY"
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
        assert_eq!(
            LoginMode::StoredHeaders(vec!["X-API-Key".into()]).method_label(),
            "stored header X-API-Key"
        );
        assert_eq!(
            LoginMode::StoredHeaders(vec!["X-A".into(), "X-B".into()]).method_label(),
            "2 stored headers"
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
        pub busy: bool,
        pub config_error: Option<String>,
        /// Recorded native sign-in writes. Test-only, in memory.
        pub stored_tokens: Vec<(String, String)>,
        pub child_tokens: Vec<(String, String, String)>,
        pub header_tokens: Vec<(String, String, String)>,
        pub oauth_starts: Vec<String>,
        pub oauth_runs: BTreeMap<String, OAuthView>,
        pub oauth_cancels: Vec<String>,
        pub oauth_callbacks: Vec<(String, String)>,
        pub logouts: Vec<String>,
        pub fail_login: Option<String>,
        pub fail_logout: Option<String>,
        pub store_label: String,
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
                    busy: false,
                    config_error: None,
                    stored_tokens: Vec::new(),
                    child_tokens: Vec::new(),
                    header_tokens: Vec::new(),
                    oauth_starts: Vec::new(),
                    oauth_runs: Default::default(),
                    oauth_cancels: Vec::new(),
                    oauth_callbacks: Vec::new(),
                    logouts: Vec::new(),
                    fail_login: None,
                    fail_logout: None,
                    store_label: "OS keyring".to_owned(),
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
                stored_headers: Vec::new(),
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
                match &mode {
                    LoginMode::StoredChildren(children) => {
                        server.children = children
                            .iter()
                            .map(|child| (child.clone(), false))
                            .collect();
                    }
                    LoginMode::StoredHeaders(headers) => {
                        server.stored_headers = headers
                            .iter()
                            .map(|header| (header.clone(), false))
                            .collect();
                    }
                    _ => {}
                }
                server.login_mode = mode;
                server.login = state;
            }
            guard.rev += 1;
            self.clone()
        }

        pub(crate) fn with_stored_headers(
            self: &Arc<Self>,
            name: &str,
            headers: Vec<(String, bool)>,
        ) -> Arc<Self> {
            let mut guard = self.state.lock().unwrap();
            if let Some(server) = guard.servers.iter_mut().find(|s| s.name == name) {
                server.stored_headers = headers;
            }
            guard.rev += 1;
            self.clone()
        }

        pub(crate) fn with_store_label(self: &Arc<Self>, label: &str) -> Arc<Self> {
            let mut guard = self.state.lock().unwrap();
            guard.store_label = label.to_owned();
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
            let succeeded = result.is_ok();
            let mut had_run = false;
            if let Some(view) = guard.oauth_runs.get_mut(name) {
                view.pending = false;
                view.outcome = Some(result);
                had_run = true;
            }
            if had_run
                && succeeded
                && let Some(server) = guard.servers.iter_mut().find(|s| s.name == name)
            {
                server.login = LoginState::SignedIn { expires_at: None };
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

        pub(crate) fn set_oauth_browser(
            self: &Arc<Self>,
            name: &str,
            attempted: bool,
            opened: bool,
        ) {
            let mut guard = self.state.lock().unwrap();
            if let Some(view) = guard.oauth_runs.get_mut(name) {
                view.browser_attempted = attempted;
                view.browser_opened = Some(opened);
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

        fn store_label(&self) -> String {
            self.state.lock().unwrap().store_label.clone()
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

        fn login_header(&self, name: &str, header: &str, value: String) -> Result<(), String> {
            let mut guard = self.state.lock().unwrap();
            if let Some(message) = guard.fail_login.clone() {
                return Err(message);
            }
            if let Some(server) = guard.servers.iter_mut().find(|s| s.name == name) {
                if let Some(slot) = server
                    .stored_headers
                    .iter_mut()
                    .find(|(item, _)| item.eq_ignore_ascii_case(header))
                {
                    slot.1 = true;
                } else {
                    server.stored_headers.push((header.to_owned(), true));
                }
                if matches!(server.login_mode, LoginMode::StoredHeaders(_)) {
                    let all = !server.stored_headers.is_empty()
                        && server.stored_headers.iter().all(|(_, present)| *present);
                    server.login = if all {
                        LoginState::SignedIn { expires_at: None }
                    } else {
                        LoginState::NotSignedIn
                    };
                }
            }
            guard
                .header_tokens
                .push((name.to_owned(), header.to_owned(), value));
            guard.rev += 1;
            Ok(())
        }

        fn oauth_start(&self, name: &str) -> Result<(), String> {
            let mut guard = self.state.lock().unwrap();
            if let Some(message) = guard.fail_login.clone() {
                return Err(message);
            }
            if let Some(existing) = guard.oauth_runs.remove(name)
                && existing.pending
            {
                guard.oauth_cancels.push(name.to_owned());
            }
            guard.oauth_starts.push(name.to_owned());
            let url = "https://auth.example.org/authorize?state=abc".to_owned();
            guard.oauth_runs.insert(
                name.to_owned(),
                OAuthView {
                    pending: true,
                    url: Some(url),
                    lines: vec![
                        "Resource: https://docs.example.org/mcp".to_owned(),
                        "Issuer: https://issuer.example.org".to_owned(),
                        "Scopes: openid profile".to_owned(),
                    ],
                    browser_attempted: true,
                    browser_opened: Some(true),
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
            guard.oauth_runs.remove(name);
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

        fn oauth_submit_callback(&self, name: &str, url: &str) -> bool {
            let trimmed = url.trim();
            if trimmed.is_empty() {
                return false;
            }
            let mut guard = self.state.lock().unwrap();
            if !guard.oauth_runs.get(name).is_some_and(|view| view.pending) {
                return false;
            }
            guard
                .oauth_callbacks
                .push((name.to_owned(), trimmed.to_owned()));
            guard.rev += 1;
            true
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
                for (_, present) in &mut server.stored_headers {
                    *present = false;
                }
            }
            guard.oauth_runs.remove(name);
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
        http.auth = DraftAuth::bearer_env("DOCS_TOKEN");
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
        bad.auth = DraftAuth::bearer_env("not a name");
        assert_eq!(bad.operation(false).unwrap_err()[0].field, DraftField::Auth);
        let mut bad = http.clone();
        bad.url = "ftp://docs.example.org/mcp".into();
        assert_eq!(bad.operation(false).unwrap_err()[0].field, DraftField::Url);

        // Native auth selections build the store auth table from the draft.
        let mut stored = http.clone();
        stored.auth = DraftAuth::stored();
        match stored.operation(false).unwrap() {
            store::Operation::Add { server, .. } => {
                assert_eq!(server.auth_kind(), "stored");
            }
            other => panic!("{other:?}"),
        }
        let mut oauth = http.clone();
        oauth.auth = DraftAuth::oauth("");
        match oauth.operation(false).unwrap() {
            store::Operation::Add { server, .. } => {
                assert_eq!(server.auth_kind(), "oauth");
                assert_eq!(server.http().unwrap().auth.client_id(), None);
            }
            other => panic!("{other:?}"),
        }
        let mut oauth = http.clone();
        oauth.auth = DraftAuth::oauth(" nexi-client ");
        match oauth.operation(false).unwrap() {
            store::Operation::Add { server, .. } => {
                assert_eq!(server.http().unwrap().auth.client_id(), Some("nexi-client"));
            }
            other => panic!("{other:?}"),
        }
        let mut bad = http.clone();
        bad.auth = DraftAuth::oauth("has space");
        assert_eq!(bad.operation(false).unwrap_err()[0].field, DraftField::Auth);
        // Loopback plain HTTP permits auth; non-loopback stays rejected.
        for loopback in ["http://127.0.0.1:9/mcp", "http://[::1]:9/mcp"] {
            let mut ok = stored.clone();
            ok.url = loopback.into();
            assert!(ok.operation(false).is_ok(), "{loopback}");
        }
        let mut bad = stored.clone();
        bad.url = "http://docs.example.org/mcp".into();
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
        let mut server = store::Server::new_stdio(
            "/opt/bin/docs-mcp",
            vec!["--read-only".into()],
            std::collections::BTreeMap::from([("APP_KEY".to_owned(), "LOCAL_KEY".to_owned())]),
            false,
        );
        if let store::Transport::Stdio(stdio) = &mut server.transport {
            stdio.cwd = Some("/tmp/docs-work".into());
        }
        server.always_loaded = true;
        let mut draft = McpDraft::from_server("docs", &server);
        assert_eq!(draft.name, "docs");
        assert_eq!(draft.transport, Transport::Stdio);
        assert!(!draft.enabled);
        assert!(draft.always_loaded);
        assert_eq!(draft.cwd.as_deref(), Some("/tmp/docs-work"));
        assert_eq!(draft.env, vec![("APP_KEY".into(), "LOCAL_KEY".into())]);
        match draft.operation(true).unwrap() {
            store::Operation::Replace { server, .. } => {
                assert!(server.always_loaded);
                assert_eq!(
                    server.stdio().unwrap().cwd.as_deref(),
                    Some("/tmp/docs-work")
                );
            }
            other => panic!("{other:?}"),
        }
        let mut bad_cwd = draft.clone();
        bad_cwd.cwd = Some("relative/dir".into());
        assert_eq!(
            bad_cwd.operation(true).unwrap_err()[0].field,
            DraftField::Command
        );
        draft.clear_for(Transport::Http);
        assert_eq!(draft.cwd, None);
        let endpoint = store::Endpoint::parse("https://docs.example.org/mcp").unwrap();
        let auth = store::Auth::new_bearer_env("DOCS_TOKEN").unwrap();
        let server = store::Server::new_http("https://docs.example.org/mcp", endpoint, auth, true);
        let draft = McpDraft::from_server("docs", &server);
        assert_eq!(draft.transport, Transport::Http);
        assert_eq!(draft.auth, DraftAuth::bearer_env("DOCS_TOKEN"));
        assert!(draft.allow_all_tools && draft.allow_tools.is_empty());

        let endpoint = store::Endpoint::parse("https://docs.example.org/mcp").unwrap();
        let stored = store::Server::new_http(
            "https://docs.example.org/mcp",
            endpoint.clone(),
            store::Auth::new_stored(),
            true,
        );
        let draft = McpDraft::from_server("docs", &stored);
        assert_eq!(draft.auth, DraftAuth::stored());
        assert_eq!(draft.login_mode(), LoginMode::StoredToken);
        assert_eq!(McpDraft::auth_label(&stored), "Saved token");
        let oauth = store::Server::new_http(
            "https://docs.example.org/mcp",
            endpoint.clone(),
            store::Auth::new_oauth_with(
                Some("nexi-client"),
                Some("CLIENT_SECRET"),
                vec!["read".into(), "write".into()],
                Some(8765),
                Some(120),
            )
            .unwrap(),
            true,
        );
        let draft = McpDraft::from_server("docs", &oauth);
        assert_eq!(
            draft.auth,
            DraftAuth::OAuth {
                client_id: "nexi-client".into(),
                client_secret_env: "CLIENT_SECRET".into(),
                scopes: "read write".into(),
                callback_port: "8765".into(),
                login_timeout_secs: "120".into(),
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
        assert_eq!(draft.auth, DraftAuth::oauth(""));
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
        http.auth = DraftAuth::stored();
        let stored = server(http.clone());
        assert!(!http_credentials_orphaned(&stored, &stored));
        let mut other_url = http.clone();
        other_url.url = "https://other.example.org/mcp".to_owned();
        assert!(http_credentials_orphaned(&stored, &server(other_url)));
        let mut other_header = http.clone();
        other_header.auth = DraftAuth::Stored {
            header: "X-API-Key".into(),
            prefix: String::new(),
        };
        assert!(http_credentials_orphaned(&stored, &server(other_header)));
        let mut oauth = http.clone();
        oauth.auth = DraftAuth::oauth("");
        assert!(http_credentials_orphaned(&stored, &server(oauth)));
        let mut stdio = McpDraft::new("docs");
        stdio.command = "/bin/docs-mcp".to_owned();
        let local = server(stdio);
        assert!(http_credentials_orphaned(&stored, &local));
        assert!(stdio_credentials_orphaned(&local, &stored));
        assert!(!stdio_credentials_orphaned(&stored, &stored));
    }

    #[test]
    fn oauth_event_preserves_long_url_and_tracks_browser_status() {
        let long_suffix = "a".repeat(900);
        let full_url = format!("https://auth.example.org/authorize?state={long_suffix}");
        let mut state = OAuthRunState::default();
        apply_oauth_event(
            &mut state,
            oauth::LoginEvent::Prompt(oauth::LoginPrompt {
                resource: "https://docs.example.org/mcp".into(),
                issuer: "https://auth.example.org".into(),
                scopes: vec!["openid".into(), "offline_access".into()],
                url: format!("  {full_url}\n\r"),
            }),
        );
        assert_eq!(state.url.as_deref(), Some(full_url.as_str()));
        assert!(state.url.as_ref().unwrap().len() > 900);
        assert!(state.lines.iter().any(|line| line.starts_with("Resource:")));
        assert!(state.lines.iter().any(|line| line.starts_with("Issuer:")));
        assert!(
            state
                .lines
                .iter()
                .any(|line| line == "Scopes: openid offline_access")
        );
        assert!(!state.lines.iter().any(|line| line.contains(&long_suffix)));
        assert_eq!(state.browser_opened, None);

        apply_oauth_event(
            &mut state,
            oauth::LoginEvent::Browser {
                attempted: true,
                opened: false,
            },
        );
        assert!(state.browser_attempted);
        assert_eq!(state.browser_opened, Some(false));

        // URLs past MAX_OAUTH_URL_BYTES are capped on a UTF-8 boundary.
        let huge = format!("https://auth.example.org/?q={}", "x".repeat(20_000));
        assert_eq!(sanitize_oauth_url(&huge).len(), MAX_OAUTH_URL_BYTES);

        // Debug redacts the authorization URL.
        let view = OAuthView {
            pending: true,
            url: Some(full_url),
            lines: state.lines,
            browser_attempted: true,
            browser_opened: Some(false),
            outcome: None,
        };
        let debug = format!("{view:?}");
        assert!(!debug.contains(&long_suffix));
        assert!(debug.contains("<redacted>"));
    }

    #[test]
    fn draft_validates_custom_auth_headers_oauth_options_and_redacts_debug() {
        let mut draft = McpDraft::new("api");
        draft.clear_for(Transport::Http);
        draft.url = "https://api.example.org/mcp".into();
        draft.auth = DraftAuth::BearerEnv {
            source: "API_TOKEN".into(),
            header: "X-API-Key".into(),
            prefix: "Token ".into(),
        };
        draft.headers = vec![
            ("X-Tenant".into(), "secret-literal-991".into()),
            ("X-Extra".into(), "@stored".into()),
        ];
        draft.header_env = vec![("X-Env".into(), "EXTRA_ENV".into())];
        let debug = format!("{draft:?}");
        assert!(!debug.contains("secret-literal-991"));
        assert!(debug.contains("<redacted>"));
        assert!(debug.contains("@stored"));

        match draft.operation(false).unwrap() {
            store::Operation::Add { server, .. } => {
                let http = server.http().unwrap();
                assert_eq!(http.auth.effective_header(), Some(("X-API-Key", "Token ")));
                assert_eq!(
                    http.headers.get("X-Tenant").map(String::as_str),
                    Some("secret-literal-991")
                );
                assert_eq!(http.stored_header_names(), vec!["X-Extra"]);
                assert_eq!(
                    http.header_env.get("X-Env").map(String::as_str),
                    Some("EXTRA_ENV")
                );
                let round = McpDraft::from_server("api", &server);
                assert_eq!(round.auth, draft.auth);
                assert_eq!(round.headers.len(), 2);
                assert_eq!(round.header_env, draft.header_env);
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(
            draft.login_mode(),
            LoginMode::StoredHeaders(vec!["X-Extra".into()])
        );

        // Duplicate headers (case-insensitive) fail on Headers.
        let mut dup = draft.clone();
        dup.headers.push(("x-tenant".into(), "other".into()));
        assert_eq!(
            dup.operation(false).unwrap_err()[0].field,
            DraftField::Headers
        );

        // Reserved header fails on Headers.
        let mut reserved = draft.clone();
        reserved
            .headers
            .push(("Host".into(), "evil.example".into()));
        assert_eq!(
            reserved.operation(false).unwrap_err()[0].field,
            DraftField::Headers
        );

        // Collision with auth.header_name() fails on Headers.
        let mut collide = draft.clone();
        collide.headers.push(("x-api-key".into(), "val".into()));
        assert_eq!(
            collide.operation(false).unwrap_err()[0].field,
            DraftField::Headers
        );

        // Invalid OAuth port / timeout / client_secret_env without client_id fail on Auth.
        let mut oauth = McpDraft::new("oauth");
        oauth.clear_for(Transport::Http);
        oauth.url = "https://oauth.example.org/mcp".into();
        oauth.auth = DraftAuth::OAuth {
            client_id: "cid".into(),
            client_secret_env: "CSEC".into(),
            scopes: "read, write  admin".into(),
            callback_port: "9000".into(),
            login_timeout_secs: "180".into(),
        };
        assert_eq!(
            parse_scopes("read, write  admin"),
            vec!["read", "write", "admin"]
        );
        assert!(oauth.operation(false).is_ok());

        let mut bad_port = oauth.clone();
        bad_port.auth = DraftAuth::OAuth {
            client_id: "cid".into(),
            client_secret_env: String::new(),
            scopes: String::new(),
            callback_port: "not-a-port".into(),
            login_timeout_secs: String::new(),
        };
        assert_eq!(
            bad_port.operation(false).unwrap_err()[0].field,
            DraftField::Auth
        );

        let mut bad_secret = oauth.clone();
        bad_secret.auth = DraftAuth::OAuth {
            client_id: String::new(),
            client_secret_env: "CSEC".into(),
            scopes: String::new(),
            callback_port: String::new(),
            login_timeout_secs: String::new(),
        };
        assert_eq!(
            bad_secret.operation(false).unwrap_err()[0].field,
            DraftField::Auth
        );
    }

    #[test]
    fn status_tracker_marks_login_and_clears_pending_after_refresh() {
        let dir = tempfile::tempdir().unwrap();
        let store_path = dir.path().join("mcp.toml");
        let tracker = StatusTracker::new(Some(store_path));
        assert!(!tracker.is_pending());
        let before_rev = tracker.revision.load(Ordering::SeqCst);
        tracker.mark_login(
            "docs",
            LoginState::SignedIn { expires_at: None },
            Vec::new(),
        );
        assert!(tracker.revision.load(Ordering::SeqCst) > before_rev);
        for _ in 0..2000 {
            if !tracker.is_pending() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        assert!(!tracker.is_pending());
        assert_ne!(*tracker.store_label.lock().unwrap(), "checking…");

        // Use an offline tracker (no store_path) to assert eager cache transitions
        // deterministically without racing the background refresh worker.
        let eager = StatusTracker::new(None);
        assert_eq!(*eager.store_label.lock().unwrap(), "unavailable");
        eager.mark_header_saved("oauth", "X-Key", false, Vec::new());
        assert_eq!(eager.cache.lock().unwrap()["oauth"].state, None);
        eager.mark_header_saved("hdr", "X-Key", true, Vec::new());
        assert_eq!(
            eager.cache.lock().unwrap()["hdr"].state,
            Some(LoginState::SignedIn { expires_at: None })
        );
        eager.mark_logged_out("hdr", Vec::new());
        assert_eq!(
            eager.cache.lock().unwrap()["hdr"].state,
            Some(LoginState::NotSignedIn)
        );
        assert_eq!(
            eager.cache.lock().unwrap()["hdr"].headers,
            vec![("X-Key".to_owned(), false)]
        );
        assert!(!eager.is_pending());
    }
}
