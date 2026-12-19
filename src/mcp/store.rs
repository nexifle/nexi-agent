//! MCP configuration schema, validation and credential helpers (contract C2).
//!
//! One store, one validation policy: the CLI, the composer wizard and the
//! per-session manager all consume the types and validators in this module.
//! File I/O, locking and generations live in `persistence` (re-exported
//! below) so there is exactly one configuration model.

mod persistence;
pub(crate) use persistence::{Operation, Snapshot, Store, default_path, resolve_path};

use reqwest::Url;
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::fmt;
use std::net::Ipv6Addr;
use std::os::unix::ffi::OsStrExt;
use toml_edit::{
    Array, Document, DocumentMut, InlineTable, Item, Key, Table, TableLike, TomlError, Value,
};

/// Only configuration version understood by this build.
pub(crate) const VERSION: u32 = 1;
/// Hard cap on configured servers in one file.
pub(crate) const MAX_SERVERS: usize = 32;
/// Hard cap on the serialized file size.
pub(crate) const MAX_FILE_BYTES: usize = 1_048_576;
/// Inclusive timeout bounds in milliseconds.
pub(crate) const MIN_TIMEOUT_MS: u64 = 100;
pub(crate) const MAX_TIMEOUT_MS: u64 = 300_000;
pub(crate) const DEFAULT_STARTUP_TIMEOUT_MS: u64 = 15_000;
pub(crate) const DEFAULT_CALL_TIMEOUT_MS: u64 = 60_000;

/// Configuration/store failure with a safe, user-facing message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Error {
    /// Operator input or field validation; maps to CLI exit code 2.
    Usage {
        field: String,
        message: String,
    },
    /// File content problem at a safe field location.
    Invalid {
        path: String,
        message: String,
    },
    NotFound {
        name: String,
    },
    AlreadyExists {
        name: String,
    },
    /// Wizard baseline no longer matches the file on disk.
    Conflict {
        path: String,
        message: String,
    },
    /// Unsafe file or directory state (links, ownership, permissions).
    Unsafe {
        path: String,
        message: String,
    },
    Limit {
        message: String,
    },
    Busy {
        message: String,
    },
    Io {
        message: String,
    },
    /// Rename succeeded but the parent directory sync failed.
    Durability {
        message: String,
    },
}

impl Error {
    /// CLI maps exactly this variant to exit code 2.
    pub fn is_usage(&self) -> bool {
        matches!(self, Self::Usage { .. })
    }

    /// Field or document location this error belongs to, when it has one.
    pub fn field(&self) -> Option<&str> {
        match self {
            Self::Usage { field, .. } => Some(field),
            Self::Invalid { path, .. } => Some(path),
            _ => None,
        }
    }

    pub(crate) fn usage(field: &str, message: impl Into<String>) -> Self {
        Self::Usage {
            field: field.to_owned(),
            message: message.into(),
        }
    }

    pub(crate) fn invalid(path: impl Into<String>, message: impl Into<String>) -> Self {
        Self::Invalid {
            path: path.into(),
            message: message.into(),
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Usage { field, message } => write!(f, "{field}: {message}"),
            Self::Invalid { path, message }
            | Self::Conflict { path, message }
            | Self::Unsafe { path, message } => write!(f, "{path}: {message}"),
            Self::NotFound { name } => write!(f, "MCP server {name} not found"),
            Self::AlreadyExists { name } => write!(f, "MCP server {name} already exists"),
            Self::Limit { message }
            | Self::Busy { message }
            | Self::Io { message }
            | Self::Durability { message } => f.write_str(message),
        }
    }
}

impl std::error::Error for Error {}

/// Complete validated configuration document (servers sorted by name).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Config {
    pub version: u32,
    pub servers: BTreeMap<String, Server>,
}

/// One configured MCP server. The server name is the map key, not a field.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Server {
    pub transport: Transport,
    pub enabled: bool,
    pub protocol: Protocol,
    pub startup_timeout_ms: u64,
    pub call_timeout_ms: u64,
    /// `None` admits every eligible tool; `Some([])` admits none.
    pub allow_tools: Option<Vec<String>>,
}

impl Server {
    /// Enabled flag plus defaults: auto protocol, 15 s startup, 60 s calls, all tools.
    pub fn with_enabled(transport: Transport, enabled: bool) -> Self {
        Self {
            transport,
            enabled,
            protocol: Protocol::Auto,
            startup_timeout_ms: DEFAULT_STARTUP_TIMEOUT_MS,
            call_timeout_ms: DEFAULT_CALL_TIMEOUT_MS,
            allow_tools: None,
        }
    }

    pub fn new_stdio(
        command: impl Into<String>,
        args: Vec<String>,
        env: BTreeMap<String, String>,
        enabled: bool,
    ) -> Self {
        Self::with_enabled(
            Transport::Stdio(Stdio {
                command: command.into(),
                args,
                env,
            }),
            enabled,
        )
    }

    pub fn new_http(url: impl Into<String>, endpoint: Endpoint, auth: Auth, enabled: bool) -> Self {
        Self::with_enabled(
            Transport::Http(Http {
                url: url.into(),
                endpoint,
                auth,
            }),
            enabled,
        )
    }

    pub fn stdio(&self) -> Option<&Stdio> {
        match &self.transport {
            Transport::Stdio(stdio) => Some(stdio),
            Transport::Http(_) => None,
        }
    }

    pub fn http(&self) -> Option<&Http> {
        match &self.transport {
            Transport::Http(http) => Some(http),
            Transport::Stdio(_) => None,
        }
    }

    pub fn transport_kind(&self) -> &'static str {
        match &self.transport {
            Transport::Stdio(_) => "stdio",
            Transport::Http(_) => "http",
        }
    }

    pub fn auth_kind(&self) -> &'static str {
        match &self.transport {
            Transport::Stdio(_) => "none",
            Transport::Http(http) => http.auth.kind(),
        }
    }
}

/// Transport-specific entry configuration.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Transport {
    Stdio(Stdio),
    Http(Http),
}

/// stdio server: literal argv and explicit child environment bindings.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Stdio {
    pub command: String,
    pub args: Vec<String>,
    /// Child variable name -> parent environment variable name (never a value).
    pub env: BTreeMap<String, String>,
}

/// Streamable HTTP server: validated destination and credential reference.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Http {
    /// Exact validated original URL (no userinfo, query or fragment).
    pub url: String,
    pub endpoint: Endpoint,
    pub auth: Auth,
}

impl Http {
    /// Build from an operator-supplied URL and auth reference, validating both.
    pub fn new(url: impl Into<String>, auth: Auth) -> Result<Self, Error> {
        let url = url.into();
        let endpoint = Endpoint::parse(&url)?;
        auth.validate()?;
        if endpoint.scheme == Scheme::Http && !matches!(auth, Auth::None) {
            return Err(Error::usage("url", "plain HTTP requires anonymous access"));
        }
        Ok(Self {
            url,
            endpoint,
            auth,
        })
    }
}

/// Wire protocol preference: automatic negotiation or an explicit pin.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Protocol {
    Auto,
    V2026_07_28,
    V2025_11_25,
}

impl Protocol {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::V2026_07_28 => "2026-07-28",
            Self::V2025_11_25 => "2025-11-25",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "auto" => Some(Self::Auto),
            "2026-07-28" => Some(Self::V2026_07_28),
            "2025-11-25" => Some(Self::V2025_11_25),
            _ => None,
        }
    }
}

/// HTTP authentication, always a reference, never a secret value.
#[derive(Clone, Debug, PartialEq, Eq)]
// OAuth is the protocol name and each variant mirrors its TOML kind value.
#[allow(clippy::enum_variant_names)]
pub(crate) enum Auth {
    None,
    BearerEnv {
        source: String,
    },
    /// Bearer token held in the OS credential store, never in configuration.
    Stored,
    /// OAuth login whose tokens live in the OS credential store. `client_id`
    /// is an optional pre-registered public client identifier.
    OAuth {
        client_id: Option<String>,
    },
}

impl Auth {
    pub fn kind(&self) -> &'static str {
        match self {
            Self::None => "none",
            Self::BearerEnv { .. } => "bearer_env",
            Self::Stored => "stored",
            Self::OAuth { .. } => "oauth",
        }
    }

    /// Parent environment variable reference; only `bearer_env` has one.
    pub fn source(&self) -> Option<&str> {
        match self {
            Self::None | Self::Stored | Self::OAuth { .. } => None,
            Self::BearerEnv { source } => Some(source),
        }
    }

    /// Pre-registered public OAuth client identifier, when configured.
    pub fn client_id(&self) -> Option<&str> {
        match self {
            Self::OAuth { client_id } => client_id.as_deref(),
            _ => None,
        }
    }

    /// Build a bearer reference, validating the parent environment variable name.
    pub fn new_bearer_env(source: &str) -> Result<Self, Error> {
        validate_env_name(source).map_err(|_| Error::usage("auth", ENV_NAME_MESSAGE))?;
        Ok(Self::BearerEnv {
            source: source.to_owned(),
        })
    }

    /// Authentication backed by the OS credential store.
    pub fn new_stored() -> Self {
        Self::Stored
    }

    /// OAuth authentication with an optional pre-registered public client ID.
    pub fn new_oauth(client_id: Option<&str>) -> Result<Self, Error> {
        match client_id {
            Some(id) => {
                validate_client_id(id).map_err(|message| Error::usage("auth", message))?;
                Ok(Self::OAuth {
                    client_id: Some(id.to_owned()),
                })
            }
            None => Ok(Self::OAuth { client_id: None }),
        }
    }

    /// Re-check the auth reference itself (never touches a credential value).
    pub fn validate(&self) -> Result<(), Error> {
        match self {
            Self::BearerEnv { source } => {
                validate_env_name(source).map_err(|_| Error::usage("auth", ENV_NAME_MESSAGE))
            }
            Self::OAuth {
                client_id: Some(client_id),
            } => validate_client_id(client_id).map_err(|message| Error::usage("auth", message)),
            _ => Ok(()),
        }
    }
}

const ENV_NAME_MESSAGE: &str = "environment variable name must match [A-Za-z_][A-Za-z0-9_]*";

const OAUTH_CLIENT_ID_MESSAGE: &str =
    "client_id must be 1 to 512 printable ASCII characters without spaces";
const MAX_CLIENT_ID_BYTES: usize = 512;
/// Literal stdio env binding source: the child secret lives in the OS
/// credential store, not in a parent environment variable.
pub(crate) const STORED_ENV_SOURCE: &str = "@stored";

/// True when `source` is the literal stored-secret marker, not an env name.
pub(crate) fn is_stored_env_source(source: &str) -> bool {
    source == STORED_ENV_SOURCE
}

fn validate_client_id(client_id: &str) -> Result<(), &'static str> {
    let valid = !client_id.is_empty()
        && client_id.len() <= MAX_CLIENT_ID_BYTES
        && client_id.bytes().all(|byte| (0x21..=0x7e).contains(&byte));
    if valid {
        Ok(())
    } else {
        Err(OAUTH_CLIENT_ID_MESSAGE)
    }
}

/// Field names that would embed a credential value in TOML.
fn is_inline_credential_field(key: &str) -> bool {
    matches!(
        key,
        "token"
            | "access_token"
            | "refresh_token"
            | "id_token"
            | "secret"
            | "client_secret"
            | "password"
            | "authorization"
            | "bearer"
            | "credential"
            | "credentials"
            | "api_key"
            | "value"
    )
}

/// Allowed URL schemes for Streamable HTTP.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Scheme {
    Https,
    Http,
}

impl Scheme {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Https => "https",
            Self::Http => "http",
        }
    }
}

/// Validated Streamable HTTP destination.
///
/// `host` is lowercase without IPv6 brackets; `path` always starts with `/`;
/// `port` is always concrete (443 or 80 by default).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Endpoint {
    pub scheme: Scheme,
    pub host: String,
    pub port: u16,
    pub path: String,
    pub loopback: bool,
}

impl Endpoint {
    /// Parse and validate; errors are operator `url` usage errors.
    pub fn parse(url: &str) -> Result<Self, Error> {
        parse_url(url).map_err(|message| Error::usage("url", message))
    }

    /// Authority (`host:port`), re-adding IPv6 brackets.
    pub fn authority(&self) -> String {
        if self.host.contains(':') {
            format!("[{}]:{}", self.host, self.port)
        } else {
            format!("{}:{}", self.host, self.port)
        }
    }

    /// Canonical URL form of this endpoint.
    pub fn url(&self) -> String {
        format!(
            "{}://{}{}",
            self.scheme.as_str(),
            self.authority(),
            self.path
        )
    }
}

fn parse_url(url: &str) -> Result<Endpoint, &'static str> {
    if url.is_empty() {
        return Err("URL is empty");
    }
    if !url.bytes().all(|b| (0x21..=0x7e).contains(&b)) {
        return Err("URL contains whitespace, control or non-ASCII characters");
    }
    if url.contains('\\') || url.contains('?') || url.contains('#') {
        return Err("URL must not contain backslash, query or fragment");
    }
    let (scheme, rest) = if let Some(rest) = url.strip_prefix("https://") {
        (Scheme::Https, rest)
    } else if let Some(rest) = url.strip_prefix("http://") {
        (Scheme::Http, rest)
    } else {
        return Err("URL must start with https:// (or http:// for numeric loopback)");
    };
    let (authority, path) = match rest.find('/') {
        Some(index) => (&rest[..index], &rest[index..]),
        None => (rest, "/"),
    };
    if authority.is_empty() {
        return Err("URL has no host");
    }
    if authority.contains('@') {
        return Err("URL must not contain userinfo");
    }
    let bracketed = authority.starts_with('[');
    let (host_raw, port_raw) = if bracketed {
        let Some(end) = authority.find(']') else {
            return Err("URL has an unterminated IPv6 host");
        };
        let host = &authority[1..end];
        let after = &authority[end + 1..];
        let port = if let Some(port) = after.strip_prefix(':') {
            Some(port)
        } else if after.is_empty() {
            None
        } else {
            return Err("URL has unexpected characters after the IPv6 host");
        };
        (host, port)
    } else if let Some((host, port)) = authority.rsplit_once(':') {
        (host, Some(port))
    } else {
        (authority, None)
    };
    if host_raw.is_empty() {
        return Err("URL has no host");
    }
    let port = match port_raw {
        Some(text) => parse_port(text)?,
        None if scheme == Scheme::Https => 443,
        None => 80,
    };
    let (host, loopback) = if bracketed {
        if host_raw.contains('%') {
            return Err("URL must not use an IPv6 zone identifier");
        }
        let address: Ipv6Addr = host_raw
            .parse()
            .map_err(|_| "URL has an invalid IPv6 host")?;
        // `::ffff:127.0.0.1` is intentionally not loopback: no plain HTTP.
        (address.to_string(), address == Ipv6Addr::LOCALHOST)
    } else if host_raw.bytes().all(|b| b.is_ascii_digit() || b == b'.') {
        parse_ipv4(host_raw)?
    } else if host_raw.starts_with("0x") || host_raw.starts_with("0X") {
        return Err("URL host is an ambiguous numeric form");
    } else {
        (parse_hostname(host_raw)?, false)
    };
    if scheme == Scheme::Http && !loopback {
        return Err("plain HTTP is allowed only on explicit numeric loopback");
    }
    validate_path(path)?;
    cross_check_parsed(url, scheme, &host, port, path, bracketed)?;
    Ok(Endpoint {
        scheme,
        host,
        port,
        path: path.to_owned(),
        loopback,
    })
}

/// Cross-check raw validation against `reqwest::Url` (the transport's parser)
/// so the reviewed destination and the requested destination agree even for
/// escaped, legacy numeric or dot-segment forms.
fn cross_check_parsed(
    url: &str,
    scheme: Scheme,
    host: &str,
    port: u16,
    path: &str,
    bracketed: bool,
) -> Result<(), &'static str> {
    let parsed = Url::parse(url).map_err(|_| "URL is malformed")?;
    if parsed.scheme() != scheme.as_str() {
        return Err("URL scheme is not supported");
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err("URL must not contain userinfo");
    }
    if parsed.query().is_some() || parsed.fragment().is_some() {
        return Err("URL must not contain query or fragment");
    }
    if parsed.port_or_known_default() != Some(port) {
        return Err("URL port is not normalized");
    }
    if parsed.path() != path {
        return Err("URL path must be normalized without dot segments");
    }
    let parsed_host = parsed.host_str().ok_or("URL has no host")?;
    let host_matches = if bracketed {
        parsed_host
            .strip_prefix('[')
            .and_then(|rest| rest.strip_suffix(']'))
            .and_then(|inner| inner.parse::<Ipv6Addr>().ok())
            .map(|address| address.to_string() == host)
            .unwrap_or(false)
    } else {
        parsed_host == host
    };
    if !host_matches {
        return Err("URL host is not in canonical form");
    }
    Ok(())
}

fn parse_port(text: &str) -> Result<u16, &'static str> {
    if text.is_empty()
        || text.len() > 5
        || !text.bytes().all(|b| b.is_ascii_digit())
        || (text.len() > 1 && text.starts_with('0'))
    {
        return Err("URL port is invalid");
    }
    let port: u32 = text.parse().map_err(|_| "URL port is invalid")?;
    if port == 0 || port > 65_535 {
        return Err("URL port is out of range");
    }
    Ok(port as u16)
}

fn parse_ipv4(host: &str) -> Result<(String, bool), &'static str> {
    let mut octets = [0u8; 4];
    let mut count = 0usize;
    for part in host.split('.') {
        if count == 4 {
            return Err("URL host must be a canonical four-octet IPv4 address");
        }
        if part.is_empty() || part.len() > 3 {
            return Err("URL host must be a canonical four-octet IPv4 address");
        }
        if part.len() > 1 && part.starts_with('0') {
            return Err("URL host has a non-canonical IPv4 octet");
        }
        let value: u16 = part
            .parse()
            .map_err(|_| "URL host must be a canonical four-octet IPv4 address")?;
        if value > 255 {
            return Err("URL host IPv4 octet is out of range");
        }
        octets[count] = value as u8;
        count += 1;
    }
    if count != 4 {
        return Err("URL host must be a canonical four-octet IPv4 address");
    }
    Ok((
        format!("{}.{}.{}.{}", octets[0], octets[1], octets[2], octets[3]),
        octets[0] == 127,
    ))
}

fn parse_hostname(host: &str) -> Result<String, &'static str> {
    if host.len() > 253 {
        return Err("URL host is too long");
    }
    if host.starts_with('.') || host.ends_with('.') || host.contains("..") {
        return Err("URL host has an empty label");
    }
    let mut normalized = String::with_capacity(host.len());
    for label in host.split('.') {
        if label.is_empty() || label.len() > 63 {
            return Err("URL host label is invalid");
        }
        if !label
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        {
            return Err("URL host contains an invalid character");
        }
        if label.starts_with('-') || label.ends_with('-') {
            return Err("URL host label must not start or end with a hyphen");
        }
        if !normalized.is_empty() {
            normalized.push('.');
        }
        normalized.push_str(&label.to_ascii_lowercase());
    }
    Ok(normalized)
}

fn validate_path(path: &str) -> Result<(), &'static str> {
    let bytes = path.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            let valid = index + 2 < bytes.len()
                && bytes[index + 1].is_ascii_hexdigit()
                && bytes[index + 2].is_ascii_hexdigit();
            if !valid {
                return Err("URL path has a malformed percent escape");
            }
            index += 3;
        } else {
            index += 1;
        }
    }
    Ok(())
}

const NAME_MESSAGE: &str = "server name must match [a-z][a-z0-9_-]{0,31}";
const TOOL_NAME_MESSAGE: &str = "tool names must be non-empty, printable and at most 256 bytes";

/// Server name: `[a-z][a-z0-9_-]{0,31}`.
pub(crate) fn validate_name(name: &str) -> Result<(), Error> {
    let mut bytes = name.bytes();
    let valid = match bytes.next() {
        Some(first) if first.is_ascii_lowercase() => {
            name.len() <= 32
                && bytes
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
        }
        _ => false,
    };
    if valid {
        Ok(())
    } else {
        Err(Error::usage("name", NAME_MESSAGE))
    }
}

/// Environment variable name: `[A-Za-z_][A-Za-z0-9_]*`.
pub(crate) fn validate_env_name(name: &str) -> Result<(), Error> {
    let mut bytes = name.bytes();
    let valid = match bytes.next() {
        Some(first) if first.is_ascii_alphabetic() || first == b'_' => {
            name.len() <= 128 && bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_')
        }
        _ => false,
    };
    if valid {
        Ok(())
    } else {
        Err(Error::usage("env", ENV_NAME_MESSAGE))
    }
}

/// Child environment names a stdio binding may never override.
pub(crate) fn forbidden_child_override(child: &str) -> bool {
    child == "PATH" || child.starts_with("LD_") || child.starts_with("DYLD_")
}

/// Validate child -> parent environment bindings, rejecting duplicates and
/// dangerous child overrides.
pub(crate) fn validate_env_bindings(
    bindings: Vec<(String, String)>,
) -> Result<BTreeMap<String, String>, Error> {
    let mut map = BTreeMap::new();
    for (child, source) in bindings {
        validate_env_name(&child)?;
        if !is_stored_env_source(&source) {
            validate_env_name(&source)?;
        }
        if forbidden_child_override(&child) {
            return Err(Error::usage(
                "env",
                format!("{child}: this environment variable cannot be bound"),
            ));
        }
        if map.insert(child.clone(), source).is_some() {
            return Err(Error::usage(
                "env",
                format!("duplicate environment binding for {child}"),
            ));
        }
    }
    Ok(map)
}

/// Validate an exact-name tool allowlist (duplicates, empty or control names).
pub(crate) fn validate_tool_filter(tools: Vec<String>) -> Result<Vec<String>, Error> {
    let mut seen = BTreeSet::new();
    for tool in &tools {
        let valid =
            !tool.is_empty() && tool.len() <= 256 && !tool.chars().any(|ch| ch.is_control());
        if !valid {
            return Err(Error::usage("allow_tools", TOOL_NAME_MESSAGE));
        }
        if !seen.insert(tool.as_str()) {
            return Err(Error::usage(
                "allow_tools",
                "duplicate tool name in allow_tools",
            ));
        }
    }
    Ok(tools)
}

fn validate_timeout(field: &str, value: u64) -> Result<(), Error> {
    if (MIN_TIMEOUT_MS..=MAX_TIMEOUT_MS).contains(&value) {
        Ok(())
    } else {
        Err(Error::usage(
            field,
            format!("timeout must be between {MIN_TIMEOUT_MS} and {MAX_TIMEOUT_MS} ms"),
        ))
    }
}

fn validate_command(command: &str) -> Result<(), Error> {
    if command.is_empty() {
        return Err(Error::usage("command", "program must not be empty"));
    }
    if command.contains('/') && !command.starts_with('/') {
        return Err(Error::usage(
            "command",
            "relative program paths containing '/' are not allowed",
        ));
    }
    Ok(())
}

impl Server {
    /// Re-check every field of an operator- or wizard-supplied entry.
    pub fn validate(&self) -> Result<(), Error> {
        match &self.transport {
            Transport::Stdio(stdio) => {
                validate_command(&stdio.command)?;
                if stdio.args.iter().any(|arg| arg.contains('\0')) {
                    return Err(Error::usage("args", "arguments must not contain NUL bytes"));
                }
                for (child, source) in &stdio.env {
                    validate_env_name(child)?;
                    if !is_stored_env_source(source) {
                        validate_env_name(source)?;
                    }
                    if forbidden_child_override(child) {
                        return Err(Error::usage(
                            "env",
                            format!("{child}: this environment variable cannot be bound"),
                        ));
                    }
                }
            }
            Transport::Http(http) => {
                let endpoint = Endpoint::parse(&http.url)?;
                if endpoint != http.endpoint {
                    return Err(Error::usage("url", "endpoint does not match the URL"));
                }
                http.auth.validate()?;
                if endpoint.scheme == Scheme::Http && !matches!(http.auth, Auth::None) {
                    return Err(Error::usage("url", "plain HTTP requires anonymous access"));
                }
            }
        }
        validate_timeout("startup_timeout_ms", self.startup_timeout_ms)?;
        validate_timeout("call_timeout_ms", self.call_timeout_ms)?;
        if let Some(tools) = &self.allow_tools {
            validate_tool_filter(tools.clone())?;
        }
        Ok(())
    }
}

/// Resolved credential value. Never printed, logged or stored in config.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct Secret(String);

impl Secret {
    /// Build a resolved secret value inside the crate (never from config).
    pub(crate) fn new(value: String) -> Self {
        Self(value)
    }
    pub fn expose(&self) -> &str {
        &self.0
    }

    pub fn into_string(self) -> String {
        self.0
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("<redacted>")
    }
}

impl fmt::Display for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("<redacted>")
    }
}

/// Why a referenced credential or binding cannot be used.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum CredentialError {
    Missing {
        reference: String,
    },
    Blank {
        reference: String,
    },
    Invalid {
        reference: String,
    },
    /// Credential lives outside the environment (OS credential store) and is
    /// resolved by the credential layer, never as anonymous access.
    Unavailable {
        reference: String,
    },
}

impl fmt::Display for CredentialError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Missing { reference } => write!(f, "missing credential ({reference})"),
            Self::Blank { reference } => write!(f, "blank credential ({reference})"),
            Self::Invalid { reference } => write!(f, "invalid credential ({reference})"),
            Self::Unavailable { reference } => {
                write!(f, "credential unavailable ({reference})")
            }
        }
    }
}

impl std::error::Error for CredentialError {}

const MAX_SECRET_BYTES: usize = 8192;

fn bearer_value_usable(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= MAX_SECRET_BYTES
        && value.bytes().all(|b| (0x21..=0x7e).contains(&b))
}

impl Auth {
    /// Resolve the bearer token at use time. No fallback on missing, blank or
    /// header-unsafe values; errors name only the reference.
    pub fn resolve(
        &self,
        lookup: impl FnOnce(&str) -> Option<String>,
    ) -> Result<Option<Secret>, CredentialError> {
        match self {
            Self::None => Ok(None),
            // Stored and OAuth credentials resolve through the credential layer,
            // never from the environment and never as anonymous access.
            Self::Stored => Err(CredentialError::Unavailable {
                reference: "credential store".to_owned(),
            }),
            Self::OAuth { .. } => Err(CredentialError::Unavailable {
                reference: "oauth credential store".to_owned(),
            }),
            Self::BearerEnv { source } => {
                let Some(value) = lookup(source) else {
                    return Err(CredentialError::Missing {
                        reference: source.clone(),
                    });
                };
                if value.trim().is_empty() {
                    return Err(CredentialError::Blank {
                        reference: source.clone(),
                    });
                }
                if !bearer_value_usable(&value) {
                    return Err(CredentialError::Invalid {
                        reference: source.clone(),
                    });
                }
                Ok(Some(Secret(value)))
            }
        }
    }
}

impl Stdio {
    /// Resolve every child -> parent binding into secret values for the child
    /// process environment. Errors name the binding, never a value.
    pub fn resolve_env(
        &self,
        mut lookup: impl FnMut(&str) -> Option<String>,
    ) -> Result<BTreeMap<String, Secret>, CredentialError> {
        let mut resolved = BTreeMap::new();
        for (child, source) in &self.env {
            // Stored child secrets are resolved by the credential layer with the
            // server name; no environment lookup and no partial fallback.
            if is_stored_env_source(source) {
                continue;
            }
            let Some(value) = lookup(source) else {
                return Err(CredentialError::Missing {
                    reference: source.clone(),
                });
            };
            if value.trim().is_empty() {
                return Err(CredentialError::Blank {
                    reference: source.clone(),
                });
            }
            if value.contains('\0') {
                return Err(CredentialError::Invalid {
                    reference: source.clone(),
                });
            }
            resolved.insert(child.clone(), Secret(value));
        }
        Ok(resolved)
    }
}

/// Safe health classification of one configured entry. Shared by the CLI
/// listing, the wizard and the manager so they always agree.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Health {
    Disabled,
    MissingCredential { reference: String },
    InvalidCredential { reference: String },
    MissingEnvironment { child: String, reference: String },
    BlankEnvironment { child: String, reference: String },
    Configured,
}

impl Health {
    /// Short label safe for `nexi mcp list` / `show`.
    pub fn label(&self) -> &'static str {
        match self {
            Self::Disabled => "disabled",
            Self::MissingCredential { .. } => "missing credential",
            Self::InvalidCredential { .. } => "invalid credential",
            Self::MissingEnvironment { .. } | Self::BlankEnvironment { .. } => {
                "missing environment variable"
            }
            Self::Configured => "configured, not connected",
        }
    }

    /// Safe reason text for `nexi mcp test` diagnostics; `None` when usable.
    pub fn reason(&self) -> Option<String> {
        match self {
            Self::MissingCredential { reference } => {
                Some(format!("missing credential ({reference})"))
            }
            Self::InvalidCredential { reference } => {
                Some(format!("invalid credential ({reference})"))
            }
            Self::MissingEnvironment { child, reference } => Some(format!(
                "missing environment variable {reference} for {child}"
            )),
            Self::BlankEnvironment { child, reference } => Some(format!(
                "blank environment variable {reference} for {child}"
            )),
            Self::Disabled | Self::Configured => None,
        }
    }
}

/// Classify an entry using an injected environment lookup (no I/O).
pub(crate) fn health(server: &Server, lookup: &dyn Fn(&str) -> Option<OsString>) -> Health {
    if !server.enabled {
        return Health::Disabled;
    }
    if let Some(http) = server.http() {
        match &http.auth {
            // Stored and OAuth credentials resolve at use; idle health never
            // reads a keyring or credential store.
            Auth::Stored | Auth::OAuth { .. } | Auth::None => {}
            Auth::BearerEnv { source } => {
                return match lookup(source) {
                    None => Health::MissingCredential {
                        reference: source.clone(),
                    },
                    Some(value) => {
                        let bytes = value.as_os_str().as_bytes();
                        if bytes.iter().all(|b| b.is_ascii_whitespace()) {
                            Health::MissingCredential {
                                reference: source.clone(),
                            }
                        } else if !bytes.iter().all(|b| (0x21..=0x7e).contains(b)) {
                            Health::InvalidCredential {
                                reference: source.clone(),
                            }
                        } else {
                            Health::Configured
                        }
                    }
                };
            }
        }
    }
    if let Some(stdio) = server.stdio() {
        for (child, source) in &stdio.env {
            // Stored child secrets are not environment lookups.
            if is_stored_env_source(source) {
                continue;
            }
            match lookup(source) {
                None => {
                    return Health::MissingEnvironment {
                        child: child.clone(),
                        reference: source.clone(),
                    };
                }
                Some(value) => {
                    let bytes = value.as_os_str().as_bytes();
                    if bytes.iter().all(|b| b.is_ascii_whitespace()) {
                        return Health::BlankEnvironment {
                            child: child.clone(),
                            reference: source.clone(),
                        };
                    }
                }
            }
        }
    }
    Health::Configured
}

const SERVER_FIELDS: [&str; 11] = [
    "transport",
    "command",
    "args",
    "env",
    "url",
    "auth",
    "enabled",
    "protocol",
    "startup_timeout_ms",
    "call_timeout_ms",
    "allow_tools",
];

fn line_col(text: &str, offset: usize) -> (usize, usize) {
    let mut line = 1usize;
    let mut column = 1usize;
    for (index, ch) in text.char_indices() {
        if index >= offset {
            break;
        }
        if ch == '\n' {
            line += 1;
            column = 1;
        } else {
            column += 1;
        }
    }
    (line, column)
}

fn item_line(text: &str, key: Option<&Key>, item: &Item) -> usize {
    if let Some(key) = key
        && let Some(range) = key.span()
    {
        return line_col(text, range.start).0;
    }
    if let Some(range) = item.span() {
        return line_col(text, range.start).0;
    }
    1
}

fn invalid_at(server_path: &str, field: &str, message: &str) -> Error {
    Error::invalid(format!("{server_path}.{field}"), message)
}

fn usage_message(error: Error) -> String {
    match error {
        Error::Usage { message, .. } => message,
        other => other.to_string(),
    }
}

impl Config {
    /// Empty configuration (missing file).
    pub(crate) fn empty() -> Self {
        Self {
            version: VERSION,
            servers: BTreeMap::new(),
        }
    }

    /// Decode and validate a complete file, rejecting invalid UTF-8 safely.
    pub(crate) fn from_bytes(bytes: &[u8]) -> Result<Self, Error> {
        let text = std::str::from_utf8(bytes)
            .map_err(|_| Error::invalid("document", "not valid UTF-8"))?;
        Self::parse(text)
    }

    /// Parse and validate a TOML document. Errors carry safe field locations.
    pub(crate) fn parse(text: &str) -> Result<Self, Error> {
        let doc = Document::parse(text).map_err(|error: TomlError| {
            let path = match error.span() {
                Some(span) => {
                    let (line, column) = line_col(text, span.start);
                    format!("line {line}, column {column}")
                }
                None => "document".to_owned(),
            };
            Error::invalid(path, error.message().to_owned())
        })?;
        let root = doc.as_table();
        if root.is_empty() {
            return Ok(Self::empty());
        }
        for (key, item) in root.iter() {
            if key != "version" && key != "servers" {
                let line = item_line(text, root.key(key), item);
                return Err(Error::invalid(
                    format!("line {line}"),
                    "unknown top-level field",
                ));
            }
        }
        let version = root
            .get("version")
            .ok_or_else(|| Error::invalid("version", "version = 1 is required"))?
            .as_integer()
            .ok_or_else(|| Error::invalid("version", "expected integer 1"))?;
        if version != VERSION as i64 {
            return Err(Error::invalid("version", "unsupported version; expected 1"));
        }
        let mut servers = BTreeMap::new();
        if let Some(item) = root.get("servers") {
            let table = item
                .as_table_like()
                .ok_or_else(|| Error::invalid("servers", "expected table"))?;
            if table.len() > MAX_SERVERS {
                return Err(Error::Limit {
                    message: format!("at most {MAX_SERVERS} MCP servers are supported"),
                });
            }
            for (name, entry) in table.iter() {
                if validate_name(name).is_err() {
                    return Err(Error::invalid("servers", "invalid server name"));
                }
                servers.insert(name.to_owned(), parse_server(text, name, entry)?);
            }
        }
        let config = Self {
            version: VERSION,
            servers,
        };
        config.validate()?;
        Ok(config)
    }

    /// Re-validate every entry (in-memory configs and parsed documents).
    pub(crate) fn validate(&self) -> Result<(), Error> {
        if self.version != VERSION {
            return Err(Error::invalid("version", "unsupported version; expected 1"));
        }
        if self.servers.len() > MAX_SERVERS {
            return Err(Error::Limit {
                message: format!("at most {MAX_SERVERS} MCP servers are supported"),
            });
        }
        for (name, server) in &self.servers {
            if validate_name(name).is_err() {
                return Err(Error::invalid("servers", "invalid server name"));
            }
            if let Err(error) = server.validate() {
                let field = error.field().unwrap_or("transport").to_owned();
                return Err(Error::invalid(
                    format!("servers.{name}.{field}"),
                    usage_message(error),
                ));
            }
        }
        Ok(())
    }

    pub(crate) fn get(&self, name: &str) -> Option<&Server> {
        self.servers.get(name)
    }
}

fn parse_server(text: &str, name: &str, item: &Item) -> Result<Server, Error> {
    let path = format!("servers.{name}");
    let table = item
        .as_table_like()
        .ok_or_else(|| Error::invalid(path.clone(), "expected table"))?;
    for (key, value) in table.iter() {
        if !SERVER_FIELDS.contains(&key) {
            let line = item_line(text, table.key(key), value);
            return Err(Error::invalid(
                path.clone(),
                format!("unknown field at line {line}"),
            ));
        }
    }
    let transport = table
        .get("transport")
        .ok_or_else(|| invalid_at(&path, "transport", "transport is required"))?
        .as_str()
        .ok_or_else(|| invalid_at(&path, "transport", "expected string"))?;
    let mut server = match transport {
        "stdio" => parse_stdio(&path, table)?,
        "http" => parse_http(&path, table)?,
        _ => {
            return Err(invalid_at(
                &path,
                "transport",
                "transport must be \"stdio\" or \"http\"",
            ));
        }
    };
    if let Some(item) = table.get("enabled") {
        server.enabled = parse_bool(&path, "enabled", item)?;
    }
    if let Some(item) = table.get("protocol") {
        let text = item
            .as_str()
            .ok_or_else(|| invalid_at(&path, "protocol", "expected string"))?;
        server.protocol = Protocol::parse(text)
            .ok_or_else(|| invalid_at(&path, "protocol", "unsupported protocol"))?;
    }
    if let Some(item) = table.get("startup_timeout_ms") {
        server.startup_timeout_ms = parse_timeout(&path, "startup_timeout_ms", item)?;
    }
    if let Some(item) = table.get("call_timeout_ms") {
        server.call_timeout_ms = parse_timeout(&path, "call_timeout_ms", item)?;
    }
    if let Some(item) = table.get("allow_tools") {
        let tools = parse_string_array(&path, "allow_tools", item)?;
        server.allow_tools = Some(
            validate_tool_filter(tools)
                .map_err(|error| invalid_at(&path, "allow_tools", &usage_message(error)))?,
        );
    }
    Ok(server)
}

fn parse_stdio(path: &str, table: &dyn TableLike) -> Result<Server, Error> {
    for forbidden in ["url", "auth"] {
        if table.get(forbidden).is_some() {
            return Err(invalid_at(
                path,
                forbidden,
                "field is not valid for stdio transport",
            ));
        }
    }
    let command = table
        .get("command")
        .ok_or_else(|| invalid_at(path, "command", "command is required"))?
        .as_str()
        .ok_or_else(|| invalid_at(path, "command", "expected string"))?;
    if command.is_empty() {
        return Err(invalid_at(path, "command", "program must not be empty"));
    }
    let args = match table.get("args") {
        Some(item) => parse_string_array(path, "args", item)?,
        None => Vec::new(),
    };
    let env = match table.get("env") {
        Some(item) => parse_env_table(path, item)?,
        None => BTreeMap::new(),
    };
    Ok(Server::new_stdio(command, args, env, true))
}

fn parse_http(path: &str, table: &dyn TableLike) -> Result<Server, Error> {
    for forbidden in ["command", "args", "env"] {
        if table.get(forbidden).is_some() {
            return Err(invalid_at(
                path,
                forbidden,
                "field is not valid for http transport",
            ));
        }
    }
    let url = table
        .get("url")
        .ok_or_else(|| invalid_at(path, "url", "url is required"))?
        .as_str()
        .ok_or_else(|| invalid_at(path, "url", "expected string"))?;
    let endpoint = Endpoint::parse(url)
        .map_err(|error| Error::invalid(format!("{path}.url"), usage_message(error)))?;
    let auth = match table.get("auth") {
        Some(item) => parse_auth(path, item)?,
        None => Auth::None,
    };
    Ok(Server::new_http(url, endpoint, auth, true))
}

fn parse_env_table(server_path: &str, item: &Item) -> Result<BTreeMap<String, String>, Error> {
    let table = item
        .as_table_like()
        .ok_or_else(|| invalid_at(server_path, "env", "expected table"))?;
    let mut env = BTreeMap::new();
    for (child, value) in table.iter() {
        if validate_env_name(child).is_err() {
            return Err(invalid_at(server_path, "env", ENV_NAME_MESSAGE));
        }
        let child_path = format!("{server_path}.env.{child}");
        if forbidden_child_override(child) {
            return Err(Error::invalid(
                child_path,
                format!("{child}: this environment variable cannot be bound"),
            ));
        }
        let source = value
            .as_str()
            .ok_or_else(|| Error::invalid(child_path.clone(), "expected string"))?;
        if !is_stored_env_source(source) && validate_env_name(source).is_err() {
            return Err(Error::invalid(child_path, ENV_NAME_MESSAGE));
        }
        env.insert(child.to_owned(), source.to_owned());
    }
    Ok(env)
}

fn parse_auth(server_path: &str, item: &Item) -> Result<Auth, Error> {
    let auth_path = format!("{server_path}.auth");
    let table = item
        .as_table_like()
        .ok_or_else(|| invalid_at(server_path, "auth", "expected table"))?;
    for (key, _) in table.iter() {
        if key == "kind" || key == "source" || key == "client_id" {
            continue;
        }
        if is_inline_credential_field(key) {
            return Err(Error::invalid(
                auth_path,
                "inline credentials are not allowed",
            ));
        }
        return Err(Error::invalid(auth_path, "unknown field"));
    }
    let kind = table
        .get("kind")
        .ok_or_else(|| Error::invalid(format!("{auth_path}.kind"), "auth kind is required"))?
        .as_str()
        .ok_or_else(|| Error::invalid(format!("{auth_path}.kind"), "expected string"))?;
    let rejects = |field: &str| {
        Error::invalid(
            format!("{auth_path}.{field}"),
            format!("auth kind {kind} does not take a {field}"),
        )
    };
    match kind {
        "none" | "stored" => {
            if table.get("source").is_some() {
                return Err(rejects("source"));
            }
            if table.get("client_id").is_some() {
                return Err(rejects("client_id"));
            }
            Ok(if kind == "none" {
                Auth::None
            } else {
                Auth::Stored
            })
        }
        "bearer_env" => {
            if table.get("client_id").is_some() {
                return Err(rejects("client_id"));
            }
            let source = table
                .get("source")
                .ok_or_else(|| Error::invalid(format!("{auth_path}.source"), "source is required"))?
                .as_str()
                .ok_or_else(|| Error::invalid(format!("{auth_path}.source"), "expected string"))?;
            if validate_env_name(source).is_err() {
                return Err(Error::invalid(
                    format!("{auth_path}.source"),
                    ENV_NAME_MESSAGE,
                ));
            }
            Ok(Auth::BearerEnv {
                source: source.to_owned(),
            })
        }
        "oauth" => {
            if table.get("source").is_some() {
                return Err(rejects("source"));
            }
            let client_id = match table.get("client_id") {
                Some(item) => {
                    let text = item.as_str().ok_or_else(|| {
                        Error::invalid(format!("{auth_path}.client_id"), "expected string")
                    })?;
                    validate_client_id(text).map_err(|message| {
                        Error::invalid(format!("{auth_path}.client_id"), message)
                    })?;
                    Some(text.to_owned())
                }
                None => None,
            };
            Ok(Auth::OAuth { client_id })
        }
        _ => Err(Error::invalid(
            format!("{auth_path}.kind"),
            "unsupported auth kind",
        )),
    }
}

fn parse_string_array(path: &str, field: &str, item: &Item) -> Result<Vec<String>, Error> {
    let array = item
        .as_array()
        .ok_or_else(|| invalid_at(path, field, "expected array of strings"))?;
    let mut out = Vec::with_capacity(array.len());
    for value in array.iter() {
        let text = value
            .as_str()
            .ok_or_else(|| invalid_at(path, field, "expected array of strings"))?;
        out.push(text.to_owned());
    }
    Ok(out)
}

fn parse_bool(path: &str, field: &str, item: &Item) -> Result<bool, Error> {
    item.as_bool()
        .ok_or_else(|| invalid_at(path, field, "expected boolean"))
}

fn parse_timeout(path: &str, field: &str, item: &Item) -> Result<u64, Error> {
    let value = item
        .as_integer()
        .ok_or_else(|| invalid_at(path, field, "expected integer"))?;
    if value < 0 || value > MAX_TIMEOUT_MS as i64 {
        return Err(invalid_at(
            path,
            field,
            &format!("timeout must be between {MIN_TIMEOUT_MS} and {MAX_TIMEOUT_MS} ms"),
        ));
    }
    Ok(value as u64)
}

impl Operation {
    /// Validate operator-supplied names and payloads before any I/O.
    pub fn validate(&self) -> Result<(), Error> {
        match self {
            Self::Add { name, server } | Self::Replace { name, server } => {
                validate_name(name)?;
                server.validate()?;
            }
            Self::SetAuth { name, auth } => {
                validate_name(name)?;
                auth.validate()?;
            }
            Self::Enable { name } | Self::Disable { name } | Self::Remove { name } => {
                validate_name(name)?;
            }
        }
        Ok(())
    }

    /// Apply against a validated configuration without touching disk.
    pub fn apply(&self, config: &Config) -> Result<Config, Error> {
        self.validate()?;
        let mut next = config.clone();
        match self {
            Self::Add { name, server } => {
                if next.servers.contains_key(name) {
                    return Err(Error::AlreadyExists { name: name.clone() });
                }
                if next.servers.len() >= MAX_SERVERS {
                    return Err(Error::Limit {
                        message: format!("at most {MAX_SERVERS} MCP servers are supported"),
                    });
                }
                next.servers.insert(name.clone(), server.clone());
            }
            Self::Replace { name, server } => {
                if !next.servers.contains_key(name) {
                    return Err(Error::NotFound { name: name.clone() });
                }
                next.servers.insert(name.clone(), server.clone());
            }
            Self::SetAuth { name, auth } => {
                let server = next
                    .servers
                    .get_mut(name)
                    .ok_or_else(|| Error::NotFound { name: name.clone() })?;
                let http = match &mut server.transport {
                    Transport::Http(http) => http,
                    Transport::Stdio(_) => {
                        return Err(Error::usage("auth", "auth applies only to HTTP servers"));
                    }
                };
                if http.endpoint.scheme == Scheme::Http && !matches!(auth, Auth::None) {
                    return Err(Error::usage("auth", "plain HTTP requires anonymous access"));
                }
                http.auth = auth.clone();
            }
            Self::Enable { name } => {
                let server = next
                    .servers
                    .get_mut(name)
                    .ok_or_else(|| Error::NotFound { name: name.clone() })?;
                server.enabled = true;
            }
            Self::Disable { name } => {
                let server = next
                    .servers
                    .get_mut(name)
                    .ok_or_else(|| Error::NotFound { name: name.clone() })?;
                server.enabled = false;
            }
            Self::Remove { name } => {
                if next.servers.remove(name).is_none() {
                    return Err(Error::NotFound { name: name.clone() });
                }
            }
        }
        next.validate()?;
        Ok(next)
    }
}

fn servers_table_mut(root: &mut Table) -> Result<&mut dyn TableLike, Error> {
    root.get_mut("servers")
        .and_then(Item::as_table_like_mut)
        .ok_or_else(|| Error::invalid("servers", "expected table"))
}

/// Patch the baseline document for `op` (toml_edit preserves comments,
/// unrelated entries and ordering) and re-validate the serialized result.
pub(crate) fn apply_operation(
    baseline_bytes: Option<&[u8]>,
    op: &Operation,
) -> Result<(Vec<u8>, Config), Error> {
    op.validate()?;
    let base_config = match baseline_bytes {
        Some(bytes) => Config::from_bytes(bytes)?,
        None => Config::empty(),
    };
    let next_config = op.apply(&base_config)?;
    let text = match baseline_bytes {
        Some(bytes) => {
            std::str::from_utf8(bytes).map_err(|_| Error::invalid("document", "not valid UTF-8"))?
        }
        None => "",
    };
    let mut doc: DocumentMut = text
        .parse()
        .map_err(|error: TomlError| Error::invalid("document", error.message().to_owned()))?;
    patch_document(&mut doc, op)?;
    let serialized = doc.to_string();
    if serialized.len() > MAX_FILE_BYTES {
        return Err(Error::Limit {
            message: format!("configuration exceeds {MAX_FILE_BYTES} bytes"),
        });
    }
    let config = Config::parse(&serialized)?;
    if config != next_config {
        return Err(Error::invalid(
            "document",
            "serialized configuration did not round-trip",
        ));
    }
    Ok((serialized.into_bytes(), config))
}

fn patch_document(doc: &mut DocumentMut, op: &Operation) -> Result<(), Error> {
    let root = doc.as_table_mut();
    match op {
        Operation::Add { name, server } => {
            if root.get("version").is_none() {
                root.insert("version", toml_edit::value(VERSION as i64));
            }
            if root.get("servers").is_none() {
                let mut table = Table::new();
                table.set_implicit(true);
                root.insert("servers", Item::Table(table));
            }
            let servers = servers_table_mut(root)?;
            servers.insert(name, Item::Table(server_table(server)));
        }
        Operation::Replace { name, server } => {
            let servers = servers_table_mut(root)?;
            let item = servers
                .get_mut(name)
                .ok_or_else(|| Error::NotFound { name: name.clone() })?;
            let table = item
                .as_table_like_mut()
                .ok_or_else(|| Error::invalid(format!("servers.{name}"), "expected table"))?;
            write_server(table, server);
        }
        Operation::SetAuth { name, auth } => {
            let servers = servers_table_mut(root)?;
            let item = servers
                .get_mut(name)
                .ok_or_else(|| Error::NotFound { name: name.clone() })?;
            let table = item
                .as_table_like_mut()
                .ok_or_else(|| Error::invalid(format!("servers.{name}"), "expected table"))?;
            set_value(table, "auth", Value::from(auth_table(auth)));
        }
        Operation::Enable { name } => set_enabled_in_doc(root, name, true)?,
        Operation::Disable { name } => set_enabled_in_doc(root, name, false)?,
        Operation::Remove { name } => {
            let empty = {
                let servers = servers_table_mut(root)?;
                if servers.remove(name).is_none() {
                    return Err(Error::NotFound { name: name.clone() });
                }
                servers.is_empty()
            };
            if empty {
                root.remove("servers");
            }
        }
    }
    Ok(())
}

fn set_enabled_in_doc(root: &mut Table, name: &str, enabled: bool) -> Result<(), Error> {
    let servers = servers_table_mut(root)?;
    let item = servers.get_mut(name).ok_or_else(|| Error::NotFound {
        name: name.to_owned(),
    })?;
    let table = item
        .as_table_like_mut()
        .ok_or_else(|| Error::invalid(format!("servers.{name}"), "expected table"))?;
    set_value(table, "enabled", Value::from(enabled));
    Ok(())
}

fn string_array(items: &[String]) -> Array {
    let mut array = Array::new();
    for item in items {
        array.push(item.as_str());
    }
    array
}

fn env_table(env: &BTreeMap<String, String>) -> InlineTable {
    let mut table = InlineTable::new();
    for (child, source) in env {
        table.insert(child.as_str(), Value::from(source.as_str()));
    }
    table
}

fn auth_table(auth: &Auth) -> InlineTable {
    let mut table = InlineTable::new();
    match auth {
        Auth::None => {
            table.insert("kind", Value::from("none"));
        }
        Auth::BearerEnv { source } => {
            table.insert("kind", Value::from("bearer_env"));
            table.insert("source", Value::from(source.as_str()));
        }
        Auth::Stored => {
            table.insert("kind", Value::from("stored"));
        }
        Auth::OAuth { client_id } => {
            table.insert("kind", Value::from("oauth"));
            if let Some(client_id) = client_id {
                table.insert("client_id", Value::from(client_id.as_str()));
            }
        }
    }
    table
}

fn server_table(server: &Server) -> Table {
    let mut table = Table::new();
    write_server(&mut table, server);
    table
}

/// Write the canonical field set for one entry, removing fields that belong
/// to the other transport. Existing untouched keys keep their comments.
fn write_server(table: &mut dyn TableLike, server: &Server) {
    match &server.transport {
        Transport::Stdio(stdio) => {
            table.remove("url");
            table.remove("auth");
            set_value(table, "transport", Value::from("stdio"));
            set_value(table, "command", Value::from(stdio.command.as_str()));
            set_value(table, "args", Value::from(string_array(&stdio.args)));
            set_value(table, "env", Value::from(env_table(&stdio.env)));
        }
        Transport::Http(http) => {
            table.remove("command");
            table.remove("args");
            table.remove("env");
            set_value(table, "transport", Value::from("http"));
            set_value(table, "url", Value::from(http.url.as_str()));
            set_value(table, "auth", Value::from(auth_table(&http.auth)));
        }
    }
    set_value(table, "enabled", Value::from(server.enabled));
    set_value(table, "protocol", Value::from(server.protocol.as_str()));
    set_value(
        table,
        "startup_timeout_ms",
        Value::from(server.startup_timeout_ms as i64),
    );
    set_value(
        table,
        "call_timeout_ms",
        Value::from(server.call_timeout_ms as i64),
    );
    match &server.allow_tools {
        Some(tools) => {
            set_value(table, "allow_tools", Value::from(string_array(tools)));
        }
        None => {
            table.remove("allow_tools");
        }
    }
}

/// Replace a value in place (keeping the key's decor/comments) or insert it.
fn set_value(table: &mut dyn TableLike, key: &str, value: Value) {
    if let Some(Item::Value(existing)) = table.get_mut(key) {
        *existing = value;
        return;
    }
    table.insert(key, Item::Value(value));
}

impl Config {
    /// Canonical TOML serialization (no comments), re-validated.
    #[cfg(test)]
    pub(crate) fn to_bytes(&self) -> Result<Vec<u8>, Error> {
        self.validate()?;
        let mut doc = DocumentMut::new();
        doc.as_table_mut()
            .insert("version", toml_edit::value(VERSION as i64));
        if !self.servers.is_empty() {
            let mut servers = Table::new();
            servers.set_implicit(true);
            for (name, server) in &self.servers {
                servers.insert(name, Item::Table(server_table(server)));
            }
            doc.as_table_mut().insert("servers", Item::Table(servers));
        }
        let serialized = doc.to_string();
        if serialized.len() > MAX_FILE_BYTES {
            return Err(Error::Limit {
                message: format!("configuration exceeds {MAX_FILE_BYTES} bytes"),
            });
        }
        Ok(serialized.into_bytes())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stdio_server() -> Server {
        let mut env = BTreeMap::new();
        env.insert("APP_KEY".to_owned(), "LOCAL_MCP_KEY".to_owned());
        Server::new_stdio(
            "/opt/bin/docs-mcp",
            vec!["--read-only".to_owned(), String::new()],
            env,
            false,
        )
    }

    fn http_server() -> Server {
        let url = "https://docs.example.org/mcp";
        let endpoint = Endpoint::parse(url).unwrap();
        Server::new_http(
            url,
            endpoint,
            Auth::new_bearer_env("DOCS_TOKEN").unwrap(),
            true,
        )
    }

    fn config_with(name: &str, server: Server) -> Config {
        let mut servers = BTreeMap::new();
        servers.insert(name.to_owned(), server);
        Config {
            version: VERSION,
            servers,
        }
    }

    #[test]
    fn error_display_and_classification() {
        let usage = Error::usage("name", "server name must match [a-z][a-z0-9_-]{0,31}");
        assert!(usage.is_usage());
        assert_eq!(usage.field(), Some("name"));
        assert!(usage.to_string().starts_with("name: server name"));

        let invalid = Error::invalid("servers.docs.url", "bad");
        assert!(!invalid.is_usage());
        assert_eq!(invalid.field(), Some("servers.docs.url"));
        assert_eq!(invalid.to_string(), "servers.docs.url: bad");

        assert_eq!(
            Error::NotFound {
                name: "docs".into()
            }
            .to_string(),
            "MCP server docs not found"
        );
        assert_eq!(
            Error::AlreadyExists {
                name: "docs".into()
            }
            .to_string(),
            "MCP server docs already exists"
        );
        for error in [
            Error::Conflict {
                path: "p".into(),
                message: "m".into(),
            },
            Error::Unsafe {
                path: "p".into(),
                message: "m".into(),
            },
        ] {
            assert_eq!(error.to_string(), "p: m");
            assert_eq!(error.field(), None);
            assert!(!error.is_usage());
        }
        for error in [
            Error::Limit {
                message: "l".into(),
            },
            Error::Busy {
                message: "b".into(),
            },
            Error::Io {
                message: "i".into(),
            },
            Error::Durability {
                message: "d".into(),
            },
        ] {
            assert!(!error.is_usage());
            assert!(error.field().is_none());
        }
    }

    #[test]
    fn name_and_env_validators_are_strict_and_do_not_echo_input() {
        for name in ["a", "docs", "a_b-9", &"a".repeat(32)] {
            validate_name(name).unwrap();
        }
        for name in [
            "",
            "A",
            "1docs",
            "-docs",
            "docs.x",
            "docs y",
            &"a".repeat(33),
            "d\u{7}f",
        ] {
            let error = validate_name(name).unwrap_err();
            assert!(error.is_usage());
            assert_eq!(error.field(), Some("name"));
            assert!(error.to_string().contains("server name"));
            if !name.is_empty() {
                assert!(!error.to_string().contains(name));
            }
        }
        for name in ["A", "_x", "a_b1"] {
            validate_env_name(name).unwrap();
        }
        for name in ["", "1A", "A-B", "A B", "A=B"] {
            let error = validate_env_name(name).unwrap_err();
            assert_eq!(error.field(), Some("env"));
            assert!(error.to_string().contains("environment"));
            if name.len() > 1 {
                assert!(!error.to_string().contains(name));
            }
        }
    }

    #[test]
    fn env_bindings_reject_duplicates_and_dangerous_overrides() {
        let map = validate_env_bindings(vec![
            ("APP_KEY".into(), "LOCAL_MCP_KEY".into()),
            ("OTHER".into(), "SOURCE".into()),
        ])
        .unwrap();
        assert_eq!(map.len(), 2);

        let duplicate = validate_env_bindings(vec![
            ("APP_KEY".into(), "A".into()),
            ("APP_KEY".into(), "B".into()),
        ])
        .unwrap_err();
        assert_eq!(duplicate.field(), Some("env"));
        assert!(duplicate.to_string().contains("duplicate"));

        for child in [
            "PATH",
            "LD_PRELOAD",
            "LD_LIBRARY_PATH",
            "DYLD_INSERT_LIBRARIES",
        ] {
            let error = validate_env_bindings(vec![(child.into(), "SOURCE".into())]).unwrap_err();
            assert_eq!(error.field(), Some("env"));
            assert!(error.to_string().contains(child));
        }
    }

    #[test]
    fn tool_filter_rejects_empty_control_and_duplicates() {
        assert_eq!(
            validate_tool_filter(vec!["search".into(), "read".into()]).unwrap(),
            vec!["search".to_owned(), "read".to_owned()]
        );
        assert!(validate_tool_filter(Vec::new()).unwrap().is_empty());
        for tools in [
            vec![String::new()],
            vec!["with\u{7f}control".to_owned()],
            vec!["x".to_owned(), "x".to_owned()],
            vec!["a".repeat(257)],
        ] {
            let error = validate_tool_filter(tools).unwrap_err();
            assert_eq!(error.field(), Some("allow_tools"));
        }
    }

    #[test]
    fn server_validate_reports_exact_usage_fields() {
        let mut server = Server::new_stdio("", Vec::new(), BTreeMap::new(), true);
        assert_eq!(server.validate().unwrap_err().field(), Some("command"));

        server = Server::new_stdio("bin/tool", Vec::new(), BTreeMap::new(), true);
        assert_eq!(server.validate().unwrap_err().field(), Some("command"));

        server = Server::new_stdio("tool", vec!["a\0b".into()], BTreeMap::new(), true);
        assert_eq!(server.validate().unwrap_err().field(), Some("args"));

        let mut env = BTreeMap::new();
        env.insert("PATH".into(), "SOURCE".into());
        server = Server::new_stdio("tool", Vec::new(), env, true);
        assert_eq!(server.validate().unwrap_err().field(), Some("env"));

        server = Server::new_stdio("tool", Vec::new(), BTreeMap::new(), true);
        server.startup_timeout_ms = 99;
        assert_eq!(
            server.validate().unwrap_err().field(),
            Some("startup_timeout_ms")
        );
        server.startup_timeout_ms = 100;
        server.call_timeout_ms = 300_001;
        assert_eq!(
            server.validate().unwrap_err().field(),
            Some("call_timeout_ms")
        );
        server.call_timeout_ms = 300_000;
        server.allow_tools = Some(vec!["a".into(), "a".into()]);
        assert_eq!(server.validate().unwrap_err().field(), Some("allow_tools"));
        server.allow_tools = Some(Vec::new());
        server.validate().unwrap();

        let mut http = http_server();
        let bad_endpoint = Endpoint::parse("https://other.example/mcp").unwrap();
        if let Transport::Http(ref mut inner) = http.transport {
            inner.endpoint = bad_endpoint;
        }
        assert_eq!(http.validate().unwrap_err().field(), Some("url"));

        let plain = Http::new("http://127.0.0.1:8080/mcp", Auth::None).unwrap();
        assert!(plain.endpoint.loopback);
        let error = Http::new(
            "http://127.0.0.1:8080/mcp",
            Auth::BearerEnv {
                source: "TOKEN".into(),
            },
        )
        .unwrap_err();
        assert_eq!(error.field(), Some("url"));
        assert!(error.to_string().contains("HTTP"));
    }

    #[test]
    fn url_validator_accepts_https_and_explicit_loopback_http() {
        let endpoint = Endpoint::parse("https://Docs.Example.org/mcp").unwrap();
        assert_eq!(endpoint.scheme, Scheme::Https);
        assert_eq!(endpoint.host, "docs.example.org");
        assert_eq!(endpoint.port, 443);
        assert_eq!(endpoint.path, "/mcp");
        assert!(!endpoint.loopback);
        assert_eq!(endpoint.authority(), "docs.example.org:443");
        assert_eq!(endpoint.url(), "https://docs.example.org:443/mcp");

        let bare = Endpoint::parse("https://example.org").unwrap();
        assert_eq!(bare.path, "/");
        assert_eq!(bare.port, 443);

        let v6 = Endpoint::parse("https://[::1]:8443/x").unwrap();
        assert_eq!(v6.host, "::1");
        assert_eq!(v6.port, 8443);
        assert!(v6.loopback);
        assert_eq!(v6.authority(), "[::1]:8443");

        let mapped = Endpoint::parse("https://[::ffff:127.0.0.1]/").unwrap();
        assert!(!mapped.loopback);

        let loopback = Endpoint::parse("http://127.0.0.1:8080/mcp").unwrap();
        assert_eq!(loopback.scheme, Scheme::Http);
        assert_eq!(loopback.port, 8080);
        assert!(loopback.loopback);
        let loop8 = Endpoint::parse("http://127.9.8.7/").unwrap();
        assert!(loop8.loopback);
        assert_eq!(loop8.port, 80);
        let v6loop = Endpoint::parse("http://[::1]/").unwrap();
        assert!(v6loop.loopback);

        let percent = Endpoint::parse("https://example.org/a%20b").unwrap();
        assert_eq!(percent.path, "/a%20b");
    }

    #[test]
    fn url_validator_rejects_unsafe_and_ambiguous_forms_without_echo() {
        let rejected = [
            "",
            "docs.example.org/mcp",
            "HTTPS://docs.example.org/mcp",
            "ftp://docs.example.org/mcp",
            "https://",
            "https:///path",
            "https://user@docs.example.org/mcp",
            "https://docs.example.org/mcp?x=1",
            "https://docs.example.org/mcp#frag",
            "https://docs.example.org\\mcp",
            "https://docs.example.org/mcp x",
            "https://docs.example.org/m\u{7f}",
            "https://docs.example.org/\u{e9}",
            "https://docs.example.org./mcp",
            "https://docs.example.org../mcp",
            "https://.example.org/mcp",
            "https://-bad.example.org/mcp",
            "https://bad-.example.org/mcp",
            "https://bad_host.example.org/mcp",
            "https://example.org:0/mcp",
            "https://example.org:/mcp",
            "https://example.org:99999/mcp",
            "https://example.org:abc/mcp",
            "https://example.org:080/mcp",
            "https://example.org%2f/mcp",
            "https://example.org/%2/mcp",
            "https://example.org/%zz/mcp",
            "https://example.org/a/../b",
            "https://example.org/./a",
            "https://example.org/%2e%2e/secret",
            "https://example.org/a\"b",
            "https://example.org/a<b",
            "https://127.0.0.1.5/mcp",
            "https://127.00.0.1/mcp",
            "https://127.1/mcp",
            "https://2130706433/mcp",
            "https://0x7f000001/mcp",
            "https://[::1/mcp",
            "https://[fe80::1%25eth0]/mcp",
            "https://[::zz]/mcp",
            "http://docs.example.org/mcp",
            "http://localhost/mcp",
            "http://[::ffff:127.0.0.1]/mcp",
        ];
        for url in rejected {
            let error = Endpoint::parse(url).unwrap_err();
            assert!(error.is_usage(), "{url}");
            assert_eq!(error.field(), Some("url"), "{url}");
            if !url.is_empty() {
                assert!(!error.to_string().contains(url), "echoed {url}");
            }
        }
        let long_label = format!("https://{}.example.org/", "a".repeat(64));
        assert!(Endpoint::parse(&long_label).is_err());
    }

    #[test]
    fn credentials_resolve_without_leaking_values() {
        assert_eq!(Auth::None.resolve(|_| None).unwrap(), None);

        let missing = Auth::BearerEnv {
            source: "DOCS_TOKEN".into(),
        }
        .resolve(|_| None)
        .unwrap_err();
        assert_eq!(
            missing,
            CredentialError::Missing {
                reference: "DOCS_TOKEN".into()
            }
        );
        assert_eq!(missing.to_string(), "missing credential (DOCS_TOKEN)");

        let blank = Auth::BearerEnv {
            source: "DOCS_TOKEN".into(),
        }
        .resolve(|_| Some(" \t ".into()))
        .unwrap_err();
        assert!(matches!(blank, CredentialError::Blank { .. }));

        for value in ["has space", "line\nbreak", "nul\0byte", "caf\u{e9}"] {
            let invalid = Auth::BearerEnv {
                source: "DOCS_TOKEN".into(),
            }
            .resolve(|_| Some(value.to_owned()))
            .unwrap_err();
            assert!(matches!(invalid, CredentialError::Invalid { .. }));
            assert!(!invalid.to_string().contains(value));
        }

        let secret = Auth::BearerEnv {
            source: "DOCS_TOKEN".into(),
        }
        .resolve(|name| (name == "DOCS_TOKEN").then(|| "secret-value".to_owned()))
        .unwrap()
        .unwrap();
        assert_eq!(secret.expose(), "secret-value");
        assert_eq!(secret.to_string(), "<redacted>");
        assert_eq!(format!("{secret:?}"), "<redacted>");
        assert_eq!(secret.clone().into_string(), "secret-value");

        let server = stdio_server();
        let stdio = server.stdio().unwrap();
        let map = stdio
            .resolve_env(|name| (name == "LOCAL_MCP_KEY").then(|| "value".to_owned()))
            .unwrap();
        assert_eq!(map["APP_KEY"].expose(), "value");
        let missing = stdio.resolve_env(|_| None).unwrap_err();
        assert_eq!(
            missing,
            CredentialError::Missing {
                reference: "LOCAL_MCP_KEY".into()
            }
        );
        let blank = stdio.resolve_env(|_| Some("  ".into())).unwrap_err();
        assert!(matches!(blank, CredentialError::Blank { .. }));
        let invalid = stdio.resolve_env(|_| Some("a\0b".into())).unwrap_err();
        assert!(matches!(invalid, CredentialError::Invalid { .. }));
    }

    #[test]
    fn health_classifies_disabled_and_credential_states() {
        let disabled = Server::with_enabled(
            Transport::Stdio(Stdio {
                command: "/bin/x".into(),
                args: Vec::new(),
                env: BTreeMap::new(),
            }),
            false,
        );
        let none = |_: &str| None;
        let disabled_state = health(&disabled, &none);
        assert_eq!(disabled_state, Health::Disabled);
        assert_eq!(disabled_state.label(), "disabled");
        assert_eq!(disabled_state.reason(), None);

        let http = http_server();
        let missing = health(&http, &none);
        assert_eq!(
            missing,
            Health::MissingCredential {
                reference: "DOCS_TOKEN".into()
            }
        );
        assert_eq!(missing.label(), "missing credential");
        assert_eq!(
            missing.reason().as_deref(),
            Some("missing credential (DOCS_TOKEN)")
        );

        let blank = health(&http, &|_| Some(OsString::from("  ")));
        assert!(matches!(blank, Health::MissingCredential { .. }));

        let invalid = health(&http, &|_| Some(OsString::from("Bearer token value")));
        assert_eq!(
            invalid,
            Health::InvalidCredential {
                reference: "DOCS_TOKEN".into()
            }
        );
        assert_eq!(invalid.label(), "invalid credential");

        let ok = health(&http, &|_| Some(OsString::from("Bearer-token-value")));
        assert_eq!(ok, Health::Configured);
        assert_eq!(ok.label(), "configured, not connected");
        assert_eq!(ok.reason(), None);

        let mut stdio = stdio_server();
        stdio.enabled = true;
        let env_missing = health(&stdio, &none);
        assert_eq!(
            env_missing,
            Health::MissingEnvironment {
                child: "APP_KEY".into(),
                reference: "LOCAL_MCP_KEY".into()
            }
        );
        assert_eq!(env_missing.label(), "missing environment variable");
        assert_eq!(
            env_missing.reason().as_deref(),
            Some("missing environment variable LOCAL_MCP_KEY for APP_KEY")
        );
        let env_blank = health(&stdio, &|_| Some(OsString::from("")));
        assert!(matches!(env_blank, Health::BlankEnvironment { .. }));
        assert_eq!(env_blank.label(), "missing environment variable");
        let env_ok = health(&stdio, &|_| Some(OsString::from("value")));
        assert_eq!(env_ok, Health::Configured);
    }

    const VALID: &str = r#"# top comment
version = 1

# local entry
[servers.local]
transport = "stdio"
command = "/opt/bin/docs-mcp"
args = ["--read-only"]
env = { APP_KEY = "LOCAL_MCP_KEY" }
enabled = false

[servers.docs]
transport = "http"
url = "https://docs.example.org/mcp"
auth = { kind = "bearer_env", source = "DOCS_TOKEN" }
enabled = true
protocol = "auto"
startup_timeout_ms = 15000
call_timeout_ms = 60000
allow_tools = ["search"]
"#;

    #[test]
    fn parses_documented_schema_and_applies_defaults() {
        let config = Config::parse(VALID).unwrap();
        assert_eq!(config.version, 1);
        let names: Vec<&str> = config.servers.keys().map(String::as_str).collect();
        assert_eq!(names, ["docs", "local"]);

        let local = config.get("local").unwrap();
        let stdio = local.stdio().unwrap();
        assert_eq!(stdio.command, "/opt/bin/docs-mcp");
        assert_eq!(stdio.args, ["--read-only"]);
        assert_eq!(stdio.env["APP_KEY"], "LOCAL_MCP_KEY");
        assert!(!local.enabled);
        assert_eq!(local.protocol, Protocol::Auto);
        assert_eq!(local.startup_timeout_ms, 15_000);
        assert_eq!(local.call_timeout_ms, 60_000);
        assert!(local.allow_tools.is_none());
        assert_eq!(local.transport_kind(), "stdio");
        assert_eq!(local.auth_kind(), "none");

        let docs = config.get("docs").unwrap();
        let http = docs.http().unwrap();
        assert_eq!(http.url, "https://docs.example.org/mcp");
        assert_eq!(http.endpoint.host, "docs.example.org");
        assert_eq!(http.endpoint.port, 443);
        assert_eq!(http.auth.source(), Some("DOCS_TOKEN"));
        assert_eq!(docs.protocol, Protocol::Auto);
        assert_eq!(
            docs.allow_tools.as_deref(),
            Some(&["search".to_owned()][..])
        );
        assert_eq!(docs.transport_kind(), "http");
        assert_eq!(docs.auth_kind(), "bearer_env");

        // Defaults for omitted optional fields, and empty allow_tools means none.
        let minimal = Config::parse(
            "version = 1\n[servers.a]\ntransport = \"http\"\nurl = \"https://example.org/m\"\nallow_tools = []\n",
        )
        .unwrap();
        let a = minimal.get("a").unwrap();
        assert!(a.enabled);
        assert_eq!(a.protocol, Protocol::Auto);
        assert_eq!(a.startup_timeout_ms, 15_000);
        assert_eq!(a.call_timeout_ms, 60_000);
        assert_eq!(a.auth_kind(), "none");
        assert_eq!(a.allow_tools, Some(Vec::new()));

        for (text, protocol) in [
            ("2026-07-28", Protocol::V2026_07_28),
            ("2025-11-25", Protocol::V2025_11_25),
        ] {
            let parsed = Config::parse(&format!(
                "version = 1\n[servers.a]\ntransport = \"http\"\nurl = \"https://example.org/m\"\nprotocol = \"{text}\"\n"
            ))
            .unwrap();
            assert_eq!(parsed.get("a").unwrap().protocol, protocol);
            assert_eq!(protocol.as_str(), text);
            assert_eq!(Protocol::parse(text), Some(protocol));
        }
        assert_eq!(Protocol::parse("latest"), None);

        let timeout_bounds = Config::parse(
            "version = 1\n[servers.a]\ntransport = \"http\"\nurl = \"https://example.org/m\"\nstartup_timeout_ms = 100\ncall_timeout_ms = 300000\n",
        )
        .unwrap();
        assert_eq!(timeout_bounds.get("a").unwrap().startup_timeout_ms, 100);
        assert_eq!(timeout_bounds.get("a").unwrap().call_timeout_ms, 300_000);

        for text in ["", "   \n\n", "# only a comment\n# another\n"] {
            let config = Config::parse(text).unwrap();
            assert_eq!(config, Config::empty());
            assert_eq!(config.version, VERSION);
            assert!(config.servers.is_empty());
        }
        assert_eq!(
            Config::from_bytes(b"version = 1\n").unwrap().servers.len(),
            0
        );
    }

    #[test]
    fn to_bytes_round_trips_and_serializes_canonically() {
        let mut config = Config::empty();
        config.servers.insert("local".into(), stdio_server());
        config.servers.insert("docs".into(), http_server());
        let bytes = config.to_bytes().unwrap();
        let text = String::from_utf8(bytes.clone()).unwrap();
        assert!(text.contains("[servers.docs]"), "{text}");
        assert!(text.contains("[servers.local]"), "{text}");
        assert!(text.contains("kind = \"bearer_env\""), "{text}");
        assert_eq!(Config::from_bytes(&bytes).unwrap(), config);
        assert_eq!(Config::empty().to_bytes().unwrap(), b"version = 1\n");
    }

    #[test]
    fn invalid_documents_report_safe_field_locations() {
        let cases: &[(&str, &str, &str)] = &[
            (
                "[servers.local]\ntransport = \"stdio\"\ncommand = \"/bin/x\"\n",
                "version",
                "required",
            ),
            ("version = 2\n", "version", "unsupported"),
            ("version = \"1\"\n", "version", "integer"),
            (
                "version = 1\nfoo = 1\n",
                "line 2",
                "unknown top-level field",
            ),
            (
                "version = 1\n[servers.local]\ntransport = \"stdio\"\ncommand = \"/bin/x\"\nbogus = 1\n",
                "servers.local",
                "unknown field at line",
            ),
            (
                "version = 1\n[servers.Bad]\ntransport = \"stdio\"\ncommand = \"/bin/x\"\n",
                "servers",
                "invalid server name",
            ),
            (
                "version = 1\n[servers.local]\ncommand = \"/bin/x\"\n",
                "servers.local.transport",
                "required",
            ),
            (
                "version = 1\n[servers.local]\ntransport = \"grpc\"\n",
                "servers.local.transport",
                "stdio",
            ),
            (
                "version = 1\n[servers.local]\ntransport = \"stdio\"\n",
                "servers.local.command",
                "required",
            ),
            (
                "version = 1\n[servers.local]\ntransport = \"stdio\"\ncommand = \"\"\n",
                "servers.local.command",
                "empty",
            ),
            (
                "version = 1\n[servers.local]\ntransport = \"stdio\"\ncommand = \"rel/x\"\n",
                "servers.local.command",
                "relative",
            ),
            (
                "version = 1\n[servers.local]\ntransport = \"stdio\"\ncommand = \"/bin/x\"\nurl = \"https://a.example/m\"\n",
                "servers.local.url",
                "stdio",
            ),
            (
                "version = 1\n[servers.local]\ntransport = \"stdio\"\ncommand = \"/bin/x\"\nauth = { kind = \"none\" }\n",
                "servers.local.auth",
                "stdio",
            ),
            (
                "version = 1\n[servers.local]\ntransport = \"http\"\nurl = \"https://a.example/m\"\ncommand = \"/bin/x\"\n",
                "servers.local.command",
                "http",
            ),
            (
                "version = 1\n[servers.local]\ntransport = \"http\"\nurl = \"https://a.example/m\"\nargs = []\n",
                "servers.local.args",
                "http",
            ),
            (
                "version = 1\n[servers.local]\ntransport = \"http\"\nurl = \"https://a.example/m\"\nenv = {}\n",
                "servers.local.env",
                "http",
            ),
            (
                "version = 1\n[servers.local]\ntransport = \"http\"\n",
                "servers.local.url",
                "required",
            ),
            (
                "version = 1\n[servers.local]\ntransport = \"http\"\nurl = \"not a url\"\n",
                "servers.local.url",
                "URL",
            ),
            (
                "version = 1\n[servers.local]\ntransport = \"http\"\nurl = \"http://docs.example.org/m\"\n",
                "servers.local.url",
                "loopback",
            ),
            (
                "version = 1\n[servers.local]\ntransport = \"http\"\nurl = \"http://127.0.0.1:9/m\"\nauth = { kind = \"bearer_env\", source = \"TOKEN\" }\n",
                "servers.local.url",
                "HTTP",
            ),
            (
                "version = 1\n[servers.local]\ntransport = \"http\"\nurl = \"https://a.example/m\"\nauth = { kind = \"mtls\" }\n",
                "servers.local.auth.kind",
                "unsupported auth kind",
            ),
            (
                "version = 1\n[servers.local]\ntransport = \"http\"\nurl = \"https://a.example/m\"\nauth = { source = \"T\" }\n",
                "servers.local.auth.kind",
                "required",
            ),
            (
                "version = 1\n[servers.local]\ntransport = \"http\"\nurl = \"https://a.example/m\"\nauth = { kind = \"none\", source = \"T\" }\n",
                "servers.local.auth.source",
                "none",
            ),
            (
                "version = 1\n[servers.local]\ntransport = \"http\"\nurl = \"https://a.example/m\"\nauth = { kind = \"bearer_env\" }\n",
                "servers.local.auth.source",
                "required",
            ),
            (
                "version = 1\n[servers.local]\ntransport = \"http\"\nurl = \"https://a.example/m\"\nauth = { kind = \"bearer_env\", source = \"1BAD\" }\n",
                "servers.local.auth.source",
                "environment variable",
            ),
            (
                "version = 1\n[servers.local]\ntransport = \"http\"\nurl = \"https://a.example/m\"\nauth = { kind = \"none\", extra = 1 }\n",
                "servers.local.auth",
                "unknown field",
            ),
            (
                "version = 1\n[servers.local]\ntransport = \"stdio\"\ncommand = \"/bin/x\"\nenv = { \"1BAD\" = \"OK\" }\n",
                "servers.local.env",
                "environment variable",
            ),
            (
                "version = 1\n[servers.local]\ntransport = \"stdio\"\ncommand = \"/bin/x\"\nenv = { PATH = \"OK\" }\n",
                "servers.local.env.PATH",
                "PATH",
            ),
            (
                "version = 1\n[servers.local]\ntransport = \"stdio\"\ncommand = \"/bin/x\"\nenv = { OK = \"1BAD\" }\n",
                "servers.local.env.OK",
                "environment variable",
            ),
            (
                "version = 1\n[servers.local]\ntransport = \"stdio\"\ncommand = \"/bin/x\"\nenv = { OK = 1 }\n",
                "servers.local.env.OK",
                "expected string",
            ),
            (
                "version = 1\n[servers.local]\ntransport = \"stdio\"\ncommand = \"/bin/x\"\nargs = \"--x\"\n",
                "servers.local.args",
                "array",
            ),
            (
                "version = 1\n[servers.local]\ntransport = \"stdio\"\ncommand = \"/bin/x\"\nargs = [1]\n",
                "servers.local.args",
                "array",
            ),
            (
                "version = 1\n[servers.local]\ntransport = \"stdio\"\ncommand = \"/bin/x\"\nenabled = \"true\"\n",
                "servers.local.enabled",
                "boolean",
            ),
            (
                "version = 1\n[servers.local]\ntransport = \"stdio\"\ncommand = \"/bin/x\"\nprotocol = \"latest\"\n",
                "servers.local.protocol",
                "unsupported protocol",
            ),
            (
                "version = 1\n[servers.local]\ntransport = \"stdio\"\ncommand = \"/bin/x\"\nprotocol = 1\n",
                "servers.local.protocol",
                "expected string",
            ),
            (
                "version = 1\n[servers.local]\ntransport = \"stdio\"\ncommand = \"/bin/x\"\nstartup_timeout_ms = 99\n",
                "servers.local.startup_timeout_ms",
                "between",
            ),
            (
                "version = 1\n[servers.local]\ntransport = \"stdio\"\ncommand = \"/bin/x\"\ncall_timeout_ms = 300001\n",
                "servers.local.call_timeout_ms",
                "between",
            ),
            (
                "version = 1\n[servers.local]\ntransport = \"stdio\"\ncommand = \"/bin/x\"\nstartup_timeout_ms = \"100\"\n",
                "servers.local.startup_timeout_ms",
                "integer",
            ),
            (
                "version = 1\n[servers.local]\ntransport = \"stdio\"\ncommand = \"/bin/x\"\nallow_tools = \"x\"\n",
                "servers.local.allow_tools",
                "array",
            ),
            (
                "version = 1\n[servers.local]\ntransport = \"stdio\"\ncommand = \"/bin/x\"\nallow_tools = [\"a\", \"a\"]\n",
                "servers.local.allow_tools",
                "duplicate",
            ),
            (
                "version = 1\n[servers.local]\ntransport = \"stdio\"\ncommand = \"/bin/x\"\nallow_tools = [\"\"]\n",
                "servers.local.allow_tools",
                "tool names",
            ),
            ("version = 1\nversion = 1\n", "line ", "duplicate"),
            ("version = 1\n[servers.local\n", "line ", "expected"),
        ];
        for (text, path, needle) in cases {
            let error = Config::parse(text).unwrap_err();
            let actual = error.field().unwrap_or("");
            if *path == "line " {
                assert!(actual.starts_with("line "), "{text}: {actual}");
            } else {
                assert_eq!(actual, *path, "{text}");
            }
            let message = error.to_string();
            assert!(
                message.to_lowercase().contains(&needle.to_lowercase()),
                "{text}\n{message} not matching {needle}"
            );
            for echoed in [
                "grpc",
                "oauth",
                "bogus",
                "Bad",
                "not a url",
                "latest",
                "1BAD",
            ] {
                if !path.ends_with(echoed) {
                    assert!(!message.contains(echoed), "echoed {echoed} in {message}");
                }
            }
        }

        let not_utf8 = Config::from_bytes(&[0x76, 0xff, 0xfe]).unwrap_err();
        assert_eq!(not_utf8.field(), Some("document"));
        assert_eq!(not_utf8.to_string(), "document: not valid UTF-8");

        let syntax = Config::parse("version = 1\n[servers.local]\ncommand = \n").unwrap_err();
        assert!(syntax.field().unwrap().starts_with("line "), "{syntax}");
        assert!(syntax.to_string().contains("column"));
    }

    #[test]
    fn server_count_limit_is_enforced() {
        let build = |count: usize| {
            let mut text = String::from("version = 1\n");
            for index in 0..count {
                text.push_str(&format!(
                    "[servers.s{index}]\ntransport = \"http\"\nurl = \"https://example.org/m\"\n"
                ));
            }
            text
        };
        let ok = Config::parse(&build(32));
        if let Ok(config) = ok {
            assert_eq!(config.servers.len(), 32);
        } else {
            panic!("32 servers should parse");
        }
        let error = Config::parse(&build(33)).unwrap_err();
        assert!(!error.is_usage());
        assert_eq!(error.field(), None);
        assert!(error.to_string().contains("32"));
    }

    #[test]
    fn operation_semantics_and_validation() {
        let base = config_with("local", stdio_server());
        let error = Operation::Add {
            name: "local".into(),
            server: stdio_server(),
        }
        .apply(&base)
        .unwrap_err();
        assert_eq!(
            error,
            Error::AlreadyExists {
                name: "local".into()
            }
        );
        assert!(error.to_string().contains("local"));

        let error = Operation::Replace {
            name: "docs".into(),
            server: http_server(),
        }
        .apply(&base)
        .unwrap_err();
        assert_eq!(
            error,
            Error::NotFound {
                name: "docs".into()
            }
        );

        let error = Operation::SetAuth {
            name: "local".into(),
            auth: Auth::None,
        }
        .apply(&base)
        .unwrap_err();
        assert!(error.is_usage());
        assert_eq!(error.field(), Some("auth"));
        assert!(error.to_string().contains("HTTP"));

        let http_base = config_with("docs", http_server());
        let next = Operation::SetAuth {
            name: "docs".into(),
            auth: Auth::None,
        }
        .apply(&http_base)
        .unwrap();
        assert_eq!(next.get("docs").unwrap().auth_kind(), "none");

        let enabled = Operation::Enable {
            name: "local".into(),
        }
        .apply(&base)
        .unwrap();
        assert!(enabled.get("local").unwrap().enabled);
        let disabled = Operation::Disable {
            name: "local".into(),
        }
        .apply(&enabled)
        .unwrap();
        assert!(!disabled.get("local").unwrap().enabled);
        let again = Operation::Disable {
            name: "local".into(),
        }
        .apply(&disabled)
        .unwrap();
        assert_eq!(again, disabled);

        let removed = Operation::Remove {
            name: "local".into(),
        }
        .apply(&base)
        .unwrap();
        assert!(removed.servers.is_empty());
        let missing_remove = Operation::Remove {
            name: "local".into(),
        }
        .apply(&removed)
        .unwrap_err();
        assert_eq!(
            missing_remove,
            Error::NotFound {
                name: "local".into()
            }
        );

        let bad_name = Operation::Remove { name: "Bad".into() }
            .validate()
            .unwrap_err();
        assert_eq!(bad_name.field(), Some("name"));
        let bad_server = Operation::Add {
            name: "ok".into(),
            server: Server::new_stdio("", Vec::new(), BTreeMap::new(), true),
        }
        .validate()
        .unwrap_err();
        assert_eq!(bad_server.field(), Some("command"));
        let bad_auth = Operation::SetAuth {
            name: "ok".into(),
            auth: Auth::BearerEnv {
                source: "1BAD".into(),
            },
        }
        .validate()
        .unwrap_err();
        assert_eq!(bad_auth.field(), Some("auth"));

        let mut many = Config::empty();
        for index in 0..MAX_SERVERS {
            many.servers.insert(format!("s{index}"), stdio_server());
        }
        let limit = Operation::Add {
            name: "extra".into(),
            server: stdio_server(),
        }
        .apply(&many)
        .unwrap_err();
        assert!(matches!(limit, Error::Limit { .. }));
    }

    #[test]
    fn apply_operation_patches_and_preserves_comments() {
        let (bytes, config) = apply_operation(
            None,
            &Operation::Add {
                name: "local".into(),
                server: stdio_server(),
            },
        )
        .unwrap();
        let text = String::from_utf8(bytes.clone()).unwrap();
        assert!(text.starts_with("version = 1"), "{text}");
        assert!(text.contains("[servers.local]"), "{text}");
        assert_eq!(config.get("local").unwrap(), &stdio_server());
        assert_eq!(Config::from_bytes(&bytes).unwrap(), config);

        let baseline = "# keep this comment\nversion = 1\n\n# alpha stays\n[servers.alpha]\ntransport = \"http\"\nurl = \"https://a.example/m\"\n# enabled toggle\nenabled = true\n";
        let (bytes, config) = apply_operation(
            Some(baseline.as_bytes()),
            &Operation::Add {
                name: "zeta".into(),
                server: stdio_server(),
            },
        )
        .unwrap();
        let text = String::from_utf8(bytes).unwrap();
        assert!(text.contains("# keep this comment"), "{text}");
        assert!(text.contains("# alpha stays"), "{text}");
        assert!(text.contains("# enabled toggle"), "{text}");
        assert!(
            text.find("alpha").unwrap() < text.find("zeta").unwrap(),
            "{text}"
        );
        assert_eq!(config.servers.len(), 2);

        let (bytes, config) = apply_operation(
            Some(text.as_bytes()),
            &Operation::Disable {
                name: "alpha".into(),
            },
        )
        .unwrap();
        let text = String::from_utf8(bytes).unwrap();
        assert!(text.contains("# enabled toggle"), "{text}");
        assert!(text.contains("enabled = false"), "{text}");
        assert!(text.contains("[servers.zeta]"), "{text}");
        assert!(!config.get("alpha").unwrap().enabled);

        let (bytes, config) = apply_operation(
            Some(text.as_bytes()),
            &Operation::SetAuth {
                name: "alpha".into(),
                auth: Auth::BearerEnv {
                    source: "TOKEN".into(),
                },
            },
        )
        .unwrap();
        let text = String::from_utf8(bytes).unwrap();
        assert!(text.contains("kind = \"bearer_env\""), "{text}");
        assert!(text.contains("source = \"TOKEN\""), "{text}");
        assert_eq!(config.get("alpha").unwrap().auth_kind(), "bearer_env");

        let replacement = Server::new_http(
            "https://docs.example.org/mcp",
            Endpoint::parse("https://docs.example.org/mcp").unwrap(),
            Auth::None,
            true,
        );
        let (bytes, config) = apply_operation(
            Some(text.as_bytes()),
            &Operation::Replace {
                name: "zeta".into(),
                server: replacement.clone(),
            },
        )
        .unwrap();
        let text = String::from_utf8(bytes).unwrap();
        assert_eq!(config.get("zeta").unwrap(), &replacement);
        assert!(!text.contains("command ="), "{text}");
        assert!(
            text.contains("url = \"https://docs.example.org/mcp\""),
            "{text}"
        );

        let (bytes, config) = apply_operation(
            Some(text.as_bytes()),
            &Operation::Remove {
                name: "zeta".into(),
            },
        )
        .unwrap();
        let text = String::from_utf8(bytes).unwrap();
        assert!(!text.contains("[servers.zeta]"), "{text}");
        assert!(text.contains("[servers.alpha]"), "{text}");
        assert!(text.contains("# alpha stays"), "{text}");
        assert_eq!(config.servers.len(), 1);

        let single =
            "version = 1\n[servers.only]\ntransport = \"http\"\nurl = \"https://a.example/m\"\n";
        let (bytes, config) = apply_operation(
            Some(single.as_bytes()),
            &Operation::Remove {
                name: "only".into(),
            },
        )
        .unwrap();
        assert_eq!(String::from_utf8(bytes).unwrap(), "version = 1\n");
        assert!(config.servers.is_empty());
    }

    #[test]
    fn apply_operation_rejects_bad_operations_and_invalid_baselines() {
        let baseline =
            "version = 1\n[servers.local]\ntransport = \"stdio\"\ncommand = \"/bin/x\"\n";
        let error = apply_operation(
            Some(baseline.as_bytes()),
            &Operation::Add {
                name: "local".into(),
                server: stdio_server(),
            },
        )
        .unwrap_err();
        assert_eq!(
            error,
            Error::AlreadyExists {
                name: "local".into()
            }
        );
        let error = apply_operation(
            Some(baseline.as_bytes()),
            &Operation::SetAuth {
                name: "local".into(),
                auth: Auth::None,
            },
        )
        .unwrap_err();
        assert!(error.is_usage() && error.to_string().contains("HTTP"));
        let error = apply_operation(
            Some(b"version = 2\n"),
            &Operation::Add {
                name: "x".into(),
                server: stdio_server(),
            },
        )
        .unwrap_err();
        assert_eq!(error.field(), Some("version"));
        let error =
            apply_operation(Some(b"\xff"), &Operation::Remove { name: "x".into() }).unwrap_err();
        assert_eq!(error.field(), Some("document"));

        let mut many = Config::empty();
        for index in 0..MAX_SERVERS {
            many.servers.insert(format!("s{index}"), http_server());
        }
        let bytes = many.to_bytes().unwrap();
        let error = apply_operation(
            Some(&bytes),
            &Operation::Add {
                name: "extra".into(),
                server: http_server(),
            },
        )
        .unwrap_err();
        assert!(matches!(error, Error::Limit { .. }));
    }

    #[test]
    fn stored_and_oauth_auth_parse_validate_and_serialize() {
        let stored = Config::parse(
            "version = 1\n[servers.a]\ntransport = \"http\"\nurl = \"https://a.example/m\"\nauth = { kind = \"stored\" }\n",
        )
        .unwrap();
        let server = stored.get("a").unwrap();
        assert_eq!(server.auth_kind(), "stored");
        let auth = &server.http().unwrap().auth;
        assert_eq!(auth, &Auth::Stored);
        assert_eq!(auth.client_id(), None);
        assert_eq!(auth.source(), None);
        assert!(auth.validate().is_ok());

        let dynamic = Config::parse(
            "version = 1\n[servers.a]\ntransport = \"http\"\nurl = \"https://a.example/m\"\nauth = { kind = \"oauth\" }\n",
        )
        .unwrap();
        let auth = &dynamic.get("a").unwrap().http().unwrap().auth;
        assert_eq!(auth, &Auth::OAuth { client_id: None });
        assert_eq!(auth.kind(), "oauth");
        assert_eq!(auth.client_id(), None);
        assert_eq!(auth.source(), None);

        let public = Config::parse(
            "version = 1\n[servers.a]\ntransport = \"http\"\nurl = \"https://a.example/m\"\nauth = { kind = \"oauth\", client_id = \"nexi-public\" }\n",
        )
        .unwrap();
        let auth = &public.get("a").unwrap().http().unwrap().auth;
        assert_eq!(
            auth,
            &Auth::OAuth {
                client_id: Some("nexi-public".into())
            }
        );
        assert_eq!(auth.client_id(), Some("nexi-public"));

        assert_eq!(Auth::new_stored(), Auth::Stored);
        assert_eq!(
            Auth::new_oauth(None).unwrap(),
            Auth::OAuth { client_id: None }
        );
        assert_eq!(
            Auth::new_oauth(Some("client-1")).unwrap(),
            Auth::OAuth {
                client_id: Some("client-1".into())
            }
        );
        assert!(Auth::new_oauth(Some(&"a".repeat(512))).is_ok());
        for bad in [
            "",
            "has space",
            "line\nbreak",
            "caf\u{e9}",
            "a\tb",
            &"a".repeat(513),
        ] {
            let error = Auth::new_oauth(Some(bad)).unwrap_err();
            assert!(error.is_usage());
            assert_eq!(error.field(), Some("auth"));
            assert!(error.to_string().contains("client_id"));
        }

        // No inline credentials or mixed fields in an auth table.
        let rejected: &[(&str, &str, &str)] = &[
            (
                "{ kind = \"stored\", source = \"T\" }",
                "servers.a.auth.source",
                "does not take a source",
            ),
            (
                "{ kind = \"stored\", client_id = \"c\" }",
                "servers.a.auth.client_id",
                "does not take a client_id",
            ),
            (
                "{ kind = \"stored\", token = \"CANARY_TOKEN\" }",
                "servers.a.auth",
                "inline credentials are not allowed",
            ),
            (
                "{ kind = \"stored\", client_secret = \"CANARY_SECRET\" }",
                "servers.a.auth",
                "inline credentials are not allowed",
            ),
            (
                "{ kind = \"oauth\", source = \"T\" }",
                "servers.a.auth.source",
                "does not take a source",
            ),
            (
                "{ kind = \"oauth\", client_secret = \"CANARY_SECRET\" }",
                "servers.a.auth",
                "inline credentials are not allowed",
            ),
            (
                "{ kind = \"oauth\", access_token = \"CANARY_TOKEN\" }",
                "servers.a.auth",
                "inline credentials are not allowed",
            ),
            (
                "{ kind = \"oauth\", refresh_token = \"CANARY_TOKEN\" }",
                "servers.a.auth",
                "inline credentials are not allowed",
            ),
            (
                "{ kind = \"oauth\", password = \"CANARY_TOKEN\" }",
                "servers.a.auth",
                "inline credentials are not allowed",
            ),
            (
                "{ kind = \"oauth\", client_id = \"\" }",
                "servers.a.auth.client_id",
                "client_id",
            ),
            (
                "{ kind = \"oauth\", client_id = \"has space\" }",
                "servers.a.auth.client_id",
                "client_id",
            ),
            (
                "{ kind = \"oauth\", client_id = \"caf\u{e9}\" }",
                "servers.a.auth.client_id",
                "client_id",
            ),
            (
                "{ kind = \"oauth\", client_id = 1 }",
                "servers.a.auth.client_id",
                "expected string",
            ),
            (
                "{ kind = \"none\", client_id = \"c\" }",
                "servers.a.auth.client_id",
                "does not take a client_id",
            ),
            (
                "{ kind = \"bearer_env\", source = \"TOKEN\", client_id = \"c\" }",
                "servers.a.auth.client_id",
                "does not take a client_id",
            ),
            (
                "{ kind = \"oauth\", extra = 1 }",
                "servers.a.auth",
                "unknown field",
            ),
        ];
        for (auth, path, needle) in rejected {
            let text = format!(
                "version = 1\n[servers.a]\ntransport = \"http\"\nurl = \"https://a.example/m\"\nauth = {auth}\n"
            );
            let error = Config::parse(&text).unwrap_err();
            assert_eq!(error.field().unwrap_or(""), *path, "{auth}: {error}");
            assert!(error.to_string().contains(needle), "{auth}: {error}");
            assert!(
                !error.to_string().contains("CANARY"),
                "{auth}: echoed secret"
            );
        }

        // Stored and OAuth require HTTPS; plain loopback HTTP stays anonymous.
        for kind in ["stored", "oauth"] {
            let text = format!(
                "version = 1\n[servers.a]\ntransport = \"http\"\nurl = \"http://127.0.0.1:9/m\"\nauth = {{ kind = \"{kind}\" }}\n"
            );
            let error = Config::parse(&text).unwrap_err();
            assert_eq!(error.field(), Some("servers.a.url"));
            assert!(error.to_string().contains("HTTP"));
        }
        for auth in [
            Auth::Stored,
            Auth::OAuth { client_id: None },
            Auth::OAuth {
                client_id: Some("public-client".into()),
            },
        ] {
            let error = Http::new("http://127.0.0.1:9/m", auth.clone()).unwrap_err();
            assert_eq!(error.field(), Some("url"));
            assert!(error.to_string().contains("HTTP"));
            assert!(Http::new("https://a.example/m", auth.clone()).is_ok());

            // Constructors/operations re-validate the reference.
            let mut config = Config::empty();
            let url = "https://docs.example.org/mcp";
            config.servers.insert(
                "docs".into(),
                Server::new_http(url, Endpoint::parse(url).unwrap(), auth.clone(), true),
            );
            let bytes = config.to_bytes().unwrap();
            let text = String::from_utf8(bytes.clone()).unwrap();
            assert!(text.contains(auth.kind()), "{text}");
            assert!(!text.contains("token"), "{text}");
            assert!(!text.contains("secret"), "{text}");
            assert_eq!(Config::from_bytes(&bytes).unwrap(), config);
        }
        let invalid = Auth::OAuth {
            client_id: Some("has space".into()),
        };
        assert_eq!(invalid.validate().unwrap_err().field(), Some("auth"));
        let op = Operation::SetAuth {
            name: "docs".into(),
            auth: invalid,
        };
        assert_eq!(op.validate().unwrap_err().field(), Some("auth"));
        assert_eq!(
            op.apply(&Config::empty()).unwrap_err().field(),
            Some("auth")
        );
    }

    #[test]
    fn stored_and_oauth_resolve_fail_closed_and_health_is_pure() {
        let error = Auth::Stored.resolve(|_| Some("token".into())).unwrap_err();
        assert_eq!(
            error,
            CredentialError::Unavailable {
                reference: "credential store".into()
            }
        );
        assert_eq!(
            error.to_string(),
            "credential unavailable (credential store)"
        );
        let error = Auth::OAuth { client_id: None }
            .resolve(|_| Some("token".into()))
            .unwrap_err();
        assert!(matches!(error, CredentialError::Unavailable { .. }));
        assert!(error.to_string().contains("oauth credential store"));

        let url = "https://docs.example.org/mcp";
        for auth in [
            Auth::Stored,
            Auth::OAuth { client_id: None },
            Auth::OAuth {
                client_id: Some("public-client".into()),
            },
        ] {
            let server = Server::new_http(url, Endpoint::parse(url).unwrap(), auth, true);
            // No environment lookup, no keyring and no other I/O at idle.
            let state = health(&server, &|_: &str| -> Option<OsString> {
                panic!("idle health must not read credentials or the environment")
            });
            assert_eq!(state, Health::Configured);
            assert_eq!(state.label(), "configured, not connected");
            assert_eq!(state.reason(), None);
        }
    }

    #[test]
    fn stored_env_bindings_are_valid_and_skipped_by_health_and_resolve() {
        let map = validate_env_bindings(vec![
            ("APP_KEY".into(), "@stored".into()),
            ("OTHER".into(), "SOURCE".into()),
        ])
        .unwrap();
        assert_eq!(map["APP_KEY"], "@stored");
        assert_eq!(map["OTHER"], "SOURCE");

        // Only the exact marker is accepted; other '@' sources stay invalid.
        for source in ["@", "@other", "@stored ", " stored", "@STORED", "@Stored"] {
            let error = validate_env_bindings(vec![("APP_KEY".into(), source.into())]).unwrap_err();
            assert_eq!(error.field(), Some("env"), "{source}");
            assert!(error.to_string().contains("environment variable name"));
        }
        let forbidden = validate_env_bindings(vec![("PATH".into(), "@stored".into())]).unwrap_err();
        assert_eq!(forbidden.field(), Some("env"));
        assert!(forbidden.to_string().contains("PATH"));
        let duplicate = validate_env_bindings(vec![
            ("APP_KEY".into(), "@stored".into()),
            ("APP_KEY".into(), "SOURCE".into()),
        ])
        .unwrap_err();
        assert!(duplicate.to_string().contains("duplicate"));

        let text = "version = 1\n[servers.local]\ntransport = \"stdio\"\ncommand = \"/opt/bin/mcp\"\nenv = { APP_KEY = \"@stored\", OTHER = \"SOURCE\" }\n";
        let config = Config::parse(text).unwrap();
        let server = config.get("local").unwrap();
        let stdio = server.stdio().unwrap();
        assert_eq!(stdio.env["APP_KEY"], "@stored");
        assert_eq!(stdio.env["OTHER"], "SOURCE");
        assert!(is_stored_env_source(&stdio.env["APP_KEY"]));
        assert!(!is_stored_env_source(&stdio.env["OTHER"]));
        assert!(is_stored_env_source(STORED_ENV_SOURCE));
        assert!(!is_stored_env_source("LOCAL_MCP_KEY"));

        let bytes = config.to_bytes().unwrap();
        let serialized = String::from_utf8(bytes.clone()).unwrap();
        assert!(serialized.contains("APP_KEY = \"@stored\""), "{serialized}");
        assert_eq!(Config::from_bytes(&bytes).unwrap(), config);

        // resolve_env skips the marker: no lookup and no fabricated value.
        let resolved = stdio
            .resolve_env(|name| {
                assert_ne!(name, "@stored", "the marker must never be looked up");
                (name == "SOURCE").then(|| "value".to_owned())
            })
            .unwrap();
        assert!(!resolved.contains_key("APP_KEY"));
        assert_eq!(resolved["OTHER"].expose(), "value");

        // Passive health skips the marker entirely.
        let state = health(server, &|name: &str| match name {
            "SOURCE" => Some(OsString::from("value")),
            _ => None,
        });
        assert_eq!(state, Health::Configured);

        let only = Config::parse(
            "version = 1\n[servers.local]\ntransport = \"stdio\"\ncommand = \"/opt/bin/mcp\"\nenv = { APP_KEY = \"@stored\" }\n",
        )
        .unwrap();
        let only_server = only.get("local").unwrap();
        let state = health(only_server, &|_: &str| -> Option<OsString> {
            panic!("no lookup for the stored marker")
        });
        assert_eq!(state, Health::Configured);
        let resolved = only_server
            .stdio()
            .unwrap()
            .resolve_env(|_: &str| -> Option<String> { panic!("no lookup for the stored marker") })
            .unwrap();
        assert!(resolved.is_empty());

        let invalid = Config::parse(
            "version = 1\n[servers.local]\ntransport = \"stdio\"\ncommand = \"/bin/x\"\nenv = { APP_KEY = \"@other\" }\n",
        )
        .unwrap_err();
        assert_eq!(invalid.field(), Some("servers.local.env.APP_KEY"));
        assert!(invalid.to_string().contains("environment variable name"));
        let mut raw = stdio_server();
        if let Transport::Stdio(inner) = &mut raw.transport {
            inner.env.insert("APP_KEY".into(), "@other".into());
        }
        assert_eq!(raw.validate().unwrap_err().field(), Some("env"));
    }

    #[test]
    fn auth_kind_transitions_patch_and_drop_stale_fields() {
        let baseline = "version = 1\n[servers.docs]\ntransport = \"http\"\nurl = \"https://docs.example.org/mcp\"\nauth = { kind = \"bearer_env\", source = \"DOCS_TOKEN\" }\n";
        let mut text = baseline.to_owned();
        let steps: &[(Auth, &str, &[&str], &[&str])] = &[
            (
                Auth::OAuth {
                    client_id: Some("public-client".into()),
                },
                "oauth",
                &["kind = \"oauth\"", "client_id = \"public-client\""],
                &["bearer_env", "source ="],
            ),
            (
                Auth::Stored,
                "stored",
                &["kind = \"stored\""],
                &["oauth", "client_id", "source ="],
            ),
            (
                Auth::None,
                "none",
                &["kind = \"none\""],
                &["stored", "client_id", "source ="],
            ),
            (
                Auth::OAuth { client_id: None },
                "oauth",
                &["kind = \"oauth\""],
                &["client_id", "source =", "stored"],
            ),
            (
                Auth::BearerEnv {
                    source: "TOKEN".into(),
                },
                "bearer_env",
                &["kind = \"bearer_env\"", "source = \"TOKEN\""],
                &["client_id", "oauth", "stored"],
            ),
        ];
        for (auth, kind, present, absent) in steps {
            let (bytes, config) = apply_operation(
                Some(text.as_bytes()),
                &Operation::SetAuth {
                    name: "docs".into(),
                    auth: auth.clone(),
                },
            )
            .unwrap();
            text = String::from_utf8(bytes).unwrap();
            assert_eq!(config.get("docs").unwrap().auth_kind(), *kind);
            for &needle in *present {
                assert!(text.contains(needle), "{needle} missing in {text}");
            }
            for &needle in *absent {
                assert!(!text.contains(needle), "{needle} stale in {text}");
            }
            assert_eq!(Config::parse(&text).unwrap(), config);
        }

        // SetAuth refuses stored/oauth on plain loopback HTTP.
        let plain =
            "version = 1\n[servers.local]\ntransport = \"http\"\nurl = \"http://127.0.0.1:9/m\"\n";
        for auth in [Auth::Stored, Auth::OAuth { client_id: None }] {
            let error = apply_operation(
                Some(plain.as_bytes()),
                &Operation::SetAuth {
                    name: "local".into(),
                    auth,
                },
            )
            .unwrap_err();
            assert!(error.is_usage(), "{error:?}");
            assert_eq!(error.field(), Some("auth"));
            assert!(error.to_string().contains("HTTP"));
        }
    }
}
