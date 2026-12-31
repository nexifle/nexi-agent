//! stdio MCP transport: direct spawn, child environment containment,
//! newline-delimited JSON-RPC framing, deadlines, cancellation and process
//! lifecycle (PROTOCOL.md P1/P2).
//!
//! The transport owns only raw bytes and process state. Method semantics,
//! version negotiation, result types, pagination, schema validation, request
//! IDs and redaction live in [`crate::mcp::protocol`].

use crate::mcp::childkey::{self, ChildKeyError};
use crate::mcp::protocol::{
    BoxFuture, MAX_FRAME_BYTES, MAX_OPERATION_BYTES, McpError, ProtocolMode, Redactor, RequestId,
    RpcMessage, RpcNotification, RpcRequest, RpcResponse, Transport, TransportKind,
    WireNotification, WireRequest, encode_notification, encode_request, parse_message_str,
    sanitize_line,
};
use crate::mcp::store::{self, Stdio as StoreStdio};
#[cfg(unix)]
use rustix::{
    event::{PollFd, PollFlags, Timespec, poll},
    fs::{Access, OFlags, access, fcntl_setfl},
    process::{Pid, Signal, WaitId, WaitIdOptions, kill_process_group, setsid, waitid},
};
use serde_json::Value;
#[cfg(unix)]
use std::os::fd::AsFd;
#[cfg(unix)]
use std::os::unix::process::{CommandExt, ExitStatusExt};
#[cfg(test)]
use std::sync::atomic::AtomicU64;
use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    ffi::OsStr,
    fmt,
    io::{self, Read, Write},
    path::{Component, Path, PathBuf},
    process::{Child, ChildStderr, ChildStdin, ChildStdout, Command, ExitStatus, Stdio},
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

/// Fallback system search path used when the parent `PATH` is unset or yields
/// no safe absolute directories.
#[cfg(unix)]
pub(crate) const SYSTEM_PATH: &str = "/usr/local/bin:/usr/bin:/bin";
#[cfg(windows)]
pub(crate) const SYSTEM_PATH: &str = r"C:\Windows\System32;C:\Windows";
#[cfg(windows)]
const SYSTEM_DIRS: [&str; 2] = [r"C:\Windows\System32", r"C:\Windows"];
#[cfg(unix)]
const SYSTEM_DIRS: [&str; 3] = ["/usr/local/bin", "/usr/bin", "/bin"];
/// Safe runtime variables inherited from the parent process.
const INHERITED_ENV_VARS: [&str; 6] = ["HOME", "LOGNAME", "PATH", "SHELL", "TERM", "USER"];
const POLL_SLICE: Duration = Duration::from_millis(20);
const READ_CHUNK: usize = 64 * 1024;
const STDERR_CHUNK: usize = 8 * 1024;
const STDERR_TAIL_LINES: usize = 3;
const STDERR_TAIL_MAX_BYTES: usize = 240;
const STDERR_LINE_BUF_MAX: usize = 4096;
const STDERR_DRAIN_WAIT: Duration = Duration::from_millis(200);
const SHUTDOWN_GRACE: Duration = Duration::from_millis(400);
const KILL_GRACE: Duration = Duration::from_millis(300);
const CANCEL_BUDGET: Duration = Duration::from_millis(500);
const MAX_QUEUED_NOTIFICATIONS: usize = 64;
const MAX_QUEUED_NOTIFICATION_BYTES: usize = 256 * 1024;

/// Configured stdio entry as needed to launch a child. This is the store's
/// single stdio schema: environment values are references (child variable name
/// -> parent environment variable name or the `@stored` marker), never secrets.
pub(crate) use crate::mcp::store::Stdio as StdioConfig;

/// Resolve the executable and working directory without starting a child or
/// revealing argv/env contents.
pub(crate) fn destination(config: &StdioConfig) -> Result<String, McpError> {
    let executable = resolve_program(&config.command).map_err(McpError::Config)?;
    let cwd = resolve_working_directory(config.cwd.as_deref()).map_err(McpError::Config)?;
    Ok(format!(
        "{} (working directory {})",
        executable.display(),
        cwd.display()
    ))
}

/// Safe reason why this entry cannot resolve credentials right now, or `None`
/// when every reviewed binding resolves to a usable value. Delegates to the
/// store's single binding and credential policy; never reveals values.
///
/// The `@stored` marker needs the reviewed server name, so this test-only
/// env-only helper fails closed for it; production callers resolve through
/// `prepare_for`.
#[cfg(test)]
pub(crate) fn credential_problem(env: &BTreeMap<String, String>) -> Option<String> {
    let mut lookup = |name: &str| std::env::var(name).ok();
    credential_problem_with(env, &mut lookup)
}

/// Literal values referenced by reviewed bindings, for redaction. Lookup
/// failures and unusable values are skipped; longest values come first. The
/// env-only helper cannot resolve `@stored` values and skips them.
#[cfg(test)]
pub(crate) fn secrets(env: &BTreeMap<String, String>) -> Vec<String> {
    let mut lookup = |name: &str| std::env::var(name).ok();
    secrets_with(env, &mut lookup)
}

/// Fully resolved launch: the child environment already holds the resolved
/// credential values and `secrets` lists every value for redaction. This is
/// the single-resolution path so spawn and scrubber share one keyring read.
pub(crate) struct PreparedStdio {
    target: Target,
    secrets: Vec<String>,
}

impl PreparedStdio {
    /// Literal secret values resolved for this launch, longest first.
    pub(crate) fn secrets(&self) -> &[String] {
        &self.secrets
    }
}

/// Resolve the target and all credentials exactly once for `server`.
#[cfg(test)]
pub(crate) fn prepare_for(server: &str, config: &StdioConfig) -> Result<PreparedStdio, McpError> {
    let mut lookup = |name: &str| std::env::var(name).ok();
    prepare_for_with(server, config, &mut lookup)
}

/// Resolve the target and all credentials using the supplied environment lookup.
pub(crate) fn prepare_for_with(
    server: &str,
    config: &StdioConfig,
    lookup: &mut dyn FnMut(&str) -> Option<String>,
) -> Result<PreparedStdio, McpError> {
    let (target, secrets) = resolve_target_for(Some(server), config, lookup)?;
    Ok(PreparedStdio { target, secrets })
}

/// Spawn an already prepared launch without further credential reads.
pub(crate) fn spawn_prepared(prepared: PreparedStdio) -> Result<Arc<StdioTransport>, McpError> {
    spawn_target(prepared.target, Redactor::with_secrets(prepared.secrets))
}

/// Monotonic per-server revision of stored stdio child secrets; changes on
/// login or logout in any process.
pub(crate) fn stored_revision(server: &str) -> Result<u64, String> {
    childkey::stored_revision(server)
}

fn stdio_entry(env: &BTreeMap<String, String>) -> StoreStdio {
    StoreStdio {
        command: String::new(),
        args: Vec::new(),
        env: env.clone(),
        cwd: None,
    }
}

fn validate_bindings(env: &BTreeMap<String, String>) -> Result<(), store::Error> {
    let bindings: Vec<(String, String)> = env
        .iter()
        .map(|(child, source)| (child.clone(), source.clone()))
        .collect();
    store::validate_env_bindings(bindings).map(|_| ())
}

fn stored_reference(child: &str) -> String {
    format!("{child} = {}", childkey::STORED)
}

fn stored_credential_error(child: &str, error: ChildKeyError) -> store::CredentialError {
    let reference = stored_reference(child);
    match error {
        ChildKeyError::InvalidSecret { .. } => store::CredentialError::Invalid { reference },
        ChildKeyError::Unavailable(message) | ChildKeyError::Store(message) => {
            store::CredentialError::Unavailable {
                reference: format!("{reference} ({message})"),
            }
        }
        _ => store::CredentialError::Missing { reference },
    }
}

fn stored_children(env: &BTreeMap<String, String>) -> Vec<String> {
    env.iter()
        .filter(|(_, source)| store::is_stored_env_source(source))
        .map(|(child, _)| child.clone())
        .collect()
}

/// Resolve every binding for one entry. Parent-environment bindings use the
/// injected lookup through the store's single policy; `@stored` bindings load
/// from the credential store keyed by the exact reviewed identity. A missing
/// server identity fails closed for `@stored`.
fn resolve_env_entries(
    server: Option<&str>,
    config: &StdioConfig,
    lookup: &mut dyn FnMut(&str) -> Option<String>,
) -> Result<BTreeMap<String, store::Secret>, store::CredentialError> {
    let mut resolved = stdio_entry(&config.env).resolve_env(&mut *lookup)?;
    for child in stored_children(&config.env) {
        let Some(server) = server else {
            return Err(store::CredentialError::Missing {
                reference: stored_reference(&child),
            });
        };
        match childkey::load(server, config, &child) {
            Ok(Some(secret)) => {
                resolved.insert(child, secret);
            }
            Ok(None) => {
                return Err(store::CredentialError::Missing {
                    reference: stored_reference(&child),
                });
            }
            Err(error) => return Err(stored_credential_error(&child, error)),
        }
    }
    Ok(resolved)
}

#[cfg(test)]
fn credential_problem_server(
    server: &str,
    config: &StdioConfig,
    lookup: &mut dyn FnMut(&str) -> Option<String>,
) -> Option<String> {
    if let Err(error) = validate_bindings(&config.env) {
        return Some(error.to_string());
    }
    resolve_env_entries(Some(server), config, lookup)
        .err()
        .map(|error| error.to_string())
}

#[cfg(test)]
fn credential_problem_with(
    env: &BTreeMap<String, String>,
    lookup: &mut dyn FnMut(&str) -> Option<String>,
) -> Option<String> {
    if let Err(error) = validate_bindings(env) {
        return Some(error.to_string());
    }
    let config = StdioConfig {
        command: String::new(),
        args: Vec::new(),
        env: env.clone(),
        cwd: None,
    };
    resolve_env_entries(None, &config, lookup)
        .err()
        .map(|error| error.to_string())
}

fn push_value(values: &mut Vec<String>, value: String) {
    if !values.contains(&value) {
        values.push(value);
    }
}

fn sort_secret_values(values: &mut [String]) {
    values.sort_by(|left, right| right.len().cmp(&left.len()).then_with(|| left.cmp(right)));
}

#[cfg(test)]
fn secrets_with(
    env: &BTreeMap<String, String>,
    lookup: &mut dyn FnMut(&str) -> Option<String>,
) -> Vec<String> {
    let mut values: Vec<String> = Vec::new();
    for (child, source) in env {
        if store::validate_env_name(child).is_err() || store::forbidden_child_override(child) {
            continue;
        }
        // The env-only helper has no server identity and cannot resolve stored
        // values; server-aware callers resolve them in `prepare_for`.
        if store::is_stored_env_source(source) || store::validate_env_name(source).is_err() {
            continue;
        }
        let single: BTreeMap<String, String> =
            [(child.clone(), source.clone())].into_iter().collect();
        let Ok(resolved) = stdio_entry(&single).resolve_env(&mut *lookup) else {
            continue;
        };
        for secret in resolved.into_values() {
            push_value(&mut values, secret.into_string());
        }
    }
    sort_secret_values(&mut values);
    values
}

#[cfg(test)]
fn secrets_for_with(
    server: &str,
    config: &StdioConfig,
    lookup: &mut dyn FnMut(&str) -> Option<String>,
) -> Vec<String> {
    let mut values: Vec<String> = Vec::new();
    for (child, source) in &config.env {
        if store::validate_env_name(child).is_err() || store::forbidden_child_override(child) {
            continue;
        }
        if store::is_stored_env_source(source) {
            if let Ok(Some(secret)) = childkey::load(server, config, child) {
                push_value(&mut values, secret.into_string());
            }
            continue;
        }
        if store::validate_env_name(source).is_err() {
            continue;
        }
        let single: BTreeMap<String, String> =
            [(child.clone(), source.clone())].into_iter().collect();
        let Ok(resolved) = stdio_entry(&single).resolve_env(&mut *lookup) else {
            continue;
        };
        for secret in resolved.into_values() {
            push_value(&mut values, secret.into_string());
        }
    }
    sort_secret_values(&mut values);
    values
}

/// Child environment: allowlisted parent runtime variables (with a filtered
/// `PATH`) plus reviewed bindings. Values are never printed by `Debug`.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct ChildEnv {
    vars: Vec<(String, String)>,
}

impl ChildEnv {
    fn vars(&self) -> &[(String, String)] {
        &self.vars
    }
}

impl fmt::Debug for ChildEnv {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let names: Vec<&str> = self.vars.iter().map(|(name, _)| name.as_str()).collect();
        formatter
            .debug_struct("ChildEnv")
            .field("variables", &names)
            .finish()
    }
}

#[cfg(test)]
fn build_child_env(
    env: &BTreeMap<String, String>,
    lookup: &mut dyn FnMut(&str) -> Option<String>,
) -> Result<ChildEnv, McpError> {
    let config = StdioConfig {
        command: String::new(),
        args: Vec::new(),
        env: env.clone(),
        cwd: None,
    };
    build_child_env_for(None, &config, lookup).map(|(env, _)| env)
}

fn is_shell_function_value(value: &str) -> bool {
    value.trim_start().starts_with("()")
}

fn is_safe_path_dir(dir: &Path) -> bool {
    if dir.as_os_str().is_empty() || !dir.is_absolute() {
        return false;
    }
    if dir
        .as_os_str()
        .as_encoded_bytes()
        .iter()
        .any(|&byte| byte == 0 || byte < 0x20 || byte == 0x7f)
    {
        return false;
    }
    if let Some(text) = dir.to_str()
        && text.chars().any(char::is_control)
    {
        return false;
    }
    !dir.components()
        .any(|component| matches!(component, Component::ParentDir))
}

fn path_dirs(path_var: Option<&OsStr>) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    let mut seen = BTreeSet::new();
    if let Some(raw) = path_var {
        for dir in std::env::split_paths(raw) {
            if is_safe_path_dir(&dir) && seen.insert(dir.clone()) {
                dirs.push(dir);
            }
        }
    }
    if dirs.is_empty() {
        return SYSTEM_DIRS.iter().map(PathBuf::from).collect();
    }
    dirs
}

fn sanitize_path(raw: Option<&str>) -> String {
    let filtered = raw.filter(|value| !value.contains('\0') && !is_shell_function_value(value));
    let dirs = path_dirs(filtered.map(OsStr::new));
    std::env::join_paths(&dirs)
        .ok()
        .and_then(|joined| joined.into_string().ok())
        .filter(|joined| !joined.is_empty())
        .unwrap_or_else(|| SYSTEM_PATH.to_owned())
}

fn build_child_env_for(
    server: Option<&str>,
    config: &StdioConfig,
    lookup: &mut dyn FnMut(&str) -> Option<String>,
) -> Result<(ChildEnv, Vec<String>), McpError> {
    validate_bindings(&config.env).map_err(|error| McpError::Config(error.to_string()))?;
    let resolved = resolve_env_entries(server, config, lookup)
        .map_err(|error| McpError::Credential(error.to_string()))?;
    let mut map: BTreeMap<String, String> = BTreeMap::new();
    for name in INHERITED_ENV_VARS {
        if name == "PATH" {
            let path_value = lookup("PATH");
            map.insert("PATH".to_owned(), sanitize_path(path_value.as_deref()));
            continue;
        }
        if let Some(value) = lookup(name)
            && !value.is_empty()
            && !value.contains('\0')
            && !is_shell_function_value(&value)
        {
            map.insert(name.to_owned(), value);
        }
    }
    let mut values = Vec::new();
    for (child, secret) in resolved {
        let value = secret.into_string();
        push_value(&mut values, value.clone());
        map.insert(child, value);
    }
    let vars: Vec<(String, String)> = map.into_iter().collect();
    sort_secret_values(&mut values);
    Ok((ChildEnv { vars }, values))
}

/// Resolve a configured program to an absolute, executable regular file.
///
/// Absolute paths and `~/...` paths are checked directly. Bare names are
/// searched across safe absolute directories in the parent `PATH`, falling back
/// to `SYSTEM_DIRS` when `PATH` is unset or yields none.
pub(crate) fn resolve_program(command: &str) -> Result<PathBuf, String> {
    let path_var = std::env::var_os("PATH");
    let home = std::env::home_dir();
    resolve_program_with_env(command, path_var.as_deref(), home.as_deref())
}

fn resolve_program_with_env(
    command: &str,
    path_var: Option<&OsStr>,
    home: Option<&Path>,
) -> Result<PathBuf, String> {
    if command.contains('/') || command == "~" || command.is_empty() {
        return resolve_program_in_with_home(command, &[], home);
    }
    let dirs = path_dirs(path_var);
    let refs: Vec<&Path> = dirs.iter().map(PathBuf::as_path).collect();
    resolve_program_in_with_home(command, &refs, home)
}

#[cfg(all(test, unix))]
fn resolve_program_in(command: &str, search_dirs: &[&Path]) -> Result<PathBuf, String> {
    resolve_program_in_with_home(command, search_dirs, None)
}

fn resolve_program_in_with_home(
    command: &str,
    search_dirs: &[&Path],
    home: Option<&Path>,
) -> Result<PathBuf, String> {
    if command.is_empty() {
        return Err("MCP server command is empty".to_owned());
    }
    if command.chars().any(char::is_control) {
        return Err("MCP server command contains control characters".to_owned());
    }
    if command == "~" {
        return Err(
            "MCP server command must be absolute, start with '~/', or be a bare program name"
                .to_owned(),
        );
    }
    if let Some(expanded) = expand_tilde(command, home, "command")? {
        return checked_executable(&expanded);
    }
    if command.contains('/') || (cfg!(windows) && command.contains('\\')) {
        let path = Path::new(command);
        if !path.is_absolute() {
            return Err(
                "MCP server command must be absolute, start with '~/', or be a bare program name"
                    .to_owned(),
            );
        }
        if path
            .components()
            .any(|component| matches!(component, Component::ParentDir))
        {
            return Err("MCP server command must not contain '..'".to_owned());
        }
        return checked_executable(path);
    }
    if !valid_bare_command(command) {
        return Err("MCP server command is not a valid program name".to_owned());
    }
    let mut first_error: Option<String> = None;
    for dir in search_dirs {
        let candidate = dir.join(command);
        #[cfg(windows)]
        let candidate = if candidate.extension().is_none() {
            candidate.with_extension("exe")
        } else {
            candidate
        };
        match std::fs::symlink_metadata(&candidate) {
            Ok(meta) => {
                if meta.is_dir()
                    || (meta.file_type().is_symlink()
                        && std::fs::metadata(&candidate).is_ok_and(|target| target.is_dir()))
                {
                    continue;
                }
                match checked_executable(&candidate) {
                    Ok(resolved) => return Ok(resolved),
                    Err(error) => {
                        let _ = first_error.get_or_insert(error);
                    }
                }
            }
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                ) =>
            {
                continue;
            }
            Err(error) => {
                let _ = first_error.get_or_insert_with(|| {
                    format!(
                        "MCP server command '{command}' cannot be inspected: {}",
                        error.kind()
                    )
                });
            }
        }
    }
    Err(first_error
        .unwrap_or_else(|| format!("MCP server command '{command}' was not found on PATH")))
}

fn valid_bare_command(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('.')
        && !name.starts_with('-')
        && name
            .bytes()
            .all(|byte| byte.is_ascii_graphic() && byte != b'/' && byte != b'\\')
}

fn checked_executable(path: &Path) -> Result<PathBuf, String> {
    let shown = path.display();
    let metadata = std::fs::metadata(path).map_err(|error| {
        format!(
            "MCP server command '{shown}' is unavailable: {}",
            error.kind()
        )
    })?;
    if !metadata.is_file() {
        return Err(format!(
            "MCP server command '{shown}' is not a regular file"
        ));
    }
    #[cfg(windows)]
    if !path
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("exe") || ext.eq_ignore_ascii_case("com"))
    {
        return Err(format!("MCP server command '{shown}' is not executable"));
    }
    #[cfg(unix)]
    access(path, Access::EXEC_OK).map_err(|error| {
        format!(
            "MCP server command '{shown}' is not executable: {}",
            io::Error::from(error).kind()
        )
    })?;
    let resolved = std::fs::canonicalize(path).map_err(|error| {
        format!(
            "MCP server command '{shown}' cannot be resolved: {}",
            error.kind()
        )
    })?;
    if !resolved.is_absolute() {
        return Err(format!(
            "MCP server command '{shown}' did not resolve to an absolute path"
        ));
    }
    Ok(resolved)
}

fn expand_tilde(raw: &str, home: Option<&Path>, label: &str) -> Result<Option<PathBuf>, String> {
    let Some(rest) = raw.strip_prefix("~/") else {
        return Ok(None);
    };
    if rest.is_empty() {
        return Err(format!("MCP server {label} must name a path after '~/'"));
    }
    if rest.starts_with('/') {
        return Err(format!("MCP server {label} is not a valid path after '~/'"));
    }
    if Path::new(rest)
        .components()
        .any(|component| matches!(component, Component::ParentDir))
    {
        return Err(format!("MCP server {label} must not contain '..'"));
    }
    let Some(home) = home.filter(|path| path.is_absolute()) else {
        return Err(format!(
            "MCP server {label} starting with '~/' requires a home directory"
        ));
    };
    let expanded = home.join(rest);
    if expanded
        .components()
        .any(|component| matches!(component, Component::ParentDir))
    {
        return Err(format!("MCP server {label} must not contain '..'"));
    }
    Ok(Some(expanded))
}

/// Default working directory for a launched server: Nexi's current working
/// directory (canonicalized when possible), falling back to the user's home
/// directory only when `current_dir()` fails.
pub(crate) fn default_working_directory() -> Result<PathBuf, String> {
    if let Ok(cwd) = std::env::current_dir()
        && cwd.is_absolute()
        && std::fs::metadata(&cwd).is_ok_and(|metadata| metadata.is_dir())
    {
        return Ok(std::fs::canonicalize(&cwd).unwrap_or(cwd));
    }
    let home = std::env::home_dir()
        .filter(|path| path.is_absolute())
        .ok_or_else(|| "MCP server working directory requires a home directory".to_owned())?;
    match std::fs::metadata(&home) {
        Ok(metadata) if metadata.is_dir() => Ok(std::fs::canonicalize(&home).unwrap_or(home)),
        _ => Err("MCP server home directory is unavailable".to_owned()),
    }
}

/// Resolve an optional configured stdio working directory, expanding leading
/// `~/`, rejecting relative/traversal/control paths, checking it is a
/// directory, and canonicalizing.
pub(crate) fn resolve_working_directory(cwd: Option<&str>) -> Result<PathBuf, String> {
    let home = std::env::home_dir();
    resolve_working_directory_with_home(cwd, home.as_deref())
}

fn resolve_working_directory_with_home(
    cwd: Option<&str>,
    home: Option<&Path>,
) -> Result<PathBuf, String> {
    let Some(raw) = cwd else {
        return default_working_directory();
    };
    if raw.is_empty() {
        return Err("MCP server working directory is empty".to_owned());
    }
    if raw.chars().any(char::is_control) {
        return Err("MCP server working directory contains control characters".to_owned());
    }
    if raw == "~" {
        return Err("MCP server working directory must be absolute or start with '~/'".to_owned());
    }
    let path = if let Some(expanded) = expand_tilde(raw, home, "working directory")? {
        expanded
    } else {
        let path = PathBuf::from(raw);
        if !path.is_absolute() {
            return Err(
                "MCP server working directory must be absolute or start with '~/'".to_owned(),
            );
        }
        if path
            .components()
            .any(|component| matches!(component, Component::ParentDir))
        {
            return Err("MCP server working directory must not contain '..'".to_owned());
        }
        path
    };
    let metadata = std::fs::metadata(&path).map_err(|error| {
        format!(
            "MCP server working directory '{}' is unavailable: {}",
            path.display(),
            error.kind()
        )
    })?;
    if !metadata.is_dir() {
        return Err(format!(
            "MCP server working directory '{}' is not a directory",
            path.display()
        ));
    }
    std::fs::canonicalize(&path).map_err(|error| {
        format!(
            "MCP server working directory '{}' cannot be resolved: {}",
            path.display(),
            error.kind()
        )
    })
}

struct Target {
    executable: PathBuf,
    args: Vec<String>,
    cwd: PathBuf,
    env: ChildEnv,
}

fn resolve_target_for(
    server: Option<&str>,
    config: &StdioConfig,
    lookup: &mut dyn FnMut(&str) -> Option<String>,
) -> Result<(Target, Vec<String>), McpError> {
    for arg in &config.args {
        if arg.contains('\0') {
            return Err(McpError::Config(
                "MCP server argument contains an invalid character".to_owned(),
            ));
        }
    }
    let executable = resolve_program(&config.command).map_err(McpError::Config)?;
    let cwd = resolve_working_directory(config.cwd.as_deref()).map_err(McpError::Config)?;
    let (env, secrets) = build_child_env_for(server, config, lookup)?;
    Ok((
        Target {
            executable,
            args: config.args.clone(),
            cwd,
            env,
        },
        secrets,
    ))
}
/// Shared cancellation, close and notification state for one transport.
#[derive(Clone)]
struct Control {
    closed: Arc<AtomicBool>,
    saw_frame: Arc<AtomicBool>,
    cancelled: Arc<Mutex<BTreeSet<u64>>>,
    notified: Arc<Mutex<BTreeSet<u64>>>,
    queue: Arc<Mutex<NotificationQueue>>,
}

impl Control {
    fn new() -> Self {
        Self {
            closed: Arc::new(AtomicBool::new(false)),
            saw_frame: Arc::new(AtomicBool::new(false)),
            cancelled: Arc::new(Mutex::new(BTreeSet::new())),
            notified: Arc::new(Mutex::new(BTreeSet::new())),
            queue: Arc::new(Mutex::new(NotificationQueue::new())),
        }
    }

    fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }

    fn close(&self) {
        self.closed.store(true, Ordering::Release);
    }

    fn is_cancelled(&self, id: u64) -> bool {
        self.cancelled
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .contains(&id)
    }

    fn mark_cancelled(&self, id: u64) {
        let mut set = self
            .cancelled
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        set.insert(id);
        if set.len() > 256 {
            let floor = id.saturating_sub(1024);
            set.retain(|candidate| *candidate >= floor);
        }
    }

    /// Claims the single cancellation notification for `id`. A protocol layer
    /// that also calls `cancel` after a transport timeout never duplicates it.
    fn claim_cancel(&self, id: u64) -> bool {
        let mut set = self
            .notified
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if !set.insert(id) {
            return false;
        }
        if set.len() > 256 {
            let floor = id.saturating_sub(1024);
            set.retain(|candidate| *candidate >= floor);
        }
        true
    }

    fn interrupted(&self, id: Option<u64>) -> bool {
        self.is_closed() || id.is_some_and(|id| self.is_cancelled(id))
    }

    fn push_notification(&self, notification: RpcNotification) {
        self.queue
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .push(notification);
    }

    fn drain_notifications(&self) -> Vec<RpcNotification> {
        self.queue
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .drain()
    }
}

/// Bounded queue of peer notifications. An overflow drops the newest entries
/// and drains a conservative list-changed notification instead, so a catalog
/// is never silently kept after losing an invalidation notice.
struct NotificationQueue {
    items: VecDeque<RpcNotification>,
    bytes: usize,
    overflowed: bool,
}

impl NotificationQueue {
    fn new() -> Self {
        Self {
            items: VecDeque::new(),
            bytes: 0,
            overflowed: false,
        }
    }

    fn push(&mut self, notification: RpcNotification) {
        let bytes = notification_bytes(&notification);
        if self.items.len() >= MAX_QUEUED_NOTIFICATIONS
            || self.bytes.saturating_add(bytes) > MAX_QUEUED_NOTIFICATION_BYTES
        {
            self.overflowed = true;
            return;
        }
        self.bytes += bytes;
        self.items.push_back(notification);
    }

    fn drain(&mut self) -> Vec<RpcNotification> {
        let mut drained: Vec<RpcNotification> = self.items.drain(..).collect();
        self.bytes = 0;
        if self.overflowed {
            self.overflowed = false;
            drained.push(RpcNotification {
                method: "notifications/tools/list_changed".to_owned(),
                params: None,
            });
        }
        drained
    }
}

fn notification_bytes(notification: &RpcNotification) -> usize {
    let params = notification
        .params
        .as_ref()
        .and_then(|params| serde_json::to_string(params).ok())
        .map_or(0, |encoded| encoded.len());
    notification.method.len() + params
}

enum ReadEvent {
    Frame(String, usize),
    Eof,
    Timeout,
    Interrupted,
}

enum ReadFailure {
    Transport(String),
    Protocol(String),
    Limit(String),
}

enum WriteFailure {
    Interrupted,
    Timeout,
    Partial(String),
    NotSent(String),
    Broken(String),
}

#[cfg(unix)]
fn poll_fd(fd: &impl AsFd, events: PollFlags, timeout: Duration) -> Result<PollFlags, String> {
    let mut fds = [PollFd::new(fd, events)];
    let timeout = Timespec {
        tv_sec: timeout.as_secs().min(i64::MAX as u64) as i64,
        tv_nsec: timeout.subsec_nanos() as _,
    };
    match poll(&mut fds, Some(&timeout)) {
        Ok(_) => Ok(fds[0].revents()),
        Err(rustix::io::Errno::INTR) => Ok(PollFlags::empty()),
        Err(error) => Err(format!(
            "MCP stdio poll failed: {}",
            io::Error::from(error).kind()
        )),
    }
}

struct StdioProcess {
    child: Child,
    #[cfg(unix)]
    pgid: Pid,
    #[cfg(windows)]
    pgid: crate::windows::Job,
    stdin: Option<ChildStdin>,
    stdout: ChildStdout,
    pending: Vec<u8>,
    stderr: Arc<StderrDrain>,
    redactor: Redactor,
    reaped: bool,
}

impl StdioProcess {
    fn spawn(target: &Target, redactor: Redactor) -> Result<Self, String> {
        let mut command = Command::new(&target.executable);
        command
            .args(&target.args)
            .current_dir(&target.cwd)
            .env_clear()
            .envs(
                target
                    .env
                    .vars()
                    .iter()
                    .map(|(name, value)| (name.as_str(), value.as_str())),
            )
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        // MSYS otherwise expands literal wildcard arguments before main().
        #[cfg(windows)]
        command.env("MSYS", "noglob");
        // SAFETY: setsid() is async-signal-safe, allocates nothing and touches
        // no Rust state. It detaches the child from any controlling terminal
        // and gives it its own process group so shutdown only signals its tree.
        #[cfg(unix)]
        unsafe {
            command.pre_exec(|| setsid().map(|_| ()).map_err(io::Error::from));
        }
        let mut child = command.spawn().map_err(|error| {
            format!(
                "Failed to start MCP server '{}': {}",
                target.executable.display(),
                error.kind()
            )
        })?;
        #[cfg(unix)]
        let pgid = Pid::from_child(&child);
        #[cfg(windows)]
        let pgid = crate::windows::Job::attach(&mut child).map_err(|e| e.to_string())?;
        let pipes = (child.stdin.take(), child.stdout.take(), child.stderr.take());
        let (Some(stdin), Some(stdout), Some(stderr)) = pipes else {
            #[cfg(unix)]
            let _ = kill_process_group(pgid, Signal::KILL);
            #[cfg(windows)]
            pgid.kill();
            let _ = child.wait();
            return Err("Failed to create MCP stdio pipes".to_owned());
        };
        let mut process = Self {
            child,
            pgid,
            stdin: Some(stdin),
            stdout,
            pending: Vec::new(),
            stderr: StderrDrain::finished_empty(),
            redactor,
            reaped: false,
        };
        if let Err(reason) = process.configure_pipes() {
            process.shutdown();
            return Err(reason);
        }
        process.stderr = spawn_stderr_drain(stderr);
        Ok(process)
    }

    #[cfg(windows)]
    fn configure_pipes(&mut self) -> Result<(), String> {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::System::Pipes::{PIPE_NOWAIT, SetNamedPipeHandleState};
        if let Some(stdin) = &self.stdin
            && unsafe {
                SetNamedPipeHandleState(
                    stdin.as_raw_handle(),
                    &PIPE_NOWAIT,
                    std::ptr::null(),
                    std::ptr::null(),
                )
            } == 0
        {
            return Err(std::io::Error::last_os_error().to_string());
        }
        Ok(())
    }
    #[cfg(unix)]
    fn configure_pipes(&mut self) -> Result<(), String> {
        if let Some(stdin) = self.stdin.as_ref() {
            fcntl_setfl(stdin, OFlags::NONBLOCK).map_err(|error| {
                format!(
                    "MCP stdio pipe setup failed: {}",
                    io::Error::from(error).kind()
                )
            })?;
        }
        fcntl_setfl(&self.stdout, OFlags::NONBLOCK).map_err(|error| {
            format!(
                "MCP stdio pipe setup failed: {}",
                io::Error::from(error).kind()
            )
        })?;
        Ok(())
    }

    fn extract_frame(&mut self) -> Result<Option<(String, usize)>, ReadFailure> {
        if let Some(position) = self.pending.iter().position(|&byte| byte == b'\n') {
            if position > MAX_FRAME_BYTES {
                return Err(ReadFailure::Limit(format!(
                    "MCP stdio frame exceeds the {MAX_FRAME_BYTES} byte limit"
                )));
            }
            let mut raw: Vec<u8> = self.pending.drain(..=position).collect();
            raw.pop();
            if raw.last() == Some(&b'\r') {
                raw.pop();
            }
            let text = String::from_utf8(raw).map_err(|_| {
                ReadFailure::Protocol("MCP stdio frame is not valid UTF-8".to_owned())
            })?;
            return Ok(Some((text, position + 1)));
        }
        if self.pending.len() > MAX_FRAME_BYTES {
            return Err(ReadFailure::Limit(format!(
                "MCP stdio frame exceeds the {MAX_FRAME_BYTES} byte limit"
            )));
        }
        Ok(None)
    }

    fn read_frame(
        &mut self,
        deadline: Instant,
        control: &Control,
        id: Option<u64>,
    ) -> Result<ReadEvent, ReadFailure> {
        loop {
            if let Some((text, consumed)) = self.extract_frame()? {
                return Ok(ReadEvent::Frame(text, consumed));
            }
            if control.interrupted(id) {
                return Ok(ReadEvent::Interrupted);
            }
            let now = Instant::now();
            if now >= deadline {
                return Ok(ReadEvent::Timeout);
            }
            let slice = POLL_SLICE.min(deadline.saturating_duration_since(now));
            #[cfg(unix)]
            let revents =
                poll_fd(&self.stdout, PollFlags::IN, slice).map_err(ReadFailure::Transport)?;
            #[cfg(unix)]
            if revents.is_empty() {
                continue;
            }
            #[cfg(windows)]
            if !crate::windows::pipe_ready(&self.stdout)
                .map_err(|e| ReadFailure::Transport(e.to_string()))?
            {
                thread::sleep(slice);
                continue;
            }
            let mut chunk = [0u8; READ_CHUNK];
            match self.stdout.read(&mut chunk) {
                Ok(0) => {
                    if self.pending.is_empty() {
                        return Ok(ReadEvent::Eof);
                    }
                    return Err(ReadFailure::Transport(
                        "MCP stdio server closed its output mid-message".to_owned(),
                    ));
                }
                Ok(count) => self.pending.extend_from_slice(&chunk[..count]),
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => continue,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => {
                    return Err(ReadFailure::Transport(format!(
                        "MCP stdio read failed: {}",
                        error.kind()
                    )));
                }
            }
        }
    }

    fn write_frame(
        &mut self,
        payload: &[u8],
        deadline: Instant,
        control: &Control,
        id: Option<u64>,
    ) -> Result<(), WriteFailure> {
        if payload.len() > MAX_FRAME_BYTES {
            return Err(WriteFailure::NotSent(format!(
                "MCP stdio message exceeds the {MAX_FRAME_BYTES} byte limit"
            )));
        }
        let Some(stdin) = self.stdin.as_mut() else {
            return Err(WriteFailure::NotSent(
                "MCP stdio server stdin is closed".to_owned(),
            ));
        };
        let mut line = Vec::with_capacity(payload.len() + 1);
        line.extend_from_slice(payload);
        line.push(b'\n');
        let mut offset = 0usize;
        loop {
            if control.interrupted(id) {
                return Err(if offset == 0 {
                    WriteFailure::Interrupted
                } else {
                    WriteFailure::Partial("MCP stdio message was only partially written".to_owned())
                });
            }
            let now = Instant::now();
            if now >= deadline {
                return Err(if offset == 0 {
                    WriteFailure::Timeout
                } else {
                    WriteFailure::Partial(
                        "MCP stdio message was only partially written before the deadline"
                            .to_owned(),
                    )
                });
            }
            match stdin.write(&line[offset..]) {
                Ok(0) => {
                    return Err(write_failure(
                        offset,
                        "MCP stdio write made no progress".to_owned(),
                    ));
                }
                Ok(count) => {
                    offset += count;
                    if offset == line.len() {
                        return Ok(());
                    }
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    let slice = POLL_SLICE.min(deadline.saturating_duration_since(now));
                    #[cfg(unix)]
                    {
                        let revents = poll_fd(stdin, PollFlags::OUT, slice)
                            .map_err(|reason| write_failure(offset, reason))?;
                        if revents.intersects(PollFlags::ERR | PollFlags::HUP | PollFlags::NVAL) {
                            return Err(write_failure(
                                offset,
                                "MCP stdio server closed its input".to_owned(),
                            ));
                        }
                    }
                    #[cfg(windows)]
                    thread::sleep(slice);
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => {
                    return Err(write_failure(
                        offset,
                        format!("MCP stdio write failed: {}", error.kind()),
                    ));
                }
            }
        }
    }

    #[cfg(windows)]
    fn exited(&self) -> bool {
        crate::windows::exited(&self.child).unwrap_or(true)
    }
    #[cfg(unix)]
    fn exited(&self) -> bool {
        // Keep the leader waitable until its process group has been signalled;
        // reaping first would allow the PID to be reused.
        let flags = WaitIdOptions::EXITED | WaitIdOptions::NOHANG | WaitIdOptions::NOWAIT;
        match waitid(WaitId::Pid(self.pgid), flags) {
            Ok(status) => status.is_some(),
            Err(_) => true,
        }
    }

    fn wait_exit(&self, grace: Duration) -> bool {
        let deadline = Instant::now() + grace;
        loop {
            if self.exited() {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            thread::sleep(Duration::from_millis(10));
        }
    }

    fn reap_if_exited(&mut self) -> Option<ExitStatus> {
        if self.reaped {
            return None;
        }
        let deadline = Instant::now() + Duration::from_millis(20);
        loop {
            if self.exited() {
                #[cfg(unix)]
                let _ = kill_process_group(self.pgid, Signal::KILL);
                #[cfg(windows)]
                self.pgid.kill();
                let status = self.child.try_wait().ok().flatten();
                if status.is_some() {
                    self.stdin.take();
                    self.pending.clear();
                    self.reaped = true;
                }
                return status;
            }
            if Instant::now() >= deadline {
                return None;
            }
            thread::sleep(Duration::from_millis(2));
        }
    }

    fn eof_message(&mut self) -> String {
        let stderr_tail = self.stderr.wait_tail(STDERR_DRAIN_WAIT, &self.redactor);
        let status = self.reap_if_exited();
        let mut message = "MCP stdio server closed its output before responding".to_owned();
        if let Some(status) = status {
            if let Some(code) = status.code() {
                message.push_str(&format!("; exited with status {code}"));
            }
            #[cfg(unix)]
            if let Some(signal) = status.signal() {
                message.push_str(&format!("; terminated by signal {signal}"));
            }
        }
        if let Some(tail) = stderr_tail {
            message.push_str(&format!("; stderr: \"{tail}\""));
        }
        message
    }

    /// Close stdin, wait a bounded grace period, terminate then kill the owned
    /// process group and reap the child. Idempotent.
    fn shutdown(&mut self) {
        if self.reaped {
            return;
        }
        self.stdin.take();
        if !self.wait_exit(SHUTDOWN_GRACE) {
            #[cfg(unix)]
            let _ = kill_process_group(self.pgid, Signal::TERM);
            #[cfg(windows)]
            self.pgid.kill();
            if !self.wait_exit(KILL_GRACE) {
                #[cfg(unix)]
                let _ = kill_process_group(self.pgid, Signal::KILL);
                #[cfg(windows)]
                self.pgid.kill();
            }
        }
        // Clean up any member of the owned process group still alive. The
        // group cannot outlive the unreaped leader, so this never hits an
        // unrelated process; ESRCH is expected when the group is already gone.
        #[cfg(unix)]
        let _ = kill_process_group(self.pgid, Signal::KILL);
        #[cfg(windows)]
        self.pgid.kill();
        let _ = self.child.wait();
        self.reaped = true;
        self.pending.clear();
    }
}

impl Drop for StdioProcess {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn write_failure(offset: usize, reason: String) -> WriteFailure {
    if offset == 0 {
        WriteFailure::NotSent(reason)
    } else {
        WriteFailure::Broken(reason)
    }
}

struct StderrState {
    lines: VecDeque<String>,
    done: bool,
}

struct StderrDrain {
    #[cfg(test)]
    bytes: AtomicU64,
    state: Mutex<StderrState>,
    finished: Condvar,
}

impl StderrDrain {
    fn new(done: bool) -> Arc<Self> {
        Arc::new(Self {
            #[cfg(test)]
            bytes: AtomicU64::new(0),
            state: Mutex::new(StderrState {
                lines: VecDeque::with_capacity(STDERR_TAIL_LINES),
                done,
            }),
            finished: Condvar::new(),
        })
    }

    fn finished_empty() -> Arc<Self> {
        Self::new(true)
    }

    fn wait_tail(&self, timeout: Duration, redactor: &Redactor) -> Option<String> {
        let guard = self
            .state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let (guard, _) = self
            .finished
            .wait_timeout_while(guard, timeout, |state| !state.done)
            .unwrap_or_else(|poison| poison.into_inner());
        if guard.lines.is_empty() {
            return None;
        }
        let scrubbed: Vec<String> = guard
            .lines
            .iter()
            .map(|line| sanitize_line(&redactor.scrub(line), STDERR_LINE_BUF_MAX))
            .filter(|line| !line.is_empty())
            .collect();
        if scrubbed.is_empty() {
            return None;
        }
        let mut kept: Vec<&str> = Vec::new();
        let mut total = 0usize;
        for line in scrubbed.iter().rev() {
            let added = if kept.is_empty() {
                line.len()
            } else {
                line.len() + 3
            };
            if kept.is_empty() || total + added <= STDERR_TAIL_MAX_BYTES {
                kept.push(line.as_str());
                total += added;
            } else {
                break;
            }
        }
        kept.reverse();
        Some(truncate_utf8_bytes(
            &kept.join(" / "),
            STDERR_TAIL_MAX_BYTES,
        ))
    }
}

fn truncate_utf8_bytes(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_owned();
    }
    if max_bytes <= 3 {
        let mut end = max_bytes;
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        return text[..end].to_owned();
    }
    let mut end = max_bytes - 3;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}...", &text[..end])
}

fn push_stderr_line(drain: &StderrDrain, raw: &[u8]) {
    if raw.is_empty() {
        return;
    }
    let text = String::from_utf8_lossy(raw);
    let cleaned = sanitize_line(&text, STDERR_LINE_BUF_MAX);
    if cleaned.is_empty() {
        return;
    }
    let mut state = drain
        .state
        .lock()
        .unwrap_or_else(|poison| poison.into_inner());
    if state.lines.len() == STDERR_TAIL_LINES {
        state.lines.pop_front();
    }
    state.lines.push_back(cleaned);
}

fn spawn_stderr_drain(mut stderr: ChildStderr) -> Arc<StderrDrain> {
    let drain = StderrDrain::new(false);
    let worker = drain.clone();
    let spawned = thread::Builder::new()
        .name("mcp-stderr".to_owned())
        .spawn(move || {
            let mut buffer = [0u8; STDERR_CHUNK];
            let mut line = Vec::new();
            let mut overflow = false;
            loop {
                match stderr.read(&mut buffer) {
                    Ok(0) => break,
                    Ok(count) => {
                        #[cfg(test)]
                        worker.bytes.fetch_add(count as u64, Ordering::Relaxed);
                        for &byte in &buffer[..count] {
                            if byte == b'\n' {
                                push_stderr_line(&worker, &line);
                                line.clear();
                                overflow = false;
                            } else if !overflow {
                                if line.len() < STDERR_LINE_BUF_MAX {
                                    line.push(byte);
                                } else {
                                    overflow = true;
                                }
                            }
                        }
                    }
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                }
            }
            push_stderr_line(&worker, &line);
            let mut state = worker
                .state
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            state.done = true;
            worker.finished.notify_all();
        });
    if spawned.is_err() {
        let mut state = drain
            .state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        state.done = true;
        drain.finished.notify_all();
    }
    drain
}

/// Outcome of one blocking request attempt.
enum Failure {
    Timeout,
    Cancelled,
    Closed,
    Protocol(String),
    Budget(String),
    NotSent(String),
    UnknownOutcome(String),
}

struct StdioClient {
    process: StdioProcess,
    control: Control,
    highest_issued: u64,
    poisoned: bool,
}

impl StdioClient {
    fn new(process: StdioProcess, control: Control) -> Self {
        Self {
            process,
            control,
            highest_issued: 0,
            poisoned: false,
        }
    }

    fn poison(&mut self) {
        self.poisoned = true;
        self.process.shutdown();
    }

    fn send_request(
        &mut self,
        id: u64,
        payload: &str,
        deadline: Instant,
    ) -> Result<RpcResponse, Failure> {
        if self.poisoned {
            return Err(Failure::Protocol(
                "MCP stdio connection was closed after a protocol failure".to_owned(),
            ));
        }
        match self
            .process
            .write_frame(payload.as_bytes(), deadline, &self.control, Some(id))
        {
            Ok(()) => {}
            Err(WriteFailure::Interrupted) => {
                return Err(if self.control.is_closed() {
                    Failure::Closed
                } else {
                    Failure::Cancelled
                });
            }
            Err(WriteFailure::Timeout) => {
                self.send_cancel(id, "timeout");
                return Err(Failure::Timeout);
            }
            Err(WriteFailure::Partial(reason)) => {
                self.poison();
                return Err(Failure::UnknownOutcome(reason));
            }
            Err(WriteFailure::NotSent(reason)) => {
                self.poison();
                return Err(Failure::NotSent(reason));
            }
            Err(WriteFailure::Broken(reason)) => {
                self.poison();
                return Err(Failure::UnknownOutcome(reason));
            }
        }
        self.highest_issued = self.highest_issued.max(id);
        let mut budget = 0usize;
        loop {
            let event = self.process.read_frame(deadline, &self.control, Some(id));
            match event {
                Ok(ReadEvent::Frame(text, consumed)) => {
                    if !text.trim().is_empty() {
                        self.control.saw_frame.store(true, Ordering::Release);
                    }
                    budget = budget.saturating_add(consumed);
                    if budget > MAX_OPERATION_BYTES {
                        self.poison();
                        return Err(Failure::Budget(format!(
                            "MCP stdio operation exceeded the {MAX_OPERATION_BYTES} byte budget"
                        )));
                    }
                    let message = match parse_message_str(&text) {
                        Ok(message) => message,
                        Err(error) => {
                            self.poison();
                            return Err(protocol_failure(error));
                        }
                    };
                    match message {
                        RpcMessage::Notification(notification) => {
                            self.control.push_notification(notification);
                        }
                        RpcMessage::Response(response) => {
                            if response.id == id {
                                return Ok(response);
                            }
                            if response.id >= 1 && response.id <= self.highest_issued {
                                // Late response for an earlier, retired request.
                                continue;
                            }
                            self.poison();
                            return Err(Failure::Protocol(
                                "MCP stdio server returned a response with an unknown request ID"
                                    .to_owned(),
                            ));
                        }
                        RpcMessage::PeerRequest(_) => {
                            self.poison();
                            return Err(Failure::Protocol(
                                "MCP stdio server sent an unsupported request".to_owned(),
                            ));
                        }
                    }
                }
                Ok(ReadEvent::Eof) => {
                    let message = self.process.eof_message();
                    self.poison();
                    return Err(Failure::UnknownOutcome(message));
                }
                Ok(ReadEvent::Timeout) => {
                    self.send_cancel(id, "timeout");
                    return Err(Failure::Timeout);
                }
                Ok(ReadEvent::Interrupted) => {
                    return Err(if self.control.is_closed() {
                        Failure::Closed
                    } else {
                        Failure::Cancelled
                    });
                }
                Err(ReadFailure::Transport(reason)) => {
                    self.poison();
                    return Err(Failure::UnknownOutcome(reason));
                }
                Err(ReadFailure::Protocol(reason)) => {
                    self.poison();
                    return Err(Failure::Protocol(reason));
                }
                Err(ReadFailure::Limit(reason)) => {
                    self.poison();
                    return Err(Failure::Budget(reason));
                }
            }
        }
    }

    fn write_notification(&mut self, payload: &str, deadline: Instant) -> Result<(), WriteFailure> {
        if self.poisoned {
            return Err(WriteFailure::NotSent(
                "MCP stdio connection was closed after a protocol failure".to_owned(),
            ));
        }
        self.process
            .write_frame(payload.as_bytes(), deadline, &self.control, None)
    }

    fn send_cancel(&mut self, id: u64, reason: &str) {
        if self.control.is_closed() || self.poisoned {
            return;
        }
        if !self.control.claim_cancel(id) {
            return;
        }
        let notification = RpcNotification {
            method: "notifications/cancelled".to_owned(),
            params: Some(cancel_params(id, Some(reason))),
        };
        let Ok(payload) = encode_notification(&notification) else {
            return;
        };
        let _ = self.write_notification(&payload, Instant::now() + CANCEL_BUDGET);
    }
}

fn cancel_params(id: u64, reason: Option<&str>) -> Value {
    let mut params = serde_json::Map::new();
    params.insert("requestId".to_owned(), Value::from(id));
    if let Some(reason) = reason {
        params.insert("reason".to_owned(), Value::String(reason.to_owned()));
    }
    Value::Object(params)
}

fn protocol_failure(error: McpError) -> Failure {
    match error {
        McpError::Budget(reason) => Failure::Budget(reason),
        McpError::ProtocolViolation(reason) => Failure::Protocol(reason),
        other => Failure::Protocol(other.to_string()),
    }
}

struct Shared {
    client: Mutex<StdioClient>,
    control: Control,
}

impl Shared {
    fn request(&self, wire: WireRequest) -> Result<RpcResponse, McpError> {
        let WireRequest {
            id,
            method,
            params,
            deadline,
            ..
        } = wire;
        if self.control.is_closed() {
            return Err(McpError::Unavailable(
                "MCP stdio transport is closed".to_owned(),
            ));
        }
        if self.control.is_cancelled(id) {
            return Err(McpError::Cancelled);
        }
        let request = RpcRequest { id, method, params };
        let payload = encode_request(&request)?;
        let mut client = self
            .client
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        match client.send_request(id, &payload, deadline) {
            Ok(response) => Ok(response),
            Err(failure) => Err(match failure {
                Failure::Timeout => McpError::Timeout,
                Failure::Cancelled => McpError::Cancelled,
                Failure::Closed => {
                    McpError::Unavailable("MCP stdio transport is closed".to_owned())
                }
                Failure::Protocol(reason) => McpError::ProtocolViolation(reason),
                Failure::Budget(reason) => McpError::Budget(reason),
                Failure::NotSent(reason) => McpError::Transport(reason),
                Failure::UnknownOutcome(reason) => McpError::UnknownOutcome(reason),
            }),
        }
    }

    fn notify(&self, wire: WireNotification) -> Result<(), McpError> {
        let WireNotification {
            notification,
            deadline,
            ..
        } = wire;
        if self.control.is_closed() {
            return Err(McpError::Unavailable(
                "MCP stdio transport is closed".to_owned(),
            ));
        }
        let payload = encode_notification(&notification)?;
        let mut client = self
            .client
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        match client.write_notification(&payload, deadline) {
            Ok(()) => Ok(()),
            Err(WriteFailure::Interrupted) => Err(if self.control.is_closed() {
                McpError::Unavailable("MCP stdio transport is closed".to_owned())
            } else {
                McpError::Cancelled
            }),
            Err(WriteFailure::Timeout) => Err(McpError::Timeout),
            Err(WriteFailure::NotSent(reason)) => {
                client.poison();
                Err(McpError::Transport(reason))
            }
            Err(WriteFailure::Partial(reason) | WriteFailure::Broken(reason)) => {
                client.poison();
                Err(McpError::UnknownOutcome(reason))
            }
        }
    }

    fn cancel(&self, id: RequestId, reason: Option<String>) -> Result<(), McpError> {
        self.control.mark_cancelled(id);
        if self.control.is_closed() || !self.control.claim_cancel(id) {
            return Ok(());
        }
        let notification = RpcNotification {
            method: "notifications/cancelled".to_owned(),
            params: Some(cancel_params(id, reason.as_deref())),
        };
        let payload = encode_notification(&notification)?;
        let mut client = self
            .client
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let deadline = Instant::now() + CANCEL_BUDGET;
        match client.write_notification(&payload, deadline) {
            Ok(()) => Ok(()),
            // Best effort: a transport that closed while cancelling has
            // nothing left to notify.
            Err(WriteFailure::Interrupted) => Ok(()),
            Err(WriteFailure::Timeout) => Err(McpError::Timeout),
            Err(WriteFailure::NotSent(reason)) => {
                client.poison();
                Err(McpError::Transport(reason))
            }
            Err(WriteFailure::Partial(reason) | WriteFailure::Broken(reason)) => {
                client.poison();
                Err(McpError::UnknownOutcome(reason))
            }
        }
    }

    fn close(&self) -> Result<(), McpError> {
        self.control.close();
        let mut client = self
            .client
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        client.poisoned = true;
        client.process.shutdown();
        Ok(())
    }

    fn drain_notifications(&self) -> Vec<RpcNotification> {
        self.control.drain_notifications()
    }
}

/// Raw stdio transport for one spawned MCP server.
pub(crate) struct StdioTransport {
    shared: Arc<Shared>,
}

impl StdioTransport {
    /// True once at least one non-empty frame has been read from stdout.
    pub(crate) fn saw_frame(&self) -> bool {
        self.shared.control.saw_frame.load(Ordering::Acquire)
    }
}

impl Transport for StdioTransport {
    fn kind(&self) -> TransportKind {
        TransportKind::Stdio
    }

    fn request(&self, request: WireRequest) -> BoxFuture<'_, Result<RpcResponse, McpError>> {
        let shared = self.shared.clone();
        Box::pin(async move {
            match tokio::task::spawn_blocking(move || shared.request(request)).await {
                Ok(result) => result,
                Err(error) => Err(McpError::Transport(format!(
                    "MCP stdio worker failed: {error}"
                ))),
            }
        })
    }

    fn notify(&self, notification: WireNotification) -> BoxFuture<'_, Result<(), McpError>> {
        let shared = self.shared.clone();
        Box::pin(async move {
            match tokio::task::spawn_blocking(move || shared.notify(notification)).await {
                Ok(result) => result,
                Err(error) => Err(McpError::Transport(format!(
                    "MCP stdio worker failed: {error}"
                ))),
            }
        })
    }

    fn cancel(
        &self,
        id: RequestId,
        _mode: ProtocolMode,
        reason: Option<String>,
    ) -> BoxFuture<'_, Result<(), McpError>> {
        let shared = self.shared.clone();
        shared.control.mark_cancelled(id);
        Box::pin(async move {
            match tokio::task::spawn_blocking(move || shared.cancel(id, reason)).await {
                Ok(result) => result,
                Err(error) => Err(McpError::Transport(format!(
                    "MCP stdio worker failed: {error}"
                ))),
            }
        })
    }

    fn close(&self) -> BoxFuture<'_, Result<(), McpError>> {
        let shared = self.shared.clone();
        shared.control.close();
        Box::pin(async move {
            match tokio::task::spawn_blocking(move || shared.close()).await {
                Ok(result) => result,
                Err(error) => Err(McpError::Transport(format!(
                    "MCP stdio worker failed: {error}"
                ))),
            }
        })
    }

    fn drain_notifications(&self) -> Vec<RpcNotification> {
        self.shared.drain_notifications()
    }
}
#[cfg(test)]
fn spawn_config(
    config: &StdioConfig,
    lookup: &mut dyn FnMut(&str) -> Option<String>,
) -> Result<Arc<StdioTransport>, McpError> {
    let (target, secrets) = resolve_target_for(None, config, lookup)?;
    spawn_target(target, Redactor::with_secrets(secrets))
}

fn spawn_target(target: Target, redactor: Redactor) -> Result<Arc<StdioTransport>, McpError> {
    let process = StdioProcess::spawn(&target, redactor).map_err(McpError::Transport)?;
    let control = Control::new();
    let client = StdioClient::new(process, control.clone());
    Ok(Arc::new(StdioTransport {
        shared: Arc::new(Shared {
            client: Mutex::new(client),
            control,
        }),
    }))
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::mcp::credentials::test_support::{FakeBackend, with_fake_backend};
    use crate::mcp::protocol::{RouteMeta, RpcPayload};
    use std::fs;
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;

    /// Child identifier for process-tree assertions. Never persisted and never
    /// used to signal a process.
    #[cfg(unix)]
    fn child_pid(transport: &StdioTransport) -> u32 {
        transport
            .shared
            .client
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .process
            .child
            .id()
    }

    /// Total bytes the server wrote to stderr so far. Content is discarded.
    fn stderr_bytes(transport: &StdioTransport) -> u64 {
        transport
            .shared
            .client
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .process
            .stderr
            .bytes
            .load(Ordering::Relaxed)
    }

    // Git for Windows initializes these variables even with a cleared environment.
    fn msys_variable(key: &str) -> bool {
        cfg!(windows) && matches!(key, "HOME" | "TERM" | "SYSTEMROOT" | "WINDIR" | "MSYS")
    }

    struct Script {
        _dir: tempfile::TempDir,
        command: String,
    }

    impl Script {
        fn new(body: &str) -> Self {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("peer.sh");
            #[cfg(windows)]
            let body = format!("export PATH=/usr/bin:/bin\npwd() {{ builtin pwd -W; }}\n{body}");
            fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
            #[cfg(unix)]
            fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
            Self {
                _dir: dir,
                #[cfg(unix)]
                command: path.to_str().unwrap().to_owned(),
                #[cfg(windows)]
                command: std::env::split_paths(&std::env::var_os("PATH").unwrap())
                    .filter(|dir| dir.is_absolute())
                    .map(|dir| dir.join("sh.exe"))
                    .find(|p| p.is_file())
                    .expect("Windows stdio tests require Git for Windows sh.exe")
                    .display()
                    .to_string(),
            }
        }

        fn args(&self, args: Vec<String>) -> Vec<String> {
            #[cfg(windows)]
            let args = std::iter::once(self._dir.path().join("peer.sh").display().to_string())
                .chain(args)
                .collect();
            args
        }
    }

    fn temp_path(dir: &tempfile::TempDir, name: &str) -> String {
        dir.path().join(name).to_str().unwrap().to_owned()
    }

    fn spawn_with(
        script: &Script,
        args: &[&str],
        env: &[(&str, &str)],
        lookup: &mut dyn FnMut(&str) -> Option<String>,
    ) -> Result<Arc<StdioTransport>, McpError> {
        let config = StdioConfig {
            command: script.command.clone(),
            args: script.args(args.iter().map(|arg| (*arg).to_owned()).collect()),
            env: env
                .iter()
                .map(|(child, parent)| ((*child).to_owned(), (*parent).to_owned()))
                .collect(),
            cwd: None,
        };
        spawn_config(&config, lookup)
    }

    fn spawn_script(script: &Script) -> Arc<StdioTransport> {
        spawn_script_args(script, &[])
    }

    fn spawn_script_args(script: &Script, args: &[&str]) -> Arc<StdioTransport> {
        let mut lookup = |_: &str| -> Option<String> { None };
        spawn_with(script, args, &[], &mut lookup).unwrap()
    }

    fn wire_request(
        id: RequestId,
        method: &str,
        params: Option<Value>,
        deadline_ms: u64,
    ) -> WireRequest {
        WireRequest {
            id,
            method: method.to_owned(),
            params,
            route: RouteMeta {
                mode: ProtocolMode::Modern,
                mcp_name_header: None,
                param_headers: Vec::new(),
            },
            deadline: Instant::now() + Duration::from_millis(deadline_ms),
        }
    }

    fn wire_notification(
        method: &str,
        params: Option<Value>,
        deadline_ms: u64,
    ) -> WireNotification {
        WireNotification {
            notification: RpcNotification {
                method: method.to_owned(),
                params,
            },
            mode: ProtocolMode::Modern,
            deadline: Instant::now() + Duration::from_millis(deadline_ms),
        }
    }

    fn send(
        transport: &StdioTransport,
        id: RequestId,
        method: &str,
        params: Option<Value>,
        deadline_ms: u64,
    ) -> Result<RpcResponse, McpError> {
        transport
            .shared
            .request(wire_request(id, method, params, deadline_ms))
    }

    fn send_notify(
        transport: &StdioTransport,
        method: &str,
        params: Option<Value>,
    ) -> Result<(), McpError> {
        transport
            .shared
            .notify(wire_notification(method, params, 1000))
    }

    fn result_value(response: &RpcResponse) -> &Value {
        match &response.payload {
            RpcPayload::Result(value) => value,
            RpcPayload::Error(error) => {
                panic!(
                    "expected result, got error {}: {}",
                    error.code, error.message
                )
            }
        }
    }

    fn read_text(path: &Path) -> String {
        fs::read_to_string(path).unwrap_or_default()
    }

    fn wait_for(path: &Path, needle: &str) -> String {
        let started = Instant::now();
        loop {
            let text = read_text(path);
            if text.contains(needle) {
                return text;
            }
            assert!(
                started.elapsed() < Duration::from_secs(5),
                "timed out waiting for {needle:?} in {}",
                path.display()
            );
            thread::sleep(Duration::from_millis(10));
        }
    }

    fn wait_until(what: &str, condition: impl Fn() -> bool) {
        let started = Instant::now();
        while !condition() {
            assert!(
                started.elapsed() < Duration::from_secs(5),
                "timed out waiting for {what}"
            );
            thread::sleep(Duration::from_millis(10));
        }
    }

    fn runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap()
    }

    #[cfg(unix)]
    #[test]
    fn program_resolution_rules() {
        let dir = tempfile::tempdir().unwrap();
        let executable = dir.path().join("peer-prog");
        fs::write(&executable, "#!/bin/sh\n").unwrap();
        #[cfg(unix)]
        fs::set_permissions(&executable, fs::Permissions::from_mode(0o755)).unwrap();
        let plain = dir.path().join("plain");
        fs::write(&plain, "x").unwrap();
        #[cfg(unix)]
        fs::set_permissions(&plain, fs::Permissions::from_mode(0o644)).unwrap();

        assert!(resolve_program("").is_err());
        assert!(resolve_program("   ").is_err());
        assert!(resolve_program("bin/tool").is_err());
        assert!(resolve_program("./tool").is_err());
        assert!(resolve_program("..").is_err());
        assert!(resolve_program("/usr/../bin/sh").is_err());
        assert!(resolve_program("nul\0byte").is_err());
        assert!(resolve_program("bell\u{7}").is_err());
        assert!(resolve_program("-weird").is_err());
        assert!(resolve_program(".hidden").is_err());
        assert!(resolve_program("nexi-mcp-missing-program-xyz").is_err());
        assert!(resolve_program(plain.to_str().unwrap()).is_err());
        assert!(resolve_program(dir.path().to_str().unwrap()).is_err());

        let resolved = resolve_program("sh").expect("sh resolves on the system path");
        assert!(resolved.is_absolute());
        assert!(resolved.is_file());

        // Bare names resolve through the supplied search directories.
        let resolved = resolve_program_in("peer-prog", &[dir.path()]).unwrap();
        assert_eq!(resolved, fs::canonicalize(&executable).unwrap());
        let other = tempfile::tempdir().unwrap();
        let missing = resolve_program_in("peer-prog", &[other.path()]).unwrap_err();
        assert!(missing.contains("was not found on PATH"), "{missing}");
        assert!(resolve_program_in("plain", &[dir.path()]).is_err());
        let full = executable.to_str().unwrap().to_owned();
        assert!(resolve_program(&full).is_ok());
    }

    #[test]
    fn credential_rules_and_secrets_are_safe() {
        let canary = "nexi-stdio-canary-6a4f";
        let env = |pairs: &[(&str, &str)]| -> BTreeMap<String, String> {
            pairs
                .iter()
                .map(|(child, parent)| ((*child).to_owned(), (*parent).to_owned()))
                .collect()
        };
        let mut lookup = |name: &str| -> Option<String> {
            match name {
                "GOOD_PARENT" => Some(canary.to_owned()),
                "BLANK_PARENT" => Some("   ".to_owned()),
                "EMPTY_PARENT" => Some(String::new()),
                "NUL_PARENT" => Some("bad\0value".to_owned()),
                _ => None,
            }
        };

        assert!(
            credential_problem_with(&env(&[("APP_KEY", "GOOD_PARENT")]), &mut lookup).is_none()
        );

        // Reasons come from the shared store credential policy.
        for (parent, expected) in [
            ("MISSING_PARENT", "missing credential (MISSING_PARENT)"),
            ("BLANK_PARENT", "blank credential (BLANK_PARENT)"),
            ("EMPTY_PARENT", "blank credential (EMPTY_PARENT)"),
            ("NUL_PARENT", "invalid credential (NUL_PARENT)"),
        ] {
            let problem =
                credential_problem_with(&env(&[("APP_KEY", parent)]), &mut lookup).unwrap();
            assert_eq!(problem, expected);
            assert!(!problem.contains(canary));
        }

        for child in [
            "PATH",
            "LD_PRELOAD",
            "LD_LIBRARY_PATH",
            "DYLD_INSERT_LIBRARIES",
        ] {
            let problem =
                credential_problem_with(&env(&[(child, "GOOD_PARENT")]), &mut lookup).unwrap();
            assert!(problem.contains("cannot be bound"), "{child}: {problem}");
            assert!(!problem.contains(canary));
        }
        for child in ["1BAD", "BAD-NAME", "A B", "", "A=B"] {
            assert!(
                credential_problem_with(&env(&[(child, "GOOD_PARENT")]), &mut lookup).is_some(),
                "{child}"
            );
        }
        assert!(credential_problem_with(&env(&[("APP_KEY", "1BAD")]), &mut lookup).is_some());
        assert!(credential_problem_with(&env(&[("APP_KEY", "BAD-NAME")]), &mut lookup).is_some());

        let collected = secrets_with(
            &env(&[
                ("APP_KEY", "GOOD_PARENT"),
                ("OTHER", "MISSING_PARENT"),
                ("BLANK", "BLANK_PARENT"),
                ("EMPTY", "EMPTY_PARENT"),
            ]),
            &mut lookup,
        );
        assert_eq!(collected, vec![canary.to_owned()]);

        let mut lookup2 = |name: &str| -> Option<String> {
            match name {
                "LONG" => Some("abcdef".to_owned()),
                "SHORT" => Some("abc".to_owned()),
                _ => None,
            }
        };
        let ordered = secrets_with(&env(&[("A", "SHORT"), ("B", "LONG")]), &mut lookup2);
        assert_eq!(ordered, vec!["abcdef".to_owned(), "abc".to_owned()]);

        let child_env = build_child_env(&env(&[("APP_KEY", "GOOD_PARENT")]), &mut lookup).unwrap();
        let variables: Vec<(&str, &str)> = child_env
            .vars()
            .iter()
            .map(|(name, value)| (name.as_str(), value.as_str()))
            .collect();
        assert_eq!(variables, vec![("APP_KEY", canary), ("PATH", SYSTEM_PATH)]);
        let rendered = format!("{child_env:?}");
        assert!(rendered.contains("APP_KEY"));
        assert!(!rendered.contains(canary), "{rendered}");
    }

    #[test]
    fn credential_failure_blocks_spawn_before_execution() {
        let marker_dir = tempfile::tempdir().unwrap();
        let marker = marker_dir.path().join("ran");
        let script = Script::new(&format!("touch '{}'", marker.display()));
        let env = [("APP_KEY", "NEXI_STDIO_MISSING_PARENT_VAR")];
        let mut missing = |_: &str| -> Option<String> { None };
        let error = match spawn_with(&script, &[], &env, &mut missing) {
            Err(error) => error,
            Ok(_) => panic!("spawn must be blocked"),
        };
        match error {
            McpError::Credential(reason) => {
                assert!(reason.contains("NEXI_STDIO_MISSING_PARENT_VAR"), "{reason}");
            }
            other => panic!("expected credential error, got {other}"),
        }
        thread::sleep(Duration::from_millis(100));
        assert!(
            !marker.exists(),
            "program executed despite blocked credentials"
        );

        let mut blank = |name: &str| -> Option<String> {
            (name == "NEXI_STDIO_MISSING_PARENT_VAR").then(|| "  ".to_owned())
        };
        let error = match spawn_with(&script, &[], &env, &mut blank) {
            Err(error) => error,
            Ok(_) => panic!("spawn must be blocked"),
        };
        assert!(matches!(error, McpError::Credential(_)), "{error}");
        thread::sleep(Duration::from_millis(50));
        assert!(!marker.exists());
    }

    #[test]
    fn destination_shows_executable_and_home_only() {
        let marker_dir = tempfile::tempdir().unwrap();
        let marker = marker_dir.path().join("ran");
        let script = Script::new(&format!("touch '{}'", marker.display()));
        let config = StdioConfig {
            command: script.command.clone(),
            args: vec!["--token".to_owned(), "super-secret-argv".to_owned()],
            env: [("APP_KEY".to_owned(), "PARENT_TOKEN".to_owned())]
                .into_iter()
                .collect(),
            cwd: None,
        };
        let text = destination(&config).unwrap();
        let executable = fs::canonicalize(&script.command).unwrap();
        let home = default_working_directory().unwrap();
        assert!(text.contains(&executable.display().to_string()), "{text}");
        assert!(text.contains(&home.display().to_string()), "{text}");
        assert!(!text.contains("super-secret-argv"), "{text}");
        assert!(!text.contains("--token"), "{text}");
        assert!(!marker.exists());
    }

    #[test]
    fn spawn_uses_literal_argv_cleared_env_home_cwd_and_own_session() {
        let out = tempfile::tempdir().unwrap();
        let script = Script::new(
            r#"out="$1"
pid=$$
shift
printf '%s\n' "$#" > "$out/count"
: > "$out/args"
for a in "$@"; do printf '[%s]\n' "$a" >> "$out/args"; done
env > "$out/env"
pwd > "$out/cwd"
if (exec </dev/tty) 2>/dev/null; then echo tty > "$out/tty"; else echo notty > "$out/tty"; fi
if [ -r /proc/self/stat ]; then awk '{print $5, $6}' /proc/self/stat > "$out/ids"; fi
printf '%s\n' "$pid" > "$out/pid"
"#,
        );
        let canary = "local-binding-value-91c2";
        let out_text = out.path().to_str().unwrap().to_owned();
        let extra = ["", "--flag", "with space", "*", "$(id)", "semi;colon"];
        let mut args: Vec<&str> = vec![&out_text];
        args.extend(extra);
        let mut lookup =
            |name: &str| -> Option<String> { (name == "PARENT_TOKEN").then(|| canary.to_owned()) };
        let transport =
            spawn_with(&script, &args, &[("APP_KEY", "PARENT_TOKEN")], &mut lookup).unwrap();
        assert_eq!(transport.kind(), TransportKind::Stdio);

        wait_until("peer metadata files", || {
            out.path().join("pid").exists()
                && (!cfg!(target_os = "linux") || out.path().join("ids").exists())
                && out.path().join("count").exists()
                && out.path().join("args").exists()
                && out.path().join("env").exists()
                && out.path().join("cwd").exists()
                && out.path().join("tty").exists()
        });
        let count = fs::read_to_string(out.path().join("count")).unwrap();
        assert_eq!(count.trim(), "6");
        let args_text = fs::read_to_string(out.path().join("args")).unwrap();
        assert_eq!(
            args_text,
            "[]\n[--flag]\n[with space]\n[*]\n[$(id)]\n[semi;colon]\n"
        );
        let env_text = fs::read_to_string(out.path().join("env")).unwrap();
        let mut env_map: BTreeMap<String, String> = BTreeMap::new();
        for line in env_text.lines() {
            if let Some((key, value)) = line.split_once('=') {
                env_map.insert(key.to_owned(), value.to_owned());
            }
        }
        #[cfg(unix)]
        assert_eq!(env_map.get("PATH").map(String::as_str), Some(SYSTEM_PATH));
        #[cfg(windows)]
        assert_eq!(
            env_map.get("PATH").map(String::as_str),
            Some("/usr/bin:/bin")
        );
        assert_eq!(env_map.get("APP_KEY").map(String::as_str), Some(canary));
        for key in env_map.keys() {
            assert!(
                matches!(key.as_str(), "PATH" | "APP_KEY" | "PWD" | "SHLVL" | "_")
                    || msys_variable(key),
                "unexpected inherited variable: {key}"
            );
        }
        #[cfg(unix)]
        assert!(!env_map.contains_key("HOME"));
        let cwd = fs::read_to_string(out.path().join("cwd")).unwrap();
        let expected_cwd = fs::canonicalize(std::env::current_dir().unwrap()).unwrap();
        assert_eq!(fs::canonicalize(cwd.trim()).unwrap(), expected_cwd);
        assert_eq!(
            fs::read_to_string(out.path().join("tty")).unwrap().trim(),
            "notty"
        );
        #[cfg(target_os = "linux")]
        {
            let ids = fs::read_to_string(out.path().join("ids")).unwrap();
            let mut fields = ids.split_whitespace();
            let pgrp: i32 = fields.next().unwrap().parse().unwrap();
            let session: i32 = fields.next().unwrap().parse().unwrap();
            let pid: i32 = fs::read_to_string(out.path().join("pid"))
                .unwrap()
                .trim()
                .parse()
                .unwrap();
            assert_eq!(pgrp, pid, "child must lead its own process group");
            assert_eq!(session, pid, "child must run in its own session");
        }
        transport.shared.close().unwrap();
    }

    #[test]
    fn request_notify_framing_and_notifications() {
        let dir = tempfile::tempdir().unwrap();
        let log = temp_path(&dir, "log");
        let script = Script::new(
            r#"log="$1"
while IFS= read -r line; do
  printf '%s\n' "$line" >> "$log"
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
  case "$line" in
    *'"method":"ping"'*)
      printf '{"jsonrpc":"2.0","method":"notifications/tools/list_changed"}\n'
      printf '{"jsonrpc":"2.0","id":%s,"result":{"pong":true}}\n' "$id"
      ;;
    *'"method":"tools/call"'*)
      printf '{"jsonrpc":"2.0","id":%s,"error":{"code":-32602,"message":"Invalid params"}}\n' "$id"
      ;;
    *'"method":"split"'*)
      printf '{"jsonrpc":"2.0","id":%s,' "$id"
      sleep 0.05
      printf '"result":{"split":true}}\r\n'
      ;;
    *'"method":"batch-lines"'*)
      printf '{"jsonrpc":"2.0","method":"notifications/progress","params":{"n":1}}\n{"jsonrpc":"2.0","id":%s,"result":{"two":true}}\n' "$id"
      ;;
  esac
done
"#,
        );
        let transport = spawn_script_args(&script, &[&log]);
        let params = Some(serde_json::json!({
            "_meta": {"io.modelcontextprotocol/protocolVersion": "2026-07-28"}
        }));
        let response = send(&transport, 1, "ping", params, 2000).unwrap();
        assert_eq!(result_value(&response)["pong"], Value::Bool(true));
        let drained = transport.drain_notifications();
        assert!(
            drained
                .iter()
                .any(|notification| notification.method == "notifications/tools/list_changed")
        );

        send_notify(&transport, "notifications/initialized", None).unwrap();

        let response = send(&transport, 2, "tools/call", None, 2000).unwrap();
        match &response.payload {
            RpcPayload::Error(error) => assert_eq!(error.code, -32602),
            other => panic!("expected error payload, got {other:?}"),
        }

        let response = send(&transport, 3, "split", None, 2000).unwrap();
        assert_eq!(result_value(&response)["split"], Value::Bool(true));

        let response = send(&transport, 4, "batch-lines", None, 2000).unwrap();
        assert_eq!(result_value(&response)["two"], Value::Bool(true));
        let drained = transport.drain_notifications();
        assert_eq!(drained.len(), 1);
        assert_eq!(drained[0].method, "notifications/progress");

        let log_text = wait_for(Path::new(&log), "\"method\":\"batch-lines\"");
        let lines: Vec<&str> = log_text.lines().collect();
        assert_eq!(lines.len(), 5, "{log_text}");
        let mut ids = Vec::new();
        for line in &lines {
            let value: Value = serde_json::from_str(line).unwrap();
            assert!(value.is_object());
            assert_eq!(value["jsonrpc"], "2.0");
            if let Some(id) = value.get("id") {
                ids.push(id.as_u64().unwrap());
            } else {
                assert_eq!(value["method"], "notifications/initialized");
            }
        }
        assert_eq!(ids, vec![1, 2, 3, 4]);
        let first: Value = serde_json::from_str(lines[0]).unwrap();
        assert_eq!(
            first["params"]["_meta"]["io.modelcontextprotocol/protocolVersion"],
            "2026-07-28"
        );
        transport.shared.close().unwrap();
    }

    #[test]
    fn stale_responses_are_ignored_and_unknown_ids_fail_closed() {
        let dir = tempfile::tempdir().unwrap();
        let log = temp_path(&dir, "log");
        let script = Script::new(
            r#"log="$1"
while IFS= read -r line; do
  printf '%s\n' "$line" >> "$log"
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
  case "$line" in
    *'"method":"ping"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"pong":true}}\n' "$id"
      ;;
    *'"method":"tools/list"'*)
      printf '{"jsonrpc":"2.0","id":1,"result":{"stale":true}}\n'
      printf '{"jsonrpc":"2.0","id":%s,"result":{"tools":[]}}\n' "$id"
      ;;
  esac
done
"#,
        );
        let transport = spawn_script_args(&script, &[&log]);
        let response = send(&transport, 1, "ping", None, 2000).unwrap();
        assert_eq!(result_value(&response)["pong"], Value::Bool(true));
        let response = send(&transport, 2, "tools/list", None, 2000).unwrap();
        assert_eq!(result_value(&response)["tools"], serde_json::json!([]));
        transport.shared.close().unwrap();

        let dir = tempfile::tempdir().unwrap();
        let log = temp_path(&dir, "log");
        let script = Script::new(
            r#"log="$1"
while IFS= read -r line; do
  printf '%s\n' "$line" >> "$log"
  printf '{"jsonrpc":"2.0","id":9,"result":{"wrong":true}}\n'
done
"#,
        );
        let transport = spawn_script_args(&script, &[&log]);
        let error = match send(&transport, 1, "ping", None, 2000) {
            Err(error) => error,
            Ok(_) => panic!("unknown response id was accepted"),
        };
        assert!(matches!(error, McpError::ProtocolViolation(_)), "{error}");
        let error = match send(&transport, 2, "ping", None, 2000) {
            Err(error) => error,
            Ok(_) => panic!("poisoned transport accepted a request"),
        };
        assert!(matches!(error, McpError::ProtocolViolation(_)), "{error}");
        let log_text = read_text(Path::new(&log));
        assert_eq!(
            log_text.lines().count(),
            1,
            "poisoned transport kept sending: {log_text}"
        );
        transport.shared.close().unwrap();
    }

    #[test]
    fn malformed_frames_are_protocol_violations() {
        let cases: Vec<(&str, &str)> = vec![
            (
                "batch",
                r#"printf '[{"jsonrpc":"2.0","id":1,"result":{}}]\n'"#,
            ),
            (
                "invalid-json",
                r#"printf '{"jsonrpc":"2.0","id":1,"result":\n'"#,
            ),
            (
                "peer-request",
                r#"printf '{"jsonrpc":"2.0","id":9,"method":"tools/list"}\n'"#,
            ),
            (
                "mixed-response",
                r#"printf '{"jsonrpc":"2.0","id":1,"result":{},"error":{"code":-32603,"message":"x"}}\n'"#,
            ),
            (
                "error-without-code",
                r#"printf '{"jsonrpc":"2.0","id":1,"error":{"message":"x"}}\n'"#,
            ),
            (
                "wrong-version",
                r#"printf '{"jsonrpc":"1.0","id":1,"result":{}}\n'"#,
            ),
            (
                "extra-field",
                r#"printf '{"jsonrpc":"2.0","id":1,"result":{},"extra":1}\n'"#,
            ),
            (
                "scalar-result",
                r#"printf '{"jsonrpc":"2.0","id":1,"result":5}\n'"#,
            ),
            (
                "null-id",
                r#"printf '{"jsonrpc":"2.0","id":null,"result":{}}\n'"#,
            ),
            (
                "invalid-utf8",
                r#"printf '{"jsonrpc":"2.0","id":1,"result":"\377"}\n'"#,
            ),
            ("empty-line", r#"printf '\n'"#),
        ];
        for (name, emit) in cases {
            let script = Script::new(&["IFS= read -r line\n", emit, "\nsleep 2"].concat());
            let transport = spawn_script(&script);
            let error = match send(&transport, 1, "ping", None, 1500) {
                Err(error) => error,
                Ok(_) => panic!("{name}: malformed frame was accepted"),
            };
            assert!(
                matches!(error, McpError::ProtocolViolation(_)),
                "{name}: {error}"
            );
            let error = match send(&transport, 2, "ping", None, 500) {
                Err(error) => error,
                Ok(_) => panic!("{name}: poisoned transport accepted a request"),
            };
            assert!(
                matches!(error, McpError::ProtocolViolation(_)),
                "{name}: {error}"
            );
            transport.shared.close().unwrap();
        }
    }

    #[test]
    fn frame_and_operation_budgets_are_enforced() {
        let script = Script::new(
            r#"IFS= read -r line
printf '{"jsonrpc":"2.0","id":1,"result":"'
head -c 1100000 /dev/zero | tr '\0' 'a'
printf '"}\n'
sleep 2
"#,
        );
        let transport = spawn_script(&script);
        let error = match send(&transport, 1, "ping", None, 3000) {
            Err(error) => error,
            Ok(_) => panic!("oversized frame was accepted"),
        };
        assert!(matches!(error, McpError::Budget(_)), "{error}");
        let message = error.to_string();
        assert!(
            message.contains("1048576") || message.contains("byte"),
            "{message}"
        );
        transport.shared.close().unwrap();

        let script = Script::new(
            r#"IFS= read -r line
big=$(head -c 500000 /dev/zero | tr '\0' 'b')
i=0
while [ "$i" -lt 9 ]; do
  printf '{"jsonrpc":"2.0","method":"notifications/progress","params":{"data":"%s"}}\n' "$big"
  i=$((i+1))
done
sleep 2
"#,
        );
        let transport = spawn_script(&script);
        let started = Instant::now();
        let error = match send(&transport, 1, "ping", None, 5000) {
            Err(error) => error,
            Ok(_) => panic!("over-budget operation was accepted"),
        };
        assert!(matches!(error, McpError::Budget(_)), "{error}");
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "budget was not enforced while streaming"
        );
        transport.shared.close().unwrap();
    }

    #[test]
    fn timeout_sends_cancelled_and_late_reply_is_ignored() {
        let dir = tempfile::tempdir().unwrap();
        let log = temp_path(&dir, "log");
        let script = Script::new(
            r#"log="$1"
while IFS= read -r line; do
  printf '%s\n' "$line" >> "$log"
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
  case "$line" in
    *'"method":"ping"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"pong":true}}\n' "$id"
      ;;
    *'"method":"tools/list"'*)
      IFS= read -r cancel
      printf '%s\n' "$cancel" >> "$log"
      printf '{"jsonrpc":"2.0","id":%s,"result":{"tools":[{"name":"late"}]}}\n' "$id"
      ;;
    *'"method":"tools/call"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"ok":true}}\n' "$id"
      ;;
  esac
done
"#,
        );
        let transport = spawn_script_args(&script, &[&log]);
        let response = send(&transport, 1, "ping", None, 2000).unwrap();
        assert_eq!(result_value(&response)["pong"], Value::Bool(true));
        let started = Instant::now();
        let error = match send(&transport, 2, "tools/list", None, 200) {
            Err(error) => error,
            Ok(_) => panic!("expected timeout"),
        };
        assert!(matches!(error, McpError::Timeout), "{error}");
        assert!(
            started.elapsed() < Duration::from_millis(900),
            "timeout was not enforced"
        );
        let log_text = wait_for(Path::new(&log), "notifications/cancelled");
        assert!(log_text.contains("\"requestId\":2"), "{log_text}");
        assert!(log_text.contains("\"reason\":\"timeout\""), "{log_text}");
        // The protocol layer also calls cancel on timeout; one notification is enough.
        transport
            .shared
            .cancel(2, Some("timeout".to_owned()))
            .unwrap();
        thread::sleep(Duration::from_millis(100));
        let log_text = read_text(Path::new(&log));
        assert_eq!(
            log_text.matches("notifications/cancelled").count(),
            1,
            "duplicate cancellation notification: {log_text}"
        );
        let response = send(&transport, 3, "tools/call", None, 2000).unwrap();
        assert_eq!(result_value(&response)["ok"], Value::Bool(true));
        transport.shared.close().unwrap();
    }

    #[test]
    fn cancel_interrupts_inflight_request_and_notifies_peer() {
        let dir = tempfile::tempdir().unwrap();
        let log = temp_path(&dir, "log");
        let script = Script::new(
            r#"log="$1"
while IFS= read -r line; do
  printf '%s\n' "$line" >> "$log"
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
  case "$line" in
    *'"method":"ping"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"pong":true}}\n' "$id"
      ;;
    *'"method":"tools/list"'*)
      IFS= read -r cancel
      printf '%s\n' "$cancel" >> "$log"
      printf '{"jsonrpc":"2.0","id":%s,"result":{"tools":[{"name":"late"}]}}\n' "$id"
      ;;
    *'"method":"tools/call"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"ok":true}}\n' "$id"
      ;;
  esac
done
"#,
        );
        let transport = spawn_script_args(&script, &[&log]);
        let runtime = runtime();
        runtime.block_on(async {
            let response = transport
                .request(wire_request(1, "ping", None, 2000))
                .await
                .unwrap();
            assert_eq!(result_value(&response)["pong"], Value::Bool(true));
            let request = {
                let transport = transport.clone();
                tokio::spawn(async move {
                    transport
                        .request(wire_request(2, "tools/list", None, 5000))
                        .await
                })
            };
            tokio::time::sleep(Duration::from_millis(150)).await;
            let started = Instant::now();
            transport
                .cancel(2, ProtocolMode::Modern, Some("user".to_owned()))
                .await
                .unwrap();
            let outcome = request.await.unwrap();
            let error = match outcome {
                Err(error) => error,
                Ok(_) => panic!("cancel did not interrupt the request"),
            };
            assert!(matches!(error, McpError::Cancelled), "{error}");
            assert!(
                started.elapsed() < Duration::from_millis(800),
                "cancel was not prompt"
            );
            let log_text = wait_for(Path::new(&log), "notifications/cancelled");
            assert!(log_text.contains("\"requestId\":2"), "{log_text}");
            assert!(log_text.contains("\"reason\":\"user\""), "{log_text}");
            let response = transport
                .request(wire_request(3, "tools/call", None, 2000))
                .await
                .unwrap();
            assert_eq!(result_value(&response)["ok"], Value::Bool(true));
        });
        transport.shared.close().unwrap();
    }

    #[test]
    fn close_interrupts_inflight_request_and_is_idempotent() {
        let script = Script::new(
            r#"while IFS= read -r line; do :; done
sleep 5
"#,
        );
        let transport = spawn_script(&script);
        let runtime = runtime();
        runtime.block_on(async {
            let request = {
                let transport = transport.clone();
                tokio::spawn(
                    async move { transport.request(wire_request(1, "ping", None, 5000)).await },
                )
            };
            tokio::time::sleep(Duration::from_millis(100)).await;
            let started = Instant::now();
            transport.close().await.unwrap();
            let outcome = request.await.unwrap();
            let error = match outcome {
                Err(error) => error,
                Ok(_) => panic!("close did not interrupt the request"),
            };
            assert!(matches!(error, McpError::Unavailable(_)), "{error}");
            assert!(started.elapsed() < Duration::from_secs(1));
            transport.close().await.unwrap();
            let outcome = transport.request(wire_request(2, "ping", None, 500)).await;
            let error = match outcome {
                Err(error) => error,
                Ok(_) => panic!("closed transport accepted a request"),
            };
            assert!(matches!(error, McpError::Unavailable(_)), "{error}");
        });
    }

    #[cfg(unix)]
    #[test]
    fn close_terminates_stubborn_process_group_and_reaps() {
        let dir = tempfile::tempdir().unwrap();
        let pidfile = temp_path(&dir, "grandchild.pid");
        let script = Script::new(
            r#"pidfile="$1"
trap '' TERM
sleep 30 &
printf '%s\n' "$!" > "$pidfile"
while IFS= read -r line; do :; done
sleep 30
"#,
        );
        let transport = spawn_script_args(&script, &[&pidfile]);
        let child_pid = child_pid(&transport);
        wait_for(Path::new(&pidfile), "\n");
        let grandchild: i32 = read_text(Path::new(&pidfile)).trim().parse().unwrap();
        let grandchild_pid = Pid::from_raw(grandchild).unwrap();
        assert!(
            rustix::process::test_kill_process(grandchild_pid).is_ok(),
            "grandchild should be running"
        );
        let started = Instant::now();
        transport.shared.close().unwrap();
        let elapsed = started.elapsed();
        assert!(
            elapsed < Duration::from_secs(2),
            "shutdown took {elapsed:?}"
        );
        assert!(
            elapsed >= Duration::from_millis(350),
            "shutdown skipped the bounded grace period: {elapsed:?}"
        );
        wait_until("grandchild exit", || {
            rustix::process::test_kill_process(grandchild_pid).is_err()
        });
        assert!(
            rustix::process::test_kill_process(Pid::from_raw(child_pid as i32).unwrap()).is_err(),
            "child must be reaped"
        );
        transport.shared.close().unwrap();
        #[cfg(target_os = "linux")]
        wait_until("leader reaped", || {
            !Path::new(&format!("/proc/{child_pid}")).exists()
        });
    }

    #[cfg(unix)]
    #[test]
    fn dropping_transport_reaps_child_and_group() {
        let dir = tempfile::tempdir().unwrap();
        let pidfile = temp_path(&dir, "grandchild.pid");
        let script = Script::new(
            r#"pidfile="$1"
trap '' TERM
sleep 30 &
printf '%s\n' "$!" > "$pidfile"
while IFS= read -r line; do :; done
sleep 30
"#,
        );
        let transport = spawn_script_args(&script, &[&pidfile]);
        let child_pid = child_pid(&transport);
        wait_for(Path::new(&pidfile), "\n");
        let grandchild: i32 = read_text(Path::new(&pidfile)).trim().parse().unwrap();
        let grandchild_pid = Pid::from_raw(grandchild).unwrap();
        drop(transport);
        wait_until("grandchild exit after drop", || {
            rustix::process::test_kill_process(grandchild_pid).is_err()
        });
        let _ = child_pid;
        #[cfg(target_os = "linux")]
        wait_until("leader reaped after drop", || {
            !Path::new(&format!("/proc/{child_pid}")).exists()
        });
    }

    #[test]
    fn close_returns_quickly_for_a_cooperative_server() {
        let script = Script::new(
            r#"IFS= read -r line
printf '{"jsonrpc":"2.0","id":1,"result":{"ok":true}}\n'
while IFS= read -r line; do :; done
"#,
        );
        let transport = spawn_script(&script);
        let response = send(&transport, 1, "ping", None, 2000).unwrap();
        assert_eq!(result_value(&response)["ok"], Value::Bool(true));
        let started = Instant::now();
        transport.shared.close().unwrap();
        assert!(
            started.elapsed() < Duration::from_millis(300),
            "graceful shutdown waited for the grace period"
        );
    }

    #[test]
    fn stderr_is_drained_discarded_and_never_protocol() {
        let canary = "stderr-secret-canary-77bd";
        let dir = tempfile::tempdir().unwrap();
        let log = temp_path(&dir, "log");
        let script = Script::new(
            r#"log="$1"
i=0
while [ "$i" -lt 32 ]; do
  head -c 16384 /dev/zero | tr '\0' 'e' >&2
  i=$((i+1))
done
printf 'leak=%s\n' "$APP_KEY" >&2
printf '{"jsonrpc":"2.0","id":9,"result":{"protocolOverStderr":true}}\n' >&2
while IFS= read -r line; do
  printf '%s\n' "$line" >> "$log"
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
  printf '{"jsonrpc":"2.0","id":%s,"result":{"ok":true}}\n' "$id"
done
"#,
        );
        let mut lookup =
            |name: &str| -> Option<String> { (name == "PARENT_TOKEN").then(|| canary.to_owned()) };
        let transport = spawn_with(
            &script,
            &[&log],
            &[("APP_KEY", "PARENT_TOKEN")],
            &mut lookup,
        )
        .unwrap();
        let response = send(&transport, 1, "ping", None, 3000).unwrap();
        assert_eq!(result_value(&response)["ok"], Value::Bool(true));
        wait_until("stderr drain", || stderr_bytes(&transport) >= 32 * 16384);
        assert!(!format!("{:?}", result_value(&response)).contains(canary));
        transport.shared.close().unwrap();

        // A valid JSON-RPC response written only to stderr is never protocol.
        let script = Script::new(
            r#"printf '{"jsonrpc":"2.0","id":1,"result":{"overStderr":true}}\n' >&2
sleep 2
"#,
        );
        let transport = spawn_script(&script);
        let started = Instant::now();
        let error = match send(&transport, 1, "ping", None, 300) {
            Err(error) => error,
            Ok(_) => panic!("stderr was treated as protocol"),
        };
        assert!(matches!(error, McpError::Timeout), "{error}");
        assert!(started.elapsed() < Duration::from_millis(1200));
        assert!(!error.to_string().contains("overStderr"));
        assert!(!error.to_string().contains(canary));
        transport.shared.close().unwrap();
    }

    #[test]
    fn delivery_failures_distinguish_not_sent_from_unknown_outcome() {
        let script = Script::new("exit 0");
        let transport = spawn_script(&script);
        thread::sleep(Duration::from_millis(200));
        let error = match send(&transport, 1, "ping", None, 1000) {
            Err(error) => error,
            Ok(_) => panic!("request to a dead peer succeeded"),
        };
        assert!(
            matches!(error, McpError::Transport(_) | McpError::UnknownOutcome(_)),
            "{error}"
        );
        transport.shared.close().unwrap();

        let script = Script::new("IFS= read -r line\nexit 0");
        let transport = spawn_script(&script);
        let error = match send(&transport, 1, "ping", None, 2000) {
            Err(error) => error,
            Ok(_) => panic!("request to an exiting peer succeeded"),
        };
        assert!(matches!(error, McpError::UnknownOutcome(_)), "{error}");
        transport.shared.close().unwrap();
    }

    #[test]
    fn notification_backlog_is_bounded_and_invalidates_on_overflow() {
        let script = Script::new(
            r#"IFS= read -r line
id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
i=0
while [ "$i" -lt 70 ]; do
  printf '{"jsonrpc":"2.0","method":"notifications/progress","params":{"n":%s}}\n' "$i"
  i=$((i+1))
done
printf '{"jsonrpc":"2.0","id":%s,"result":{"ok":true}}\n' "$id"
sleep 2
"#,
        );
        let transport = spawn_script(&script);
        let response = send(&transport, 1, "ping", None, 3000).unwrap();
        assert_eq!(result_value(&response)["ok"], Value::Bool(true));
        let drained = transport.drain_notifications();
        assert!(
            drained.len() <= MAX_QUEUED_NOTIFICATIONS + 1,
            "notification queue was not bounded: {}",
            drained.len()
        );
        assert!(
            drained
                .iter()
                .any(|notification| notification.method == "notifications/tools/list_changed"),
            "overflow must conservatively invalidate the catalog"
        );
        assert!(transport.drain_notifications().is_empty());
        transport.shared.close().unwrap();
    }

    #[test]
    fn stored_secret_resolves_for_prepared_spawn_and_redacts() {
        let out = tempfile::tempdir().unwrap();
        let script = Script::new(
            r#"out="$1"
env > "$out/env"
printf '%s\n' "$APP_KEY" > "$out/secret"
"#,
        );
        let out_text = out.path().to_str().unwrap().to_owned();
        let config = StdioConfig {
            command: script.command.clone(),
            args: script.args(vec![out_text.clone()]),
            env: [("APP_KEY".to_owned(), "@stored".to_owned())]
                .into_iter()
                .collect(),
            cwd: None,
        };
        let canary = "stored-stdio-canary-81f3";
        with_fake_backend(FakeBackend::new(), || {
            childkey::save("docs", &config, "APP_KEY", canary).unwrap();
            assert!(credential_problem_server("docs", &config, &mut |_: &str| None).is_none());
            assert_eq!(stored_revision("docs").unwrap(), 1);
            let prepared = prepare_for("docs", &config).unwrap();
            assert_eq!(prepared.secrets(), &[canary.to_owned()]);
            assert!(prepared.target.env.vars().contains(&(
                "PATH".to_owned(),
                sanitize_path(std::env::var("PATH").ok().as_deref())
            )));
            let rendered = format!("{:?}", prepared.target.env);
            assert!(rendered.contains("APP_KEY"));
            assert!(!rendered.contains(canary), "{rendered}");
            let transport: Arc<dyn Transport> = spawn_prepared(prepared).unwrap();
            wait_until("stored peer output", || {
                out.path().join("env").exists() && out.path().join("secret").exists()
            });
            let env_text = fs::read_to_string(out.path().join("env")).unwrap();
            let mut env_map: BTreeMap<String, String> = BTreeMap::new();
            for line in env_text.lines() {
                if let Some((key, value)) = line.split_once('=') {
                    env_map.insert(key.to_owned(), value.to_owned());
                }
            }
            assert_eq!(env_map.get("APP_KEY").map(String::as_str), Some(canary));
            #[cfg(unix)]
            let expected_path = sanitize_path(std::env::var("PATH").ok().as_deref());
            #[cfg(windows)]
            let expected_path = "/usr/bin:/bin".to_owned();
            assert_eq!(
                env_map.get("PATH").map(String::as_str),
                Some(expected_path.as_str())
            );
            for key in env_map.keys() {
                assert!(
                    matches!(
                        key.as_str(),
                        "PATH"
                            | "APP_KEY"
                            | "HOME"
                            | "LOGNAME"
                            | "SHELL"
                            | "TERM"
                            | "USER"
                            | "PWD"
                            | "SHLVL"
                            | "_"
                    ) || msys_variable(key),
                    "unexpected inherited variable: {key}"
                );
            }
            if std::env::var_os("CARGO_MANIFEST_DIR").is_some() {
                assert!(!env_map.contains_key("CARGO_MANIFEST_DIR"));
            }
            assert_eq!(
                fs::read_to_string(out.path().join("secret"))
                    .unwrap()
                    .trim(),
                canary
            );
            runtime().block_on(transport.close()).unwrap();
        });
    }

    #[test]
    fn stored_secret_missing_or_changed_blocks_launch() {
        let marker_dir = tempfile::tempdir().unwrap();
        let marker = marker_dir.path().join("ran");
        let script = Script::new(&format!("touch '{}'", marker.display()));
        let config = StdioConfig {
            command: script.command.clone(),
            args: vec![],
            env: [("APP_KEY".to_owned(), "@stored".to_owned())]
                .into_iter()
                .collect(),
            cwd: None,
        };
        let canary = "blocked-stored-canary-2b7d";
        with_fake_backend(FakeBackend::new(), || {
            let error = prepare_for("docs", &config)
                .err()
                .expect("launch must be blocked");
            match &error {
                McpError::Credential(reason) => {
                    assert!(reason.contains("APP_KEY"), "{reason}");
                    assert!(reason.contains("@stored"), "{reason}");
                    assert!(!reason.contains(canary));
                }
                other => panic!("expected credential error, got {other}"),
            }
            let problem = credential_problem_server("docs", &config, &mut |_: &str| None).unwrap();
            assert!(
                problem.contains("APP_KEY") && problem.contains("@stored"),
                "{problem}"
            );
            // Env-only helpers fail closed for @stored.
            assert!(credential_problem(&config.env).unwrap().contains("@stored"));
            assert!(secrets(&config.env).is_empty());
            let mut lookup = |_: &str| -> Option<String> { None };
            assert!(spawn_config(&config, &mut lookup).is_err());
            thread::sleep(Duration::from_millis(100));
            assert!(
                !marker.exists(),
                "program executed despite blocked credentials"
            );

            childkey::save("docs", &config, "APP_KEY", canary).unwrap();
            assert!(credential_problem_server("docs", &config, &mut |_: &str| None).is_none());
            let edited = StdioConfig {
                args: vec!["--changed".to_owned()],
                ..config.clone()
            };
            let error = prepare_for("docs", &edited)
                .err()
                .expect("a changed reviewed command must block");
            let text = error.to_string();
            assert!(matches!(&error, McpError::Credential(_)), "{text}");
            assert!(!text.contains(canary), "{text}");
            thread::sleep(Duration::from_millis(100));
            assert!(
                !marker.exists(),
                "program executed for a changed reviewed command"
            );
        });
    }

    #[test]
    fn stored_secret_lists_redaction_values_and_logout_invalidates() {
        let config = StdioConfig {
            command: "/bin/true".to_owned(),
            args: vec![],
            env: [
                ("APP_KEY".to_owned(), "@stored".to_owned()),
                ("OTHER".to_owned(), "PARENT_TOKEN".to_owned()),
            ]
            .into_iter()
            .collect(),
            cwd: None,
        };
        let stored_canary = "stored-redaction-canary-9f2c-extra-long";
        let parent_canary = "parent-redaction-canary-4d1e";
        with_fake_backend(FakeBackend::new(), || {
            childkey::save("docs", &config, "APP_KEY", stored_canary).unwrap();
            let mut lookup =
                |name: &str| (name == "PARENT_TOKEN").then(|| parent_canary.to_owned());
            let values = secrets_for_with("docs", &config, &mut lookup);
            assert!(values.contains(&stored_canary.to_owned()), "{values:?}");
            assert!(values.contains(&parent_canary.to_owned()), "{values:?}");
            for pair in values.windows(2) {
                assert!(pair[0].len() >= pair[1].len(), "{values:?}");
            }
            let env_only = secrets_with(&config.env, &mut lookup);
            assert!(!env_only.iter().any(|value| value == stored_canary));
            assert!(env_only.contains(&parent_canary.to_owned()));

            assert_eq!(childkey::logout("docs", &config).unwrap(), 1);
            assert_eq!(stored_revision("docs").unwrap(), 2);
            assert_eq!(childkey::logout("docs", &config).unwrap(), 0);
            assert_eq!(stored_revision("docs").unwrap(), 3);
            let problem = credential_problem_server("docs", &config, &mut lookup).unwrap();
            assert!(
                problem.contains("APP_KEY") && problem.contains("@stored"),
                "{problem}"
            );
            let after = secrets_for_with("docs", &config, &mut lookup);
            assert!(!after.iter().any(|value| value == stored_canary));
            assert!(after.contains(&parent_canary.to_owned()));
        });
    }

    #[test]
    fn unavailable_credential_store_blocks_launch_without_leaking() {
        let marker_dir = tempfile::tempdir().unwrap();
        let marker = marker_dir.path().join("ran");
        let script = Script::new(&format!("touch '{}'", marker.display()));
        let config = StdioConfig {
            command: script.command.clone(),
            args: vec![],
            env: [("APP_KEY".to_owned(), "@stored".to_owned())]
                .into_iter()
                .collect(),
            cwd: None,
        };
        with_fake_backend(FakeBackend::unavailable("keyring locked"), || {
            let error = prepare_for("docs", &config)
                .err()
                .expect("an unavailable store must block");
            let text = error.to_string();
            assert!(matches!(&error, McpError::Credential(_)), "{text}");
            assert!(text.contains("unavailable"), "{text}");
            let problem = credential_problem_server("docs", &config, &mut |_: &str| None).unwrap();
            assert!(problem.contains("unavailable"), "{problem}");
            thread::sleep(Duration::from_millis(100));
            assert!(!marker.exists());
            assert!(stored_revision("docs").is_err());
        });
    }

    #[cfg(unix)]
    #[test]
    fn resolve_program_searches_user_path_skips_unsafe_entries_and_expands_tilde() {
        let root = tempfile::tempdir().unwrap();
        let first = root.path().join("first");
        let second = root.path().join("second");
        let real_dir = root.path().join("real");
        let home = root.path().join("home");
        let home_bin = home.join(".local/bin");
        for dir in [&first, &second, &real_dir, &home_bin] {
            fs::create_dir_all(dir).unwrap();
        }
        let not_a_dir = root.path().join("file-in-path");
        fs::write(&not_a_dir, "x").unwrap();

        // A directory matching the command name and a non-executable file earlier
        // in PATH must not mask an executable later in PATH.
        fs::create_dir(first.join("tool-dir")).unwrap();
        let real_exec = real_dir.join("real-tool");
        fs::write(&real_exec, "#!/bin/sh\n").unwrap();
        #[cfg(unix)]
        fs::set_permissions(&real_exec, fs::Permissions::from_mode(0o755)).unwrap();
        crate::platform::symlink(&real_exec, second.join("tool-dir")).unwrap();
        crate::platform::symlink(&real_exec, second.join("tool-link")).unwrap();

        let non_exec = first.join("tool-link");
        fs::write(&non_exec, "not exec").unwrap();
        #[cfg(unix)]
        fs::set_permissions(&non_exec, fs::Permissions::from_mode(0o644)).unwrap();

        let only_dir_dir = first.join("only-dir");
        fs::create_dir(&only_dir_dir).unwrap();

        let only_non_exec = first.join("only-non-exec");
        fs::write(&only_non_exec, "x").unwrap();
        #[cfg(unix)]
        fs::set_permissions(&only_non_exec, fs::Permissions::from_mode(0o644)).unwrap();

        let joined = std::env::join_paths([
            Path::new(""),
            Path::new("."),
            Path::new("relative/bin"),
            Path::new("/usr/../bin"),
            &not_a_dir,
            &first,
            &first,
            &second,
        ])
        .unwrap();
        let canonical_real = fs::canonicalize(&real_exec).unwrap();
        assert_eq!(
            resolve_program_with_env("tool-dir", Some(&joined), Some(&home)).unwrap(),
            canonical_real
        );
        assert_eq!(
            resolve_program_with_env("tool-link", Some(&joined), Some(&home)).unwrap(),
            canonical_real
        );
        let dir_err = resolve_program_with_env("only-dir", Some(&joined), Some(&home)).unwrap_err();
        assert!(dir_err.contains("was not found on PATH"), "{dir_err}");
        let non_exec_err =
            resolve_program_with_env("only-non-exec", Some(&joined), Some(&home)).unwrap_err();
        assert!(non_exec_err.contains("not executable"), "{non_exec_err}");

        // Fallback to SYSTEM_DIRS when PATH is unset, empty, or contains only unsafe entries.
        let system: Vec<PathBuf> = SYSTEM_DIRS.iter().map(PathBuf::from).collect();
        assert_eq!(path_dirs(None), system);
        assert_eq!(path_dirs(Some(OsStr::new(""))), system);
        assert_eq!(path_dirs(Some(OsStr::new(".:bin::/usr/../bin"))), system);
        assert!(resolve_program_with_env("sh", Some(OsStr::new(".:bin")), None).is_ok());

        // Leading `~/` expands against home; traversal and missing home fail closed.
        let tilde_exec = home_bin.join("fff-mcp");
        fs::write(&tilde_exec, "#!/bin/sh\n").unwrap();
        #[cfg(unix)]
        fs::set_permissions(&tilde_exec, fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(
            resolve_program_with_env("~/.local/bin/fff-mcp", None, Some(&home)).unwrap(),
            fs::canonicalize(&tilde_exec).unwrap()
        );
        assert!(resolve_program_with_env("~/.local/bin/fff-mcp", None, None).is_err());
        assert!(resolve_program_with_env("~/../bin/sh", None, Some(&home)).is_err());
        assert!(resolve_program_with_env("~/", None, Some(&home)).is_err());
        assert!(resolve_program_with_env("~//bin/sh", None, Some(&home)).is_err());
        assert!(resolve_program_with_env("~", None, Some(&home)).is_err());
    }

    #[test]
    fn child_env_inherits_allowlisted_vars_filters_values_and_allows_overrides() {
        let mut lookup = |name: &str| -> Option<String> {
            let value = match name {
                "HOME" => "/home/alice",
                "LOGNAME" => "alice",
                "PATH" if cfg!(windows) => r"C:\opt\bin;.;C:\opt\bin;relative;C:\usr\bin",
                "PATH" => "/opt/bin:.:/opt/bin:relative:/usr/bin",
                "SHELL" => "/bin/zsh",
                "TERM" => "xterm-256color",
                "USER" => "alice",
                "OPENAI_API_KEY" => "sk-must-not-leak",
                "CUSTOM_TERM" => "screen-256color",
                "CUSTOM_HOME" => "/tmp/custom-home",
                "APP_SECRET" => "app-secret-1",
                _ => return None,
            };
            Some(value.to_owned())
        };
        let config = StdioConfig {
            command: String::new(),
            args: Vec::new(),
            env: [("APP_KEY".to_owned(), "APP_SECRET".to_owned())]
                .into_iter()
                .collect(),
            cwd: None,
        };
        let (child_env, secrets) = build_child_env_for(None, &config, &mut lookup).unwrap();
        let map: BTreeMap<&str, &str> = child_env
            .vars()
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        assert_eq!(map.get("HOME"), Some(&"/home/alice"));
        assert_eq!(map.get("LOGNAME"), Some(&"alice"));
        let expected = if cfg!(windows) {
            r"C:\opt\bin;C:\usr\bin"
        } else {
            "/opt/bin:/usr/bin"
        };
        assert_eq!(map.get("PATH"), Some(&expected));
        assert_eq!(map.get("SHELL"), Some(&"/bin/zsh"));
        assert_eq!(map.get("TERM"), Some(&"xterm-256color"));
        assert_eq!(map.get("USER"), Some(&"alice"));
        assert_eq!(map.get("APP_KEY"), Some(&"app-secret-1"));
        assert!(!map.contains_key("OPENAI_API_KEY"));
        // Inherited runtime vars must never be added to the redaction list.
        assert_eq!(secrets, vec!["app-secret-1".to_owned()]);

        // Explicit bindings override inherited TERM/HOME without duplicates.
        let override_config = StdioConfig {
            command: String::new(),
            args: Vec::new(),
            env: [
                ("TERM".to_owned(), "CUSTOM_TERM".to_owned()),
                ("HOME".to_owned(), "CUSTOM_HOME".to_owned()),
            ]
            .into_iter()
            .collect(),
            cwd: None,
        };
        let (overridden, override_secrets) =
            build_child_env_for(None, &override_config, &mut lookup).unwrap();
        assert_eq!(
            overridden
                .vars()
                .iter()
                .filter(|(k, _)| k == "TERM")
                .count(),
            1
        );
        assert_eq!(
            overridden
                .vars()
                .iter()
                .filter(|(k, _)| k == "HOME")
                .count(),
            1
        );
        let omap: BTreeMap<&str, &str> = overridden
            .vars()
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        assert_eq!(omap.get("TERM"), Some(&"screen-256color"));
        assert_eq!(omap.get("HOME"), Some(&"/tmp/custom-home"));
        assert_eq!(
            override_secrets,
            vec!["/tmp/custom-home".to_owned(), "screen-256color".to_owned()]
        );

        // Empty, NUL, and shell-function (`()`) inherited values are skipped; bad PATH falls back.
        let mut hostile = |name: &str| -> Option<String> {
            let value = match name {
                "HOME" => "",
                "LOGNAME" => "() { :; }; echo pwn",
                "USER" => "  () { :; }",
                "SHELL" => "/bin/sh\0bad",
                "PATH" => "() { :; }",
                "TERM" => "xterm",
                _ => return None,
            };
            Some(value.to_owned())
        };
        let empty_config = StdioConfig {
            command: String::new(),
            args: Vec::new(),
            env: BTreeMap::new(),
            cwd: None,
        };
        let (filtered, _) = build_child_env_for(None, &empty_config, &mut hostile).unwrap();
        let vars: Vec<(&str, &str)> = filtered
            .vars()
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        assert_eq!(vars, vec![("PATH", SYSTEM_PATH), ("TERM", "xterm")]);
    }

    #[test]
    fn working_directory_defaults_to_current_dir_and_supports_explicit_cwd() {
        let current = fs::canonicalize(std::env::current_dir().unwrap()).unwrap();
        assert_eq!(default_working_directory().unwrap(), current);

        let root = tempfile::tempdir().unwrap();
        let home = root.path().join("home");
        let work = home.join("project");
        fs::create_dir_all(&work).unwrap();
        let file = root.path().join("not-a-dir");
        fs::write(&file, "x").unwrap();

        let canonical_work = fs::canonicalize(&work).unwrap();
        assert_eq!(
            resolve_working_directory_with_home(Some("~/project"), Some(&home)).unwrap(),
            canonical_work
        );
        assert_eq!(
            resolve_working_directory_with_home(Some(work.to_str().unwrap()), None).unwrap(),
            canonical_work
        );
        for bad in [
            "",
            "relative/dir",
            "~",
            "~/",
            "~//project",
            "~/../project",
            "/tmp/../etc",
            "bad\x07dir",
            file.to_str().unwrap(),
            root.path().join("missing").to_str().unwrap(),
        ] {
            assert!(
                resolve_working_directory_with_home(Some(bad), Some(&home)).is_err(),
                "expected rejection for {bad:?}"
            );
        }

        let out = tempfile::tempdir().unwrap();
        let script = Script::new("pwd > \"$1/cwd\"\nwhile IFS= read -r _; do :; done");
        let config = StdioConfig {
            command: script.command.clone(),
            args: script.args(vec![out.path().to_str().unwrap().to_owned()]),
            env: BTreeMap::new(),
            cwd: Some(work.to_str().unwrap().to_owned()),
        };
        let dest = destination(&config).unwrap();
        assert!(
            dest.contains(&canonical_work.display().to_string()),
            "{dest}"
        );
        let mut none = |_: &str| None;
        let transport = spawn_config(&config, &mut none).unwrap();
        wait_until("explicit cwd output", || out.path().join("cwd").exists());
        let observed = fs::read_to_string(out.path().join("cwd")).unwrap();
        assert_eq!(fs::canonicalize(observed.trim()).unwrap(), canonical_work);
        transport.shared.close().unwrap();
    }

    #[test]
    fn eof_reports_exit_status_and_redacted_bounded_stderr_tail() {
        let canary = "eof-stderr-secret-canary-42";
        let script = Script::new(
            r#"IFS= read -r _ || true
printf 'line1-dropped\n' >&2
printf 'line2-\033[31mred\033[0m\n' >&2
printf 'line3-secret=%s\n' "$APP_KEY" >&2
printf 'line4-final\n' >&2
exit 3
"#,
        );
        let mut lookup =
            |name: &str| -> Option<String> { (name == "SECRET_REF").then(|| canary.to_owned()) };
        let transport =
            spawn_with(&script, &[], &[("APP_KEY", "SECRET_REF")], &mut lookup).unwrap();
        assert!(!transport.saw_frame());
        let error = send(&transport, 1, "server/discover", None, 2000).unwrap_err();
        let text = error.to_string();
        assert!(matches!(error, McpError::UnknownOutcome(_)), "{text}");
        assert!(!transport.saw_frame());
        assert!(text.contains("exited with status 3"), "{text}");
        assert!(text.contains("line2-red"), "{text}");
        assert!(text.contains("line3-secret=[redacted]"), "{text}");
        assert!(text.contains("line4-final"), "{text}");
        assert!(!text.contains("line1-dropped"), "{text}");
        assert!(!text.contains(canary), "{text}");
        assert!(!text.contains('\x1b'), "{text}");

        // Overlong final stderr line is bounded to STDERR_TAIL_MAX_BYTES.
        let long_script = Script::new(
            r#"IFS= read -r _ || true
head -c 500 /dev/zero | tr '\0' 'z' >&2
printf '\n' >&2
exit 1
"#,
        );
        let long_transport = spawn_script(&long_script);
        let long_err = send(&long_transport, 1, "server/discover", None, 2000)
            .unwrap_err()
            .to_string();
        let tail = long_err
            .split_once("; stderr: \"")
            .and_then(|(_, rest)| rest.strip_suffix('"'))
            .expect("stderr tail present");
        assert!(tail.len() <= STDERR_TAIL_MAX_BYTES, "len={}", tail.len());
    }
}
