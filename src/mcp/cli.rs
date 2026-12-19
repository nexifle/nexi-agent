//! `nexi mcp` command surface (contract C1).
//!
//! Arguments are read as [`OsString`] and never shell-split or expanded:
//! everything after `--` stays literal argv, including empty strings and
//! option-looking tokens. Invalid UTF-8 is rejected without echoing it.
//! All validation and persistence goes through [`crate::mcp::store`], so the
//! CLI and the composer wizard share one store and one validation policy.

use crate::mcp::manager::ProbeExclusion;
use crate::mcp::store::{
    self, Auth, Error as StoreError, Http, Server, Snapshot, Stdio, Store, Transport,
};
use rustix::termios::{self, LocalModes, OptionalActions, SpecialCodeIndex, Termios};
use std::ffi::{OsStr, OsString};
use std::fs::OpenOptions;
use std::io::{IsTerminal, Read, Write};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

pub(crate) const USAGE: &str = "\
Manage MCP (Model Context Protocol) tool servers.

Usage:
  nexi mcp list
  nexi mcp show NAME
  nexi mcp add NAME [--disabled] [--env CHILD=SOURCE]... -- PROGRAM [ARG...]
  nexi mcp add NAME [--disabled] --url URL AUTH
  nexi mcp auth NAME AUTH
  nexi mcp login NAME [--token-stdin] [--child CHILD]
  nexi mcp logout NAME
  nexi mcp enable NAME
  nexi mcp disable NAME
  nexi mcp remove NAME
  nexi mcp test NAME
  nexi mcp --help

AUTH is one of:
  --bearer-env SOURCE
  --stored
  --oauth [--client-id ID]
  --none                (auth only; the default for add)

Configuration: $XDG_CONFIG_HOME/nexi-agent/mcp.toml
(default: ~/.config/nexi-agent/mcp.toml).

Commands:
  list            List configured servers (never starts a server)
  show NAME       Show one server's safe configuration summary
  add NAME ...    Add a server; requires exactly one of -- PROGRAM [ARG...] or --url URL
  auth NAME ...   Set HTTP authentication to --bearer-env, --stored, --oauth or --none
  login NAME      Store a credential: prompts without echo on a terminal (or reads
                  one line with --token-stdin); OAuth prints the browser URL and
                  waits for the callback until cancelled
  logout NAME     Remove stored credentials for a server (the entry stays configured)
  enable NAME     Enable a server (repeating is a no-op)
  disable NAME    Disable a server (repeating is a no-op)
  remove NAME     Remove a server entry and its stored credentials
  test NAME       Probe discovery only; prints the sanitized target first

Options:
  --env CHILD=SOURCE   Bind child variable to a parent variable or @stored
                       (stdio, repeatable; @stored is filled by login)
  --url URL            Streamable HTTP endpoint
  --bearer-env SOURCE  Parent variable holding the bearer token (http only)
  --stored             Store a bearer token in the OS credential store (http)
  --oauth              Sign in with OAuth (http only)
  --client-id ID       OAuth client id; omit for dynamic registration
  --none               Anonymous HTTP access (auth only)
  --disabled           Add the server disabled
  --token-stdin        Read a stored secret as one line from standard input
  --child CHILD        Stdio child variable to store (needed with several @stored bindings)
  --                    End option parsing; everything after is literal argv

Exit status: 0 success, 2 usage error, 1 other failure.
";

const MAX_ECHO_CHARS: usize = 48;

/// Maximum exclusion lines `nexi mcp test` prints before summarizing the rest.
const MAX_EXCLUSION_LINES: usize = 8;

/// CLI failure with its process exit code classification.
#[derive(Debug)]
enum CliError {
    /// Malformed command line or invalid CLI-supplied value: exit 2.
    Usage(String),
    /// Everything else: exit 1.
    Failure(String),
}

impl CliError {
    fn exit_code(&self) -> i32 {
        match self {
            Self::Usage(_) => 2,
            Self::Failure(_) => 1,
        }
    }

    fn message(&self) -> &str {
        match self {
            Self::Usage(message) | Self::Failure(message) => message,
        }
    }
}

fn usage(message: impl Into<String>) -> CliError {
    CliError::Usage(message.into())
}

fn failure(message: impl Into<String>) -> CliError {
    CliError::Failure(message.into())
}

/// Parsed `nexi mcp` invocation. Values are already validated by the store's
/// field validators, so a parse error is always a usage error (exit 2).
#[derive(Debug)]
enum Parsed {
    Help,
    List,
    Show(String),
    Add(AddArgs),
    Auth(AuthArgs),
    Login(LoginArgs),
    Logout(String),
    Enable(String),
    Disable(String),
    Remove(String),
    Test(String),
}

#[derive(Debug)]
struct AddArgs {
    name: String,
    server: Server,
}

#[derive(Debug)]
struct AuthArgs {
    name: String,
    auth: Auth,
}

#[derive(Debug)]
struct LoginArgs {
    name: String,
    token_stdin: bool,
    child: Option<String>,
}

fn utf8<'a>(arg: &'a OsStr, what: &str) -> Result<&'a str, CliError> {
    arg.to_str()
        .ok_or_else(|| usage(format!("{what} is not valid UTF-8")))
}

/// Echo only printable, bounded text so diagnostics never carry terminal
/// escape sequences from user input.
fn display(raw: &str) -> String {
    let mut out = String::new();
    for (index, ch) in raw.chars().enumerate() {
        if index == MAX_ECHO_CHARS {
            out.push_str("...");
            break;
        }
        if ch.is_control() {
            out.push('?');
        } else {
            out.push(ch);
        }
    }
    out
}

fn store_error(error: StoreError) -> CliError {
    if error.is_usage() {
        CliError::Usage(error.to_string())
    } else {
        CliError::Failure(error.to_string())
    }
}

fn validate_name(raw: &str) -> Result<String, CliError> {
    store::validate_name(raw).map_err(store_error)?;
    Ok(raw.to_owned())
}

fn repeated(option: &str) -> CliError {
    usage(format!("option {option} may be given only once"))
}

fn next_value(args: &[OsString], index: &mut usize, option: &str) -> Result<String, CliError> {
    let Some(value) = args.get(*index + 1) else {
        return Err(usage(format!("option {option} requires a value")));
    };
    *index += 1;
    Ok(utf8(value, &format!("value of {option}"))?.to_owned())
}

fn option_value<'a>(token: &'a str, option: &str) -> Option<&'a str> {
    token
        .strip_prefix(option)
        .and_then(|rest| rest.strip_prefix('='))
}

fn single_name(args: &[OsString], verb: &str) -> Result<String, CliError> {
    match args {
        [] => Err(usage(format!("{verb} requires a server name"))),
        [raw] => validate_name(utf8(raw, "server name")?),
        _ => Err(usage(format!("{verb} accepts exactly one server name"))),
    }
}

fn parse_env_mapping(raw: &str) -> Result<(String, String), CliError> {
    let Some((child, source)) = raw.split_once('=') else {
        return Err(usage("--env expects CHILD=SOURCE"));
    };
    // Source validation (parent variable name or the `@stored` marker) is
    // shared with the store so the CLI and wizard accept the same bindings.
    Ok((child.to_owned(), source.to_owned()))
}

fn parse_add(args: &[OsString]) -> Result<Parsed, CliError> {
    let Some((name_arg, rest)) = args.split_first() else {
        return Err(usage("add requires a server name"));
    };
    let name = validate_name(utf8(name_arg, "server name")?)?;
    let mut disabled = false;
    let mut url: Option<String> = None;
    let mut bearer_arg: Option<String> = None;
    let mut stored = false;
    let mut oauth = false;
    let mut client_id: Option<String> = None;
    let mut mappings: Vec<String> = Vec::new();
    let mut program_args: Option<Vec<String>> = None;
    let mut index = 0;
    while index < rest.len() {
        let token = utf8(&rest[index], "argument")?;
        if token == "--" {
            let mut program = Vec::new();
            for arg in &rest[index + 1..] {
                program.push(utf8(arg, "program argument")?.to_owned());
            }
            program_args = Some(program);
            break;
        }
        if token == "--disabled" {
            disabled = true;
        } else if token == "--url" {
            if url.is_some() {
                return Err(repeated("--url"));
            }
            url = Some(next_value(rest, &mut index, "--url")?);
        } else if let Some(value) = option_value(token, "--url") {
            if url.is_some() {
                return Err(repeated("--url"));
            }
            url = Some(value.to_owned());
        } else if token == "--bearer-env" {
            if bearer_arg.is_some() {
                return Err(repeated("--bearer-env"));
            }
            bearer_arg = Some(next_value(rest, &mut index, "--bearer-env")?);
        } else if let Some(value) = option_value(token, "--bearer-env") {
            if bearer_arg.is_some() {
                return Err(repeated("--bearer-env"));
            }
            bearer_arg = Some(value.to_owned());
        } else if token == "--stored" {
            if stored {
                return Err(repeated("--stored"));
            }
            stored = true;
        } else if token == "--oauth" {
            if oauth {
                return Err(repeated("--oauth"));
            }
            oauth = true;
        } else if token == "--client-id" {
            if client_id.is_some() {
                return Err(repeated("--client-id"));
            }
            client_id = Some(next_value(rest, &mut index, "--client-id")?);
        } else if let Some(value) = option_value(token, "--client-id") {
            if client_id.is_some() {
                return Err(repeated("--client-id"));
            }
            client_id = Some(value.to_owned());
        } else if token == "--env" {
            mappings.push(next_value(rest, &mut index, "--env")?);
        } else if let Some(value) = option_value(token, "--env") {
            mappings.push(value.to_owned());
        } else if token.starts_with('-') {
            return Err(usage(format!("unknown option: {}", display(token))));
        } else {
            return Err(usage(format!(
                "unexpected argument before --: {}",
                display(token)
            )));
        }
        index += 1;
    }
    let pairs = mappings
        .iter()
        .map(|raw| parse_env_mapping(raw))
        .collect::<Result<Vec<_>, _>>()?;
    let bindings = store::validate_env_bindings(pairs).map_err(store_error)?;
    let server = match (url, program_args) {
        (Some(_), Some(_)) => {
            return Err(usage(
                "add accepts either --url URL or -- PROGRAM [ARG...], not both",
            ));
        }
        (None, None) => {
            return Err(usage(
                "add requires one transport: --url URL or -- PROGRAM [ARG...]",
            ));
        }
        (Some(url), None) => {
            if !bindings.is_empty() {
                return Err(usage("--env applies only to stdio servers"));
            }
            let auth = selected_http_auth(bearer_arg, stored, oauth, client_id)?;
            let http = Http::new(url, auth).map_err(store_error)?;
            Server::with_enabled(Transport::Http(http), !disabled)
        }
        (None, Some(mut program)) => {
            if bearer_arg.is_some() {
                return Err(usage("--bearer-env applies only to HTTP servers"));
            }
            if stored || oauth {
                return Err(usage("--stored and --oauth apply only to HTTP servers"));
            }
            if client_id.is_some() {
                return Err(usage("--client-id applies only to HTTP servers"));
            }
            if program.is_empty() {
                return Err(usage("add requires a PROGRAM after --"));
            }
            let command = program.remove(0);
            if command.is_empty() {
                return Err(usage("the PROGRAM after -- must not be empty"));
            }
            Server::with_enabled(
                Transport::Stdio(Stdio {
                    command,
                    args: program,
                    env: bindings,
                }),
                !disabled,
            )
        }
    };
    Ok(Parsed::Add(AddArgs { name, server }))
}

/// Resolve one HTTP authentication mode from the parsed CLI flags.
fn selected_http_auth(
    bearer: Option<String>,
    stored: bool,
    oauth: bool,
    client_id: Option<String>,
) -> Result<Auth, CliError> {
    let modes = usize::from(bearer.is_some()) + usize::from(stored) + usize::from(oauth);
    if modes > 1 {
        return Err(usage(
            "auth accepts only one of --bearer-env, --stored or --oauth",
        ));
    }
    if client_id.is_some() && !oauth {
        return Err(usage("--client-id applies only to --oauth"));
    }
    match (bearer, stored, oauth) {
        (Some(source), false, false) => Auth::new_bearer_env(&source).map_err(store_error),
        (None, true, false) => Ok(Auth::new_stored()),
        (None, false, true) => Auth::new_oauth(client_id.as_deref()).map_err(store_error),
        _ => Ok(Auth::None),
    }
}

fn parse_auth(args: &[OsString]) -> Result<Parsed, CliError> {
    let mut name: Option<String> = None;
    let mut bearer: Option<String> = None;
    let mut stored = false;
    let mut oauth = false;
    let mut client_id: Option<String> = None;
    let mut none = false;
    let mut index = 0;
    while index < args.len() {
        let token = utf8(&args[index], "argument")?;
        if token == "--bearer-env" {
            if bearer.is_some() {
                return Err(repeated("--bearer-env"));
            }
            bearer = Some(next_value(args, &mut index, "--bearer-env")?);
        } else if let Some(value) = option_value(token, "--bearer-env") {
            if bearer.is_some() {
                return Err(repeated("--bearer-env"));
            }
            bearer = Some(value.to_owned());
        } else if token == "--stored" {
            if stored {
                return Err(repeated("--stored"));
            }
            stored = true;
        } else if token == "--oauth" {
            if oauth {
                return Err(repeated("--oauth"));
            }
            oauth = true;
        } else if token == "--client-id" {
            if client_id.is_some() {
                return Err(repeated("--client-id"));
            }
            client_id = Some(next_value(args, &mut index, "--client-id")?);
        } else if let Some(value) = option_value(token, "--client-id") {
            if client_id.is_some() {
                return Err(repeated("--client-id"));
            }
            client_id = Some(value.to_owned());
        } else if token == "--none" {
            none = true;
        } else if token.starts_with('-') {
            return Err(usage(format!("unknown option: {}", display(token))));
        } else if name.is_some() {
            return Err(usage("auth accepts exactly one server name"));
        } else {
            name = Some(validate_name(token)?);
        }
        index += 1;
    }
    let Some(name) = name else {
        return Err(usage("auth requires a server name"));
    };
    let selected = usize::from(bearer.is_some())
        + usize::from(stored)
        + usize::from(oauth)
        + usize::from(none);
    if selected > 1 {
        return Err(usage(
            "auth accepts only one of --bearer-env, --stored, --oauth or --none",
        ));
    }
    if client_id.is_some() && !oauth {
        return Err(usage("--client-id applies only to --oauth"));
    }
    let auth = match (bearer, stored, oauth, none) {
        (None, false, false, false) => {
            return Err(usage(
                "auth requires --bearer-env SOURCE, --stored, --oauth or --none",
            ));
        }
        (Some(source), false, false, false) => {
            Auth::new_bearer_env(&source).map_err(store_error)?
        }
        (None, true, false, false) => Auth::new_stored(),
        (None, false, true, false) => Auth::new_oauth(client_id.as_deref()).map_err(store_error)?,
        (None, false, false, true) => Auth::None,
        _ => {
            return Err(usage(
                "auth accepts only one of --bearer-env, --stored, --oauth or --none",
            ));
        }
    };
    Ok(Parsed::Auth(AuthArgs { name, auth }))
}

fn parse_login(args: &[OsString]) -> Result<Parsed, CliError> {
    let mut name: Option<String> = None;
    let mut token_stdin = false;
    let mut child: Option<String> = None;
    let mut index = 0;
    while index < args.len() {
        let token = utf8(&args[index], "argument")?;
        if token == "--token-stdin" {
            if token_stdin {
                return Err(repeated("--token-stdin"));
            }
            token_stdin = true;
        } else if token == "--child" {
            if child.is_some() {
                return Err(repeated("--child"));
            }
            let value = next_value(args, &mut index, "--child")?;
            store::validate_env_name(&value).map_err(store_error)?;
            child = Some(value);
        } else if let Some(value) = option_value(token, "--child") {
            if child.is_some() {
                return Err(repeated("--child"));
            }
            store::validate_env_name(value).map_err(store_error)?;
            child = Some(value.to_owned());
        } else if token.starts_with('-') {
            return Err(usage(format!("unknown option: {}", display(token))));
        } else if name.is_some() {
            return Err(usage("login accepts exactly one server name"));
        } else {
            name = Some(validate_name(token)?);
        }
        index += 1;
    }
    let Some(name) = name else {
        return Err(usage("login requires a server name"));
    };
    Ok(Parsed::Login(LoginArgs {
        name,
        token_stdin,
        child,
    }))
}

fn parse(args: &[OsString]) -> Result<Parsed, CliError> {
    let Some((command, rest)) = args.split_first() else {
        return Err(usage("missing command; see nexi mcp --help"));
    };
    let command = utf8(command, "command")?;
    match command {
        "--help" | "-h" => match rest {
            [] => Ok(Parsed::Help),
            _ => Err(usage("--help takes no arguments")),
        },
        "list" => match rest {
            [] => Ok(Parsed::List),
            _ => Err(usage("list takes no arguments")),
        },
        "show" => Ok(Parsed::Show(single_name(rest, "show")?)),
        "add" => parse_add(rest),
        "auth" => parse_auth(rest),
        "login" => parse_login(rest),
        "logout" => Ok(Parsed::Logout(single_name(rest, "logout")?)),
        "enable" => Ok(Parsed::Enable(single_name(rest, "enable")?)),
        "disable" => Ok(Parsed::Disable(single_name(rest, "disable")?)),
        "remove" => Ok(Parsed::Remove(single_name(rest, "remove")?)),
        "test" => Ok(Parsed::Test(single_name(rest, "test")?)),
        other => Err(usage(format!("unknown command: {}", display(other)))),
    }
}

/// Process environment seen by the CLI. Injected in tests so paths and
/// credential references never depend on the machine running the tests.
pub(crate) trait Environment {
    fn xdg_config_home(&self) -> Option<OsString>;
    fn home(&self) -> Option<PathBuf>;
    fn var(&self, name: &str) -> Option<OsString>;
}

struct ProcessEnv;

impl Environment for ProcessEnv {
    fn xdg_config_home(&self) -> Option<OsString> {
        std::env::var_os("XDG_CONFIG_HOME")
    }

    fn home(&self) -> Option<PathBuf> {
        std::env::home_dir()
    }

    fn var(&self, name: &str) -> Option<OsString> {
        std::env::var_os(name)
    }
}

/// Summary of a successful discovery probe.
pub(crate) struct Discovery {
    pub(crate) tools: usize,
    /// Tools the probe excluded, with the safe reason shown on stderr.
    pub(crate) exclusions: Vec<crate::mcp::manager::ProbeExclusion>,
}

/// Discovery transport seam. The live implementation lives in the protocol
/// module; tests inject a scripted one.
pub(crate) trait Prober {
    /// Sanitized target shown before probing starts.
    fn target(&self, name: &str, server: &Server) -> Result<String, String>;
    /// Discovery only (never `tools/call`); explicit intent for this probe.
    fn discover(&self, name: &str, server: &Server) -> Result<Discovery, String>;
}

fn auth_label(server: &Server) -> String {
    match server.auth_kind() {
        "bearer_env" => match server.http().and_then(|http| http.auth.source()) {
            Some(source) => format!("bearer_env:{source}"),
            None => "bearer_env".to_owned(),
        },
        kind => kind.to_owned(),
    }
}

/// Whether this entry's health comes from the OS credential store rather than
/// the process environment alone.
fn uses_stored_credentials(server: &Server) -> bool {
    matches!(
        server.http().map(|http| &http.auth),
        Some(Auth::Stored | Auth::OAuth { .. })
    )
}

/// Safe health label shared by `list` and `show`. Disabled entries keep the
/// disabled label; stored/oauth entries ask the shared auth status (one vault
/// read per entry, never a secret value).
fn entry_label(name: &str, server: &Server, env: &dyn Environment) -> String {
    if !server.enabled {
        return "disabled".to_owned();
    }
    if uses_stored_credentials(server) {
        return crate::mcp::auth::status(name, server).label().to_owned();
    }
    let health = store::health(server, &|key| env.var(key));
    if health.reason().is_some() {
        return health.label().to_owned();
    }
    if let Some(stdio) = server.stdio()
        && let Some((label, _)) = stored_child_block(name, stdio)
    {
        return label;
    }
    health.label().to_owned()
}

/// First stored stdio child that blocks the entry, as (label, reason).
fn stored_child_block(name: &str, stdio: &Stdio) -> Option<(String, String)> {
    for child in crate::mcp::childkey::stored_children(&stdio.env) {
        match crate::mcp::childkey::status(name, stdio, &child) {
            crate::mcp::childkey::StoredStatus::Present => {}
            crate::mcp::childkey::StoredStatus::Missing => {
                return Some((
                    "missing credential".to_owned(),
                    format!("missing credential ({child})"),
                ));
            }
            crate::mcp::childkey::StoredStatus::Invalid => {
                return Some((
                    "invalid credential".to_owned(),
                    format!("invalid credential ({child})"),
                ));
            }
            crate::mcp::childkey::StoredStatus::Unavailable => {
                return Some((
                    "credential store unavailable".to_owned(),
                    "credential store unavailable".to_owned(),
                ));
            }
        }
    }
    None
}

/// Safe health reason used to gate `test`; `None` when the entry is eligible.
fn entry_reason(name: &str, server: &Server, env: &dyn Environment) -> Option<String> {
    if !server.enabled {
        return None;
    }
    if uses_stored_credentials(server) {
        return crate::mcp::auth::status(name, server).reason();
    }
    let health = store::health(server, &|key| env.var(key));
    if let Some(reason) = health.reason() {
        return Some(reason);
    }
    if let Some(stdio) = server.stdio() {
        return stored_child_block(name, stdio).map(|(_, reason)| reason);
    }
    None
}

fn allow_tools_label(server: &Server) -> String {
    match &server.allow_tools {
        None => "all".to_owned(),
        Some(tools) if tools.is_empty() => "none".to_owned(),
        Some(tools) => tools.join(", "),
    }
}
fn io_failure(error: std::io::Error) -> CliError {
    failure(format!("could not write output: {error}"))
}

fn config_path(env: &dyn Environment) -> Result<PathBuf, CliError> {
    let home = env
        .home()
        .ok_or_else(|| failure("could not determine the home directory"))?;
    Ok(store::resolve_path(env.xdg_config_home().as_deref(), &home))
}

fn open_store(env: &dyn Environment) -> Result<Store, CliError> {
    Ok(Store::new(config_path(env)?))
}

fn write_list(
    snapshot: &Snapshot,
    env: &dyn Environment,
    out: &mut dyn Write,
) -> Result<(), CliError> {
    let rows: Vec<[String; 5]> = snapshot
        .entries()
        .map(|(name, server)| {
            [
                name.to_owned(),
                server.transport_kind().to_owned(),
                if server.enabled {
                    "enabled".to_owned()
                } else {
                    "disabled".to_owned()
                },
                auth_label(server),
                entry_label(name, server, env),
            ]
        })
        .collect();
    if rows.is_empty() {
        return Ok(());
    }
    let mut widths = [0usize; 4];
    for row in &rows {
        for (index, width) in widths.iter_mut().enumerate() {
            *width = (*width).max(row[index].chars().count());
        }
    }
    for row in rows {
        let line = format!(
            "{:<w0$}  {:<w1$}  {:<w2$}  {:<w3$}  {}\n",
            row[0],
            row[1],
            row[2],
            row[3],
            row[4],
            w0 = widths[0],
            w1 = widths[1],
            w2 = widths[2],
            w3 = widths[3],
        );
        out.write_all(line.as_bytes()).map_err(io_failure)?;
    }
    Ok(())
}

fn write_show(
    name: &str,
    server: &Server,
    env: &dyn Environment,
    out: &mut dyn Write,
) -> Result<(), CliError> {
    let mut lines = vec![
        format!("name: {name}"),
        format!("transport: {}", server.transport_kind()),
        format!(
            "state: {}",
            if server.enabled {
                "enabled"
            } else {
                "disabled"
            }
        ),
        format!("auth: {}", auth_label(server)),
    ];
    if let Some(http) = server.http() {
        lines.push(format!("endpoint: {}", http.url));
        if let Some(client_id) = http.auth.client_id() {
            lines.push(format!("client_id: {}", display(client_id)));
        }
    }
    if let Some(stdio) = server.stdio() {
        let bindings: Vec<String> = stdio
            .env
            .iter()
            .map(|(child, source)| format!("{child}={source}"))
            .collect();
        let text = if bindings.is_empty() {
            "none".to_owned()
        } else {
            bindings.join(", ")
        };
        lines.push(format!("env: {text}"));
    }
    lines.push(format!("protocol: {}", server.protocol.as_str()));
    lines.push(format!("startup_timeout_ms: {}", server.startup_timeout_ms));
    lines.push(format!("call_timeout_ms: {}", server.call_timeout_ms));
    lines.push(format!("allow_tools: {}", allow_tools_label(server)));
    lines.push(format!("health: {}", entry_label(name, server, env)));
    for line in lines {
        writeln!(out, "{line}").map_err(io_failure)?;
    }
    Ok(())
}

fn dispatch(
    parsed: Parsed,
    env: &dyn Environment,
    probe: &dyn Prober,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> Result<(), CliError> {
    match parsed {
        Parsed::Help => {
            out.write_all(USAGE.as_bytes()).map_err(io_failure)?;
            Ok(())
        }
        Parsed::List => {
            let snapshot = open_store(env)?.load().map_err(store_error)?;
            write_list(&snapshot, env, out)
        }
        Parsed::Show(name) => {
            let snapshot = open_store(env)?.load().map_err(store_error)?;
            let server = snapshot
                .get(&name)
                .ok_or_else(|| failure(format!("no MCP server named '{name}'")))?;
            write_show(&name, server, env, out)
        }
        Parsed::Add(args) => {
            open_store(env)?
                .add(&args.name, args.server)
                .map_err(store_error)?;
            Ok(())
        }
        Parsed::Auth(args) => {
            let store = open_store(env)?;
            let snapshot = store.load().map_err(store_error)?;
            if let Some(http) = snapshot.get(&args.name).and_then(|server| server.http())
                && http.auth != args.auth
            {
                // The old binding is being replaced: remove credentials stored
                // for this server before rewriting the entry so nothing is left
                // orphaned in the OS credential store.
                crate::mcp::auth::purge_at(&config_path(env)?, &args.name).map_err(failure)?;
            }
            store.set_auth(&args.name, args.auth).map_err(store_error)?;
            Ok(())
        }
        Parsed::Login(args) => run_login(&args, env, out, err),
        Parsed::Logout(name) => run_logout(&name, env, out),
        Parsed::Enable(name) => {
            open_store(env)?
                .set_enabled(&name, true)
                .map_err(store_error)?;
            Ok(())
        }
        Parsed::Disable(name) => {
            open_store(env)?
                .set_enabled(&name, false)
                .map_err(store_error)?;
            Ok(())
        }
        Parsed::Remove(name) => run_remove(&name, env),
        Parsed::Test(name) => run_test(&name, env, probe, out, err),
    }
}

fn run_test(
    name: &str,
    env: &dyn Environment,
    probe: &dyn Prober,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> Result<(), CliError> {
    let snapshot = open_store(env)?.load().map_err(store_error)?;
    let server = snapshot
        .get(name)
        .ok_or_else(|| failure(format!("no MCP server named '{name}'")))?;
    if !server.enabled {
        return Err(failure(format!(
            "test requires an enabled server; '{name}' is disabled"
        )));
    }
    if let Some(reason) = entry_reason(name, server, env) {
        return Err(failure(format!("test blocked for '{name}': {reason}")));
    }
    let target = probe
        .target(name, server)
        .map_err(|reason| failure(format!("test failed for '{name}': {reason}")))?;
    writeln!(
        err,
        "Testing {} server '{name}': {target}",
        server.transport_kind()
    )
    .map_err(io_failure)?;
    let _ = err.flush();
    match probe.discover(name, server) {
        Ok(discovery) => {
            let label = if discovery.tools == 1 {
                "tool"
            } else {
                "tools"
            };
            writeln!(out, "{name}: ok ({} {label} discovered)", discovery.tools)
                .map_err(io_failure)?;
            report_exclusions(&discovery.exclusions, err)?;
            Ok(())
        }
        Err(reason) => Err(failure(format!("test failed for '{name}': {reason}"))),
    }
}

/// Write bounded, sanitized exclusion reasons to stderr. Nothing is written
/// when the probe excluded nothing, so ordinary probe output is unchanged.
fn report_exclusions(exclusions: &[ProbeExclusion], err: &mut dyn Write) -> Result<(), CliError> {
    if exclusions.is_empty() {
        return Ok(());
    }
    let shown = exclusions.len().min(MAX_EXCLUSION_LINES);
    writeln!(
        err,
        "excluded {} tool{} during discovery:",
        exclusions.len(),
        if exclusions.len() == 1 { "" } else { "s" }
    )
    .map_err(io_failure)?;
    for excluded in exclusions.iter().take(shown) {
        writeln!(
            err,
            "  {}: {}",
            display(&excluded.name),
            display(&excluded.reason)
        )
        .map_err(io_failure)?;
    }
    let hidden = exclusions.len() - shown;
    if hidden > 0 {
        writeln!(err, "  ... and {hidden} more excluded").map_err(io_failure)?;
    }
    let _ = err.flush();
    Ok(())
}

/// Upper bound for one credential line read from stdin or the terminal. The
/// shared validators enforce the tighter 8192-byte credential limit.
const MAX_TOKEN_INPUT_BYTES: usize = 64 * 1024;

fn childkey_error(error: crate::mcp::childkey::ChildKeyError) -> CliError {
    use crate::mcp::childkey::ChildKeyError as ChildError;
    let message = error.to_string();
    match error {
        ChildError::ChildRequired { .. }
        | ChildError::UnknownChild { .. }
        | ChildError::NotStoredChild { .. } => CliError::Usage(message),
        ChildError::NoStoredBinding
        | ChildError::InvalidSecret { .. }
        | ChildError::Unavailable(_)
        | ChildError::Store(_) => CliError::Failure(message),
    }
}

/// Purge stored stdio secrets for an entry being removed. Entries without a
/// current `@stored` binding hold no secret of their own, so an unavailable
/// credential store must not block removing them; a stale index is still
/// cleared best-effort when the store is reachable.
fn purge_stdio_entry(name: &str, server: &Server) -> Result<usize, CliError> {
    let has_bindings = server
        .stdio()
        .is_some_and(|stdio| !crate::mcp::childkey::stored_children(&stdio.env).is_empty());
    match crate::mcp::childkey::purge(name) {
        Ok(removed) => Ok(removed),
        Err(error) => {
            let unavailable = matches!(&error, crate::mcp::childkey::ChildKeyError::Unavailable(_))
                || error
                    .to_string()
                    .starts_with("OS credential store is unavailable:");
            if !has_bindings && unavailable {
                Ok(0)
            } else {
                Err(childkey_error(error))
            }
        }
    }
}

fn run_remove(name: &str, env: &dyn Environment) -> Result<(), CliError> {
    let store = open_store(env)?;
    let snapshot = store.load().map_err(store_error)?;
    let server = snapshot
        .get(name)
        .ok_or_else(|| failure(format!("no MCP server named '{name}'")))?;
    if server.stdio().is_some() {
        purge_stdio_entry(name, server)?;
    } else {
        // Delete every stored HTTP credential for this name before removing
        // the entry; on failure the entry stays so the user can retry.
        crate::mcp::auth::purge_at(&config_path(env)?, name).map_err(failure)?;
    }
    store.remove(name).map_err(store_error)?;
    Ok(())
}

/// Read exactly one credential line from standard input for automation.
fn read_stdin_token() -> Result<String, CliError> {
    if std::io::stdin().is_terminal() {
        // A token typed on an interactive terminal is never echoed, even when
        // --token-stdin was given explicitly.
        return read_tty_secret("");
    }
    let stdin = std::io::stdin();
    let mut input = stdin.lock().take((MAX_TOKEN_INPUT_BYTES + 1) as u64);
    let mut buffer = Vec::new();
    input
        .read_to_end(&mut buffer)
        .map_err(|error| failure(format!("could not read standard input: {error}")))?;
    if buffer.len() > MAX_TOKEN_INPUT_BYTES {
        return Err(usage("credential input is too long"));
    }
    single_token_line(&buffer)
}

/// Strip one trailing line ending and reject NUL bytes or extra lines without
/// echoing any byte of the input.
fn single_token_line(bytes: &[u8]) -> Result<String, CliError> {
    let (mut line, rest) = match bytes.iter().position(|byte| *byte == b'\n') {
        Some(index) => (&bytes[..index], &bytes[index + 1..]),
        None => (bytes, &bytes[bytes.len()..]),
    };
    if line.last() == Some(&b'\r') {
        line = &line[..line.len() - 1];
    }
    if bytes.contains(&0) {
        return Err(usage("credential input must not contain NUL bytes"));
    }
    if rest.iter().any(|byte| !byte.is_ascii_whitespace()) {
        return Err(usage("credential input must contain exactly one line"));
    }
    let line = std::str::from_utf8(line).map_err(|_| usage("credential is not valid UTF-8"))?;
    Ok(line.to_owned())
}

/// Restores the terminal settings when a hidden prompt ends for any reason.
struct EchoRestore {
    tty: std::fs::File,
    original: Termios,
}

impl Drop for EchoRestore {
    fn drop(&mut self) {
        let _ = termios::tcsetattr(&self.tty, OptionalActions::Now, &self.original);
    }
}

fn tty_prompt_unavailable() -> CliError {
    usage("interactive login needs a terminal; use --token-stdin for automation")
}

/// Prompt for one secret on the controlling terminal with echo and canonical
/// processing disabled. Ctrl+C, Ctrl+D or Escape cancels and always restores
/// the terminal before returning. Nothing typed is echoed or logged.
fn read_tty_secret(prompt: &str) -> Result<String, CliError> {
    if !std::io::stdin().is_terminal() {
        return Err(tty_prompt_unavailable());
    }
    let tty = OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/tty")
        .map_err(|_| tty_prompt_unavailable())?;
    let original = termios::tcgetattr(&tty)
        .map_err(|error| failure(format!("could not read terminal settings: {error}")))?;
    let mut raw = original.clone();
    raw.local_modes.remove(
        LocalModes::ECHO
            | LocalModes::ECHONL
            | LocalModes::ICANON
            | LocalModes::ISIG
            | LocalModes::IEXTEN,
    );
    raw.special_codes[SpecialCodeIndex::VMIN] = 1;
    raw.special_codes[SpecialCodeIndex::VTIME] = 0;
    termios::tcsetattr(&tty, OptionalActions::Now, &raw)
        .map_err(|error| failure(format!("could not configure the terminal: {error}")))?;
    let mut guard = EchoRestore { tty, original };
    guard
        .tty
        .write_all(prompt.as_bytes())
        .and_then(|()| guard.tty.flush())
        .map_err(|error| failure(format!("could not write the prompt: {error}")))?;
    let mut bytes: Vec<u8> = Vec::new();
    let mut overflow = false;
    let mut buffer = [0u8; 1];
    loop {
        match guard.tty.read(&mut buffer) {
            Ok(0) => break,
            Ok(_) => match buffer[0] {
                b'\r' | b'\n' => break,
                0x03 | 0x04 | 0x1b => {
                    let _ = guard.tty.write_all(b"\n");
                    let _ = guard.tty.flush();
                    return Err(failure("sign-in was cancelled"));
                }
                0x7f | 0x08 => {
                    while let Some(byte) = bytes.pop() {
                        if byte & 0xc0 != 0x80 {
                            break;
                        }
                    }
                }
                byte if byte < 0x20 => {}
                byte => {
                    if bytes.len() < MAX_TOKEN_INPUT_BYTES {
                        bytes.push(byte);
                    } else {
                        overflow = true;
                    }
                }
            },
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) => {
                return Err(failure(format!(
                    "could not read from the terminal: {error}"
                )));
            }
        }
    }
    let _ = guard.tty.write_all(b"\n");
    let _ = guard.tty.flush();
    drop(guard);
    if overflow {
        return Err(usage("credential input is too long"));
    }
    String::from_utf8(bytes).map_err(|_| usage("credential is not valid UTF-8"))
}

fn acquire_secret(token_stdin: bool, prompt: &str) -> Result<String, CliError> {
    if token_stdin {
        read_stdin_token()
    } else {
        read_tty_secret(prompt)
    }
}

fn run_login(
    args: &LoginArgs,
    env: &dyn Environment,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> Result<(), CliError> {
    let snapshot = open_store(env)?.load().map_err(store_error)?;
    let server = snapshot
        .get(&args.name)
        .ok_or_else(|| failure(format!("no MCP server named '{}'", args.name)))?;
    if let Some(stdio) = server.stdio() {
        let child = crate::mcp::childkey::target_child(&stdio.env, args.child.as_deref())
            .map_err(childkey_error)?;
        let prompt = format!("Secret for {child} on '{}': ", args.name);
        let secret = acquire_secret(args.token_stdin, &prompt)?;
        crate::mcp::childkey::save(&args.name, stdio, &child, &secret).map_err(childkey_error)?;
        writeln!(out, "stored credential for {child} on {}", args.name).map_err(io_failure)?;
        return Ok(());
    }
    if args.child.is_some() {
        return Err(usage("--child applies only to stdio servers"));
    }
    let Some(http) = server.http() else {
        return Err(failure(format!("no MCP server named '{}'", args.name)));
    };
    match &http.auth {
        Auth::Stored => {
            // Reject an absent terminal or malformed stdin input before touching
            // the credential store; the async review still precedes the hidden
            // prompt so a concurrent edit cannot rebind the typed token.
            let pending = if args.token_stdin {
                Some(read_stdin_token()?)
            } else {
                if !std::io::stdin().is_terminal() {
                    return Err(tty_prompt_unavailable());
                }
                None
            };
            let reviewed = crate::mcp::auth::review(&args.name).map_err(failure)?;
            let prompt = format!("Token for '{}': ", args.name);
            let token = match pending {
                Some(token) => token,
                None => read_tty_secret(&prompt)?,
            };
            let cancel = AtomicBool::new(false);
            let mut present = |line: &str| {
                let _ = writeln!(err, "{line}");
                let _ = err.flush();
            };
            crate::mcp::auth::login_reviewed(&reviewed, Some(token), &mut present, &cancel)
                .map_err(failure)?;
            writeln!(out, "signed in to {}", args.name).map_err(io_failure)?;
            Ok(())
        }
        Auth::OAuth { .. } => {
            if args.token_stdin {
                return Err(usage("--token-stdin applies only to stored credentials"));
            }
            run_oauth_login(&args.name, out, err)
        }
        Auth::BearerEnv { .. } => Err(usage(format!(
            "{} uses --bearer-env; login applies only to stored or oauth authentication",
            args.name
        ))),
        Auth::None => Err(usage(format!(
            "{} does not use stored or oauth authentication",
            args.name
        ))),
    }
}

fn run_logout(name: &str, env: &dyn Environment, out: &mut dyn Write) -> Result<(), CliError> {
    let snapshot = open_store(env)?.load().map_err(store_error)?;
    let server = snapshot
        .get(name)
        .ok_or_else(|| failure(format!("no MCP server named '{name}'")))?;
    if let Some(stdio) = server.stdio() {
        let removed = crate::mcp::childkey::logout(name, stdio).map_err(childkey_error)?;
        writeln!(out, "removed {removed} stored credentials for {name}").map_err(io_failure)?;
        return Ok(());
    }
    let report = crate::mcp::auth::logout_report(name).map_err(failure)?;
    match report.remote() {
        crate::mcp::auth::RemoteRevocation::Revoked => {
            writeln!(out, "revoked at the authorization server").map_err(io_failure)?;
        }
        crate::mcp::auth::RemoteRevocation::NoEndpoint => {
            writeln!(
                out,
                "logged out locally; this authorization server has no revocation endpoint"
            )
            .map_err(io_failure)?;
        }
        crate::mcp::auth::RemoteRevocation::NotNeeded => {
            writeln!(out, "signed out of {name}").map_err(io_failure)?;
        }
    }
    Ok(())
}

/// Install a safe SIGINT/SIGTERM watcher that only sets the cancel flag.
fn spawn_signal_watcher(cancel: Arc<AtomicBool>) {
    let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    else {
        return;
    };
    let (ready_tx, ready_rx) = std::sync::mpsc::channel::<()>();
    let spawned = std::thread::Builder::new()
        .name("nexi-mcp-cancel".to_owned())
        .spawn(move || {
            runtime.block_on(async move {
                use tokio::signal::unix::{SignalKind, signal};
                let Ok(mut interrupt) = signal(SignalKind::interrupt()) else {
                    return;
                };
                let Ok(mut terminate) = signal(SignalKind::terminate()) else {
                    return;
                };
                let _ = ready_tx.send(());
                tokio::select! {
                    _ = interrupt.recv() => {}
                    _ = terminate.recv() => {}
                }
                cancel.store(true, Ordering::SeqCst);
            });
        });
    if spawned.is_ok() {
        let _ = ready_rx.recv_timeout(std::time::Duration::from_millis(500));
    }
}

/// Run the shared OAuth login on this thread so every summary line is written
/// before the browser opens, while the watcher thread sets the cancel flag.
fn run_oauth_login(name: &str, out: &mut dyn Write, err: &mut dyn Write) -> Result<(), CliError> {
    // Bind the reviewed configuration before the browser flow starts.
    let reviewed = crate::mcp::auth::review(name).map_err(failure)?;
    let cancel = Arc::new(AtomicBool::new(false));
    spawn_signal_watcher(Arc::clone(&cancel));
    let mut present = |line: &str| {
        let _ = writeln!(err, "{line}");
        let _ = err.flush();
    };
    crate::mcp::auth::login_reviewed(&reviewed, None, &mut present, cancel.as_ref())
        .map_err(failure)?;
    writeln!(out, "signed in to {name}").map_err(io_failure)?;
    Ok(())
}
/// Run one `nexi mcp` invocation and return the process exit code.
pub(crate) fn run(args: &[OsString]) -> i32 {
    let env = ProcessEnv;
    let probe = LiveProbe;
    let stdout = std::io::stdout();
    let stderr = std::io::stderr();
    let mut out = stdout.lock();
    let mut err = stderr.lock();
    execute(args, &env, &probe, &mut out, &mut err)
}

fn execute(
    args: &[OsString],
    env: &dyn Environment,
    probe: &dyn Prober,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    match parse(args).and_then(|parsed| dispatch(parsed, env, probe, out, err)) {
        Ok(()) => 0,
        Err(error) => {
            let _ = writeln!(err, "nexi mcp: {}", error.message());
            error.exit_code()
        }
    }
}

/// Live discovery backend. Implemented by the protocol module so the CLI and
/// the runtime share one transport and one admission policy.
struct LiveProbe;

impl Prober for LiveProbe {
    fn target(&self, name: &str, _server: &Server) -> Result<String, String> {
        crate::mcp::manager::probe_plan(name)
            .map(|plan| plan.destination)
            .map_err(|error| error.to_string())
    }

    fn discover(&self, name: &str, _server: &Server) -> Result<Discovery, String> {
        let plan = crate::mcp::manager::probe_plan(name).map_err(|error| error.to_string())?;
        crate::mcp::manager::run_probe(&plan)
            .map(|report| Discovery {
                tools: report.tools.len(),
                exclusions: report.exclusions,
            })
            .map_err(|error| error.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::ffi::OsString;

    fn store_path(env: &dyn Environment) -> PathBuf {
        config_path(env).unwrap_or_else(|error| panic!("{}", error.message()))
    }

    struct FakeEnv {
        xdg: Option<OsString>,
        home: Option<PathBuf>,
        vars: BTreeMap<String, OsString>,
    }

    impl FakeEnv {
        fn temp(root: &std::path::Path) -> Self {
            Self {
                xdg: None,
                home: Some(root.join("home")),
                vars: BTreeMap::new(),
            }
        }

        fn with_var(mut self, name: &str, value: &str) -> Self {
            self.vars.insert(name.to_owned(), OsString::from(value));
            self
        }
    }

    impl Environment for FakeEnv {
        fn xdg_config_home(&self) -> Option<OsString> {
            self.xdg.clone()
        }

        fn home(&self) -> Option<PathBuf> {
            self.home.clone()
        }

        fn var(&self, name: &str) -> Option<OsString> {
            self.vars.get(name).cloned()
        }
    }

    #[derive(Default)]
    struct FakeProbe {
        target: Option<Result<String, String>>,
        discovery: Option<Result<usize, String>>,
        exclusions: Vec<crate::mcp::manager::ProbeExclusion>,
        calls: std::cell::Cell<usize>,
    }

    impl Prober for FakeProbe {
        fn target(&self, _name: &str, _server: &Server) -> Result<String, String> {
            self.target
                .clone()
                .unwrap_or_else(|| Ok("target".to_owned()))
        }

        fn discover(&self, _name: &str, _server: &Server) -> Result<Discovery, String> {
            self.calls.set(self.calls.get() + 1);
            let exclusions = self.exclusions.clone();
            match self.discovery.clone() {
                Some(Ok(tools)) => Ok(Discovery { tools, exclusions }),
                Some(Err(reason)) => Err(reason),
                None => Ok(Discovery {
                    tools: 0,
                    exclusions,
                }),
            }
        }
    }

    fn os(args: &[&str]) -> Vec<OsString> {
        args.iter().map(OsString::from).collect()
    }

    fn run_cmd(args: &[&str], env: &dyn Environment, probe: &dyn Prober) -> (i32, String, String) {
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = execute(&os(args), env, probe, &mut out, &mut err);
        (
            code,
            String::from_utf8(out).unwrap(),
            String::from_utf8(err).unwrap(),
        )
    }

    #[test]
    fn add_preserves_literal_program_argv_including_empty_and_flags() {
        let Parsed::Add(args) = parse(&os(&[
            "add",
            "local",
            "--env",
            "APP_KEY=LOCAL_MCP_KEY",
            "--",
            "/opt/bin/docs-mcp",
            "--read-only",
            "",
            "-x",
            "--url",
        ]))
        .unwrap() else {
            panic!("expected add");
        };
        assert_eq!(args.name, "local");
        assert!(args.server.enabled);
        let stdio = args.server.stdio().unwrap();
        assert_eq!(stdio.command, "/opt/bin/docs-mcp");
        assert_eq!(stdio.args, ["--read-only", "", "-x", "--url"]);
        assert_eq!(
            stdio.env.get("APP_KEY").map(String::as_str),
            Some("LOCAL_MCP_KEY")
        );
        assert_eq!(args.server.protocol.as_str(), "auto");
        assert_eq!(args.server.startup_timeout_ms, 15_000);
        assert_eq!(args.server.call_timeout_ms, 60_000);
        assert!(args.server.allow_tools.is_none());
    }

    #[test]
    fn add_parses_http_with_bearer_reference_and_disabled_flag() {
        let Parsed::Add(args) = parse(&os(&[
            "add",
            "docs",
            "--disabled",
            "--url",
            "https://docs.example.org/mcp",
            "--bearer-env",
            "DOCS_TOKEN",
        ]))
        .unwrap() else {
            panic!("expected add");
        };
        assert_eq!(args.name, "docs");
        assert!(!args.server.enabled);
        let http = args.server.http().unwrap();
        assert_eq!(http.url, "https://docs.example.org/mcp");
        assert_eq!(http.auth.source(), Some("DOCS_TOKEN"));
    }

    #[test]
    fn add_accepts_equals_option_forms() {
        let Parsed::Add(args) = parse(&os(&[
            "add",
            "docs",
            "--url=https://docs.example.org/mcp",
            "--bearer-env=DOCS_TOKEN",
        ]))
        .unwrap() else {
            panic!("expected add");
        };
        let http = args.server.http().unwrap();
        assert_eq!(http.url, "https://docs.example.org/mcp");
        assert_eq!(http.auth.source(), Some("DOCS_TOKEN"));
    }

    #[test]
    fn add_rejects_invalid_forms() {
        let cases: &[(&[&str], &str)] = &[
            (&["add"], "add requires a server name"),
            (
                &["add", "local", "--bogus", "--", "/bin/x"],
                "unknown option",
            ),
            (
                &[
                    "add",
                    "local",
                    "--url",
                    "https://a.example/mcp",
                    "--url",
                    "https://b.example/mcp",
                ],
                "--url may be given only once",
            ),
            (
                &[
                    "add",
                    "local",
                    "--url",
                    "https://a.example/mcp",
                    "--bearer-env",
                    "A",
                    "--bearer-env",
                    "B",
                ],
                "--bearer-env may be given only once",
            ),
            (
                &[
                    "add", "local", "--env", "A=B", "--env", "A=C", "--", "/bin/x",
                ],
                "duplicate",
            ),
            (
                &[
                    "add",
                    "local",
                    "--url",
                    "https://a.example/mcp",
                    "--",
                    "/bin/x",
                ],
                "not both",
            ),
            (&["add", "local"], "requires one transport"),
            (&["add", "local", "--"], "requires a PROGRAM"),
            (&["add", "local", "--", ""], "must not be empty"),
            (
                &[
                    "add",
                    "local",
                    "--url",
                    "https://a.example/mcp",
                    "--env",
                    "A=B",
                ],
                "env applies only to stdio",
            ),
            (
                &["add", "local", "--bearer-env", "A", "--", "/bin/x"],
                "bearer-env applies only to HTTP",
            ),
            (
                &["add", "local", "--env", "NO_EQUALS", "--", "/bin/x"],
                "CHILD=SOURCE",
            ),
            (
                &["add", "local", "--env", "1BAD=B", "--", "/bin/x"],
                "environment",
            ),
            (&["add", "Local", "--", "/bin/x"], "server name"),
            (&["add", "local", "--url", "not a url"], "url"),
        ];
        for (args, expected) in cases {
            let error = parse(&os(args)).unwrap_err();
            assert!(matches!(error, CliError::Usage(_)), "{args:?}");
            assert!(
                error.message().contains(expected),
                "{args:?}: {} !~ {expected}",
                error.message()
            );
        }
        // Everything after `--` is literal argv: `-h` there is a program argument.
        let Parsed::Add(args) = parse(&os(&["add", "local", "--", "/bin/x", "-h"])).unwrap() else {
            panic!("expected add");
        };
        assert_eq!(args.server.stdio().unwrap().args, ["-h"]);
    }

    #[test]
    fn add_rejects_forbidden_environment_bindings() {
        for (args, needle) in [
            (
                vec!["add", "local", "--env", "PATH=SOURCE", "--", "/bin/x"],
                "PATH",
            ),
            (
                vec!["add", "local", "--env", "LD_PRELOAD=SOURCE", "--", "/bin/x"],
                "LD_",
            ),
        ] {
            let error = parse(&os(&args)).unwrap_err();
            assert!(matches!(error, CliError::Usage(_)), "{args:?}");
            assert!(
                error.message().contains("cannot be bound"),
                "{}",
                error.message()
            );
            assert!(error.message().contains(needle), "{}", error.message());
        }
    }

    #[test]
    fn parses_every_verb_and_rejects_operand_misuse() {
        assert!(matches!(parse(&os(&["--help"])).unwrap(), Parsed::Help));
        assert!(matches!(parse(&os(&["-h"])).unwrap(), Parsed::Help));
        assert!(matches!(parse(&os(&["list"])).unwrap(), Parsed::List));
        assert!(
            matches!(parse(&os(&["show", "docs"])).unwrap(), Parsed::Show(name) if name == "docs")
        );
        assert!(
            matches!(parse(&os(&["enable", "docs"])).unwrap(), Parsed::Enable(name) if name == "docs")
        );
        assert!(
            matches!(parse(&os(&["disable", "docs"])).unwrap(), Parsed::Disable(name) if name == "docs")
        );
        assert!(
            matches!(parse(&os(&["remove", "docs"])).unwrap(), Parsed::Remove(name) if name == "docs")
        );
        assert!(
            matches!(parse(&os(&["test", "docs"])).unwrap(), Parsed::Test(name) if name == "docs")
        );
        let Parsed::Auth(args) = parse(&os(&["auth", "docs", "--none"])).unwrap() else {
            panic!("expected auth");
        };
        assert_eq!(args.auth.kind(), "none");
        let Parsed::Auth(args) = parse(&os(&["auth", "--bearer-env", "TOKEN", "docs"])).unwrap()
        else {
            panic!("expected auth");
        };
        assert_eq!(args.auth.source(), Some("TOKEN"));
        let Parsed::Auth(args) = parse(&os(&["auth", "docs", "--stored"])).unwrap() else {
            panic!("expected auth");
        };
        assert_eq!(args.auth.kind(), "stored");
        let Parsed::Auth(args) =
            parse(&os(&["auth", "docs", "--oauth", "--client-id=abc123"])).unwrap()
        else {
            panic!("expected auth");
        };
        assert_eq!(args.auth.kind(), "oauth");
        assert_eq!(args.auth.client_id(), Some("abc123"));
        let Parsed::Login(args) = parse(&os(&["login", "docs"])).unwrap() else {
            panic!("expected login");
        };
        assert_eq!(args.name, "docs");
        assert!(!args.token_stdin);
        assert_eq!(args.child, None);
        let Parsed::Login(args) = parse(&os(&[
            "login",
            "--child",
            "APP_KEY",
            "--token-stdin",
            "docs",
        ]))
        .unwrap() else {
            panic!("expected login");
        };
        assert_eq!(args.name, "docs");
        assert!(args.token_stdin);
        assert_eq!(args.child.as_deref(), Some("APP_KEY"));
        assert!(
            matches!(parse(&os(&["logout", "docs"])).unwrap(), Parsed::Logout(name) if name == "docs")
        );

        for args in [
            vec![],
            vec!["list", "extra"],
            vec!["show"],
            vec!["show", "a", "b"],
            vec!["show", "--help"],
            vec!["enable"],
            vec!["bogus"],
            vec!["--help", "extra"],
            vec!["auth"],
            vec!["auth", "docs"],
            vec!["auth", "docs", "--none", "--bearer-env", "T"],
            vec!["auth", "docs", "--none", "--stored"],
            vec!["auth", "docs", "--stored", "--oauth"],
            vec!["auth", "docs", "--oauth", "--oauth"],
            vec!["auth", "docs", "--stored", "--stored"],
            vec!["auth", "docs", "--client-id", "abc"],
            vec!["auth", "docs", "--stored", "--client-id", "abc"],
            vec!["auth", "docs", "--oauth", "--client-id", "a b"],
            vec![
                "auth",
                "docs",
                "--oauth",
                "--client-id",
                "a",
                "--client-id",
                "b",
            ],
            vec!["auth", "docs", "--token", "x"],
            vec!["auth", "docs", "--bearer-env", "A", "--bearer-env", "B"],
            vec!["auth", "docs", "--bearer-env", "9BAD"],
            vec!["login"],
            vec!["login", "docs", "extra"],
            vec!["login", "docs", "--token", "inline-secret"],
            vec!["login", "docs", "--token-stdin", "--token-stdin"],
            vec!["login", "docs", "--child", "1BAD"],
            vec!["login", "docs", "--child"],
            vec!["logout"],
            vec!["logout", "a", "b"],
            vec!["help"],
        ] {
            let error = parse(&os(&args)).unwrap_err();
            assert!(
                matches!(error, CliError::Usage(_)),
                "{args:?}: {}",
                error.message()
            );
        }
    }

    #[test]
    fn unknown_option_echo_has_no_control_sequences() {
        let error = parse(&os(&["add", "x", "--bad\x1b[31m--", "--", "/bin/x"])).unwrap_err();
        assert!(!error.message().contains('\x1b'));
        assert!(error.message().contains("--bad?[31m--"));
    }

    #[test]
    fn invalid_utf8_is_rejected_without_echoing_input() {
        use std::os::unix::ffi::OsStringExt;
        let bad = OsString::from_vec(vec![b'd', b'o', b'c', 0xff, b's']);
        let args = [OsString::from("show"), bad.clone()];
        let error = parse(&args).unwrap_err();
        assert!(matches!(error, CliError::Usage(_)));
        assert!(error.message().contains("not valid UTF-8"));
        assert!(!error.message().contains('\u{fffd}'));
        assert!(!error.message().contains("doc"));

        let args = [
            OsString::from("add"),
            OsString::from("x"),
            OsString::from("--"),
            bad,
        ];
        let error = parse(&args).unwrap_err();
        assert!(matches!(error, CliError::Usage(_)));
        assert!(!error.message().contains('\u{fffd}'));
    }

    #[test]
    fn config_path_follows_xdg_rules() {
        let temp = tempfile::tempdir().unwrap();
        let mut env = FakeEnv::temp(temp.path());
        assert_eq!(
            store_path(&env),
            temp.path().join("home/.config/nexi-agent/mcp.toml")
        );
        env.xdg = Some(OsString::from("/xdg/config"));
        assert_eq!(
            store_path(&env),
            PathBuf::from("/xdg/config/nexi-agent/mcp.toml")
        );
        env.xdg = Some(OsString::from("relative"));
        assert_eq!(
            store_path(&env),
            temp.path().join("home/.config/nexi-agent/mcp.toml")
        );
        env.xdg = Some(OsString::from(""));
        assert_eq!(
            store_path(&env),
            temp.path().join("home/.config/nexi-agent/mcp.toml")
        );
        env.home = None;
        let (code, _, stderr) = run_cmd(&["list"], &env, &FakeProbe::default());
        assert_eq!(code, 1);
        assert!(stderr.contains("home directory"));
    }

    #[test]
    fn help_and_usage_exit_codes_and_streams() {
        let temp = tempfile::tempdir().unwrap();
        let env = FakeEnv::temp(temp.path());
        let probe = FakeProbe::default();

        let (code, out, err) = run_cmd(&["--help"], &env, &probe);
        assert_eq!(code, 0);
        assert!(err.is_empty());
        for verb in [
            "list", "show", "add", "auth", "login", "logout", "enable", "disable", "remove", "test",
        ] {
            assert!(out.contains(verb), "missing verb {verb}");
        }
        for option in [
            "--bearer-env",
            "--stored",
            "--oauth",
            "--client-id",
            "--token-stdin",
            "--child",
            "@stored",
        ] {
            assert!(out.contains(option), "help is missing {option}");
        }

        let (code, out, err) = run_cmd(&[], &env, &probe);
        assert_eq!(code, 2);
        assert!(out.is_empty());
        assert!(err.starts_with("nexi mcp: "));
        assert!(err.contains("--help"));

        let (code, out, err) = run_cmd(&["bogus"], &env, &probe);
        assert_eq!(code, 2);
        assert!(out.is_empty());
        assert!(err.contains("unknown command"));
    }

    #[test]
    fn list_on_missing_file_is_empty_and_creates_nothing() {
        let temp = tempfile::tempdir().unwrap();
        let env = FakeEnv::temp(temp.path());
        let probe = FakeProbe::default();
        let (code, out, err) = run_cmd(&["list"], &env, &probe);
        assert_eq!(code, 0);
        assert!(out.is_empty());
        assert!(err.is_empty());
        assert!(!temp.path().join("home").exists());
        // Ask/store never create the parent either.
        assert!(!store_path(&env).exists());
        assert_eq!(probe.calls.get(), 0);
    }

    #[test]
    fn add_list_show_cycle_reports_safe_fields_only() {
        let temp = tempfile::tempdir().unwrap();
        let env = FakeEnv::temp(temp.path())
            .with_var("LOCAL_MCP_KEY", "super-secret-value")
            .with_var("DOCS_TOKEN", "Bearer-secret-token");
        let probe = FakeProbe::default();

        let (code, out, err) = run_cmd(
            &[
                "add",
                "local",
                "--env",
                "APP_KEY=LOCAL_MCP_KEY",
                "--",
                "/opt/secret-path/docs-mcp",
                "--read-only",
                "--token=canary-argv",
            ],
            &env,
            &probe,
        );
        assert_eq!(code, 0, "{err}");
        assert!(out.is_empty());
        assert_eq!(
            run_cmd(
                &[
                    "add",
                    "docs",
                    "--url",
                    "https://docs.example.org/mcp",
                    "--bearer-env",
                    "DOCS_TOKEN",
                ],
                &env,
                &probe
            )
            .0,
            0
        );
        assert_eq!(
            run_cmd(
                &["add", "zeta", "--disabled", "--", "/bin/zeta"],
                &env,
                &probe
            )
            .0,
            0
        );

        let (code, out, err) = run_cmd(&["list"], &env, &probe);
        assert_eq!(code, 0, "{err}");
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines.len(), 3);
        assert!(lines[0].starts_with("docs"));
        assert!(lines[1].starts_with("local"));
        assert!(lines[2].starts_with("zeta"));
        assert!(lines[0].contains("http"));
        assert!(lines[0].contains("enabled"));
        assert!(lines[0].contains("bearer_env:DOCS_TOKEN"));
        assert!(lines[0].contains("configured, not connected"));
        assert!(lines[1].contains("stdio"));
        assert!(lines[1].contains("configured, not connected"));
        assert!(lines[2].contains("disabled"));
        for secret in [
            "super-secret-value",
            "Bearer-secret-token",
            "canary-argv",
            "/opt/secret-path",
        ] {
            assert!(!out.contains(secret), "leaked {secret}");
        }

        let (code, out, err) = run_cmd(&["show", "local"], &env, &probe);
        assert_eq!(code, 0, "{err}");
        assert!(out.contains("name: local"));
        assert!(out.contains("transport: stdio"));
        assert!(out.contains("state: enabled"));
        assert!(out.contains("auth: none"));
        assert!(out.contains("env: APP_KEY=LOCAL_MCP_KEY"));
        assert!(out.contains("protocol: auto"));
        assert!(out.contains("startup_timeout_ms: 15000"));
        assert!(out.contains("call_timeout_ms: 60000"));
        assert!(out.contains("allow_tools: all"));
        assert!(out.contains("health: configured, not connected"));
        assert!(!out.contains("super-secret-value"));
        assert!(!out.contains("--read-only"));
        assert!(!out.contains("/opt/secret-path"));

        let (code, out, err) = run_cmd(&["show", "docs"], &env, &probe);
        assert_eq!(code, 0, "{err}");
        assert!(out.contains("endpoint: https://docs.example.org/mcp"));
        assert!(out.contains("auth: bearer_env:DOCS_TOKEN"));
        assert!(!out.contains("Bearer-secret-token"));

        let (code, out, err) = run_cmd(&["show", "missing"], &env, &probe);
        assert_eq!(code, 1);
        assert!(out.is_empty());
        assert!(err.contains("no MCP server named 'missing'"));

        // `add` never overwrites an existing entry.
        let before = std::fs::read(store_path(&env)).unwrap();
        let (code, _, err) = run_cmd(
            &["add", "docs", "--url", "https://other.example/mcp"],
            &env,
            &probe,
        );
        assert_eq!(code, 1);
        assert!(err.contains("docs"));
        assert_eq!(std::fs::read(store_path(&env)).unwrap(), before);
    }

    #[test]
    fn health_reports_missing_and_invalid_credentials() {
        let temp = tempfile::tempdir().unwrap();
        let mut env = FakeEnv::temp(temp.path());
        let probe = FakeProbe::default();
        assert_eq!(
            run_cmd(
                &[
                    "add",
                    "docs",
                    "--url",
                    "https://docs.example.org/mcp",
                    "--bearer-env",
                    "DOCS_TOKEN"
                ],
                &env,
                &probe
            )
            .0,
            0
        );
        let (_, out, _) = run_cmd(&["list"], &env, &probe);
        assert!(out.contains("missing credential"), "{out}");

        env.vars
            .insert("DOCS_TOKEN".into(), OsString::from("line\nbreak"));
        let (_, out, _) = run_cmd(&["list"], &env, &probe);
        assert!(out.contains("invalid credential"), "{out}");

        env.vars
            .insert("DOCS_TOKEN".into(), OsString::from("Bearer-token-value"));
        let (_, out, _) = run_cmd(&["list"], &env, &probe);
        assert!(out.contains("configured, not connected"), "{out}");
        assert!(!out.contains("Bearer-token-value"));
    }

    #[test]
    fn enable_disable_are_idempotent_and_remove_reports_missing() {
        let temp = tempfile::tempdir().unwrap();
        let env = FakeEnv::temp(temp.path());
        let probe = FakeProbe::default();
        assert_eq!(
            run_cmd(&["add", "local", "--", "/bin/x"], &env, &probe).0,
            0
        );
        assert_eq!(run_cmd(&["disable", "local"], &env, &probe).0, 0);
        assert_eq!(run_cmd(&["disable", "local"], &env, &probe).0, 0);
        let (_, out, _) = run_cmd(&["show", "local"], &env, &probe);
        assert!(out.contains("state: disabled"));
        assert_eq!(run_cmd(&["enable", "local"], &env, &probe).0, 0);
        assert_eq!(run_cmd(&["enable", "local"], &env, &probe).0, 0);
        let (_, out, _) = run_cmd(&["show", "local"], &env, &probe);
        assert!(out.contains("state: enabled"));
        let removed = crate::mcp::credentials::test_support::with_fake_backend(
            crate::mcp::credentials::test_support::FakeBackend::new(),
            || run_cmd(&["remove", "local"], &env, &probe),
        );
        assert_eq!(removed.0, 0, "{}", removed.2);
        let (code, _, err) = run_cmd(&["remove", "local"], &env, &probe);
        assert_eq!(code, 1);
        assert!(err.contains("local"));
        let (code, _, _) = run_cmd(&["enable", "local"], &env, &probe);
        assert_eq!(code, 1);
        assert_eq!(run_cmd(&["list"], &env, &probe).1, "");
    }

    #[test]
    fn auth_updates_http_only_and_rejects_stdio_entries() {
        let temp = tempfile::tempdir().unwrap();
        let env = FakeEnv::temp(temp.path());
        let probe = FakeProbe::default();
        assert_eq!(
            run_cmd(
                &["add", "docs", "--url", "https://docs.example.org/mcp"],
                &env,
                &probe
            )
            .0,
            0
        );
        assert_eq!(
            run_cmd(&["add", "local", "--", "/bin/x"], &env, &probe).0,
            0
        );
        assert_eq!(
            run_cmd(&["auth", "docs", "--bearer-env", "TOKEN"], &env, &probe).0,
            0
        );
        let (_, out, _) = run_cmd(&["show", "docs"], &env, &probe);
        assert!(out.contains("auth: bearer_env:TOKEN"));
        assert_eq!(run_cmd(&["auth", "docs", "--none"], &env, &probe).0, 0);
        let (_, out, _) = run_cmd(&["show", "docs"], &env, &probe);
        assert!(out.contains("auth: none"));
        let (code, _, err) = run_cmd(&["auth", "local", "--none"], &env, &probe);
        assert_eq!(code, 2);
        assert!(err.contains("HTTP"), "{err}");
        let (code, _, _) = run_cmd(&["auth", "missing", "--none"], &env, &probe);
        assert_eq!(code, 1);
    }

    #[test]
    fn test_prints_sanitized_target_and_reports_discovery() {
        let temp = tempfile::tempdir().unwrap();
        let env = FakeEnv::temp(temp.path()).with_var("DOCS_TOKEN", "secret-token-value");
        let setup = FakeProbe::default();
        assert_eq!(
            run_cmd(
                &[
                    "add",
                    "docs",
                    "--url",
                    "https://docs.example.org/mcp",
                    "--bearer-env",
                    "DOCS_TOKEN"
                ],
                &env,
                &setup
            )
            .0,
            0
        );
        let probe = FakeProbe {
            target: Some(Ok(
                "https://docs.example.org/mcp (auth: bearer_env:DOCS_TOKEN)".into(),
            )),
            discovery: Some(Ok(2)),
            calls: std::cell::Cell::new(0),
            ..FakeProbe::default()
        };
        let (code, out, err) = run_cmd(&["test", "docs"], &env, &probe);
        assert_eq!(code, 0, "{err}");
        assert!(err.contains("Testing http server 'docs': https://docs.example.org/mcp"));
        assert!(err.contains("bearer_env:DOCS_TOKEN"));
        assert!(out.contains("docs: ok (2 tools discovered)"));
        assert!(!out.contains("secret-token-value"));
        assert!(!err.contains("secret-token-value"));
        assert_eq!(probe.calls.get(), 1);

        let probe = FakeProbe {
            discovery: Some(Ok(1)),
            calls: std::cell::Cell::new(0),
            ..FakeProbe::default()
        };
        let (code, out, _) = run_cmd(&["test", "docs"], &env, &probe);
        assert_eq!(code, 0);
        assert!(out.contains("1 tool discovered"));

        let probe = FakeProbe {
            target: Some(Ok("https://docs.example.org/mcp".into())),
            discovery: Some(Err("server is not reachable".into())),
            calls: std::cell::Cell::new(0),
            ..FakeProbe::default()
        };
        let (code, out, err) = run_cmd(&["test", "docs"], &env, &probe);
        assert_eq!(code, 1);
        assert!(out.is_empty());
        assert!(err.contains("test failed for 'docs': server is not reachable"));
    }

    fn exclusion(name: &str, reason: &str) -> crate::mcp::manager::ProbeExclusion {
        crate::mcp::manager::ProbeExclusion {
            name: name.to_owned(),
            reason: reason.to_owned(),
        }
    }

    #[test]
    fn test_reports_exclusion_reasons_on_stderr_only() {
        let temp = tempfile::tempdir().unwrap();
        let env = FakeEnv::temp(temp.path());
        assert_eq!(
            run_cmd(
                &["add", "docs", "--url", "https://docs.example.org/mcp"],
                &env,
                &FakeProbe::default()
            )
            .0,
            0
        );

        // Nothing excluded: stderr carries only the target line.
        let probe = FakeProbe {
            discovery: Some(Ok(2)),
            ..FakeProbe::default()
        };
        let (code, out, err) = run_cmd(&["test", "docs"], &env, &probe);
        assert_eq!(code, 0, "{err}");
        assert_eq!(out, "docs: ok (2 tools discovered)\n");
        assert!(!err.contains("excluded"), "{err}");

        // Exclusions: reasons go to stderr, stdout stays byte-identical.
        let probe = FakeProbe {
            discovery: Some(Ok(2)),
            exclusions: vec![
                exclusion("broken", "tool description must be a string"),
                exclusion("noisy", "tool is missing inputSchema"),
            ],
            ..FakeProbe::default()
        };
        let (code, out, err) = run_cmd(&["test", "docs"], &env, &probe);
        assert_eq!(code, 0, "{err}");
        assert_eq!(out, "docs: ok (2 tools discovered)\n");
        assert!(err.contains("excluded 2 tools during discovery:"), "{err}");
        assert!(
            err.contains("  broken: tool description must be a string"),
            "{err}"
        );
        assert!(
            err.contains("  noisy: tool is missing inputSchema"),
            "{err}"
        );
    }

    #[test]
    fn test_exclusion_lines_are_sanitized_and_bounded() {
        let temp = tempfile::tempdir().unwrap();
        let env = FakeEnv::temp(temp.path());
        assert_eq!(
            run_cmd(
                &["add", "docs", "--url", "https://docs.example.org/mcp"],
                &env,
                &FakeProbe::default()
            )
            .0,
            0
        );

        // Control characters and over-long fields never reach the terminal raw.
        let long_name = "z".repeat(200);
        let probe = FakeProbe {
            discovery: Some(Ok(1)),
            exclusions: vec![exclusion(
                &format!("esc\u{1b}[31m{long_name}"),
                "reason with \u{1b}[2J and \u{7} plus a tail that must be cut",
            )],
            ..FakeProbe::default()
        };
        let (code, out, err) = run_cmd(&["test", "docs"], &env, &probe);
        assert_eq!(code, 0, "{err}");
        assert_eq!(out, "docs: ok (1 tool discovered)\n");
        assert!(err.contains("excluded 1 tool during discovery:"), "{err}");
        // Only the line breaks themselves may be control characters.
        assert_eq!(
            err.chars()
                .filter(|ch| ch.is_control() && *ch != '\n')
                .collect::<Vec<_>>(),
            Vec::<char>::new(),
            "{err:?}"
        );
        for line in err.lines().filter(|line| line.starts_with("  esc")) {
            let (name, reason) = line
                .trim_start()
                .split_once(": ")
                .unwrap_or_else(|| panic!("unexpected line: {line:?}"));
            assert!(name.chars().count() <= MAX_ECHO_CHARS + 3, "{line}");
            assert!(reason.chars().count() <= MAX_ECHO_CHARS + 3, "{line}");
            assert!(name.ends_with("...") && reason.ends_with("..."), "{line}");
        }

        // At most MAX_EXCLUSION_LINES lines, then a summary of the remainder.
        let many: Vec<_> = (0..12)
            .map(|index| exclusion(&format!("tool{index:02}"), "unsupported schema construct"))
            .collect();
        let probe = FakeProbe {
            discovery: Some(Ok(0)),
            exclusions: many,
            ..FakeProbe::default()
        };
        let (code, out, err) = run_cmd(&["test", "docs"], &env, &probe);
        assert_eq!(code, 0, "{err}");
        assert_eq!(out, "docs: ok (0 tools discovered)\n");
        assert!(err.contains("excluded 12 tools during discovery:"), "{err}");
        assert_eq!(
            err.lines()
                .filter(|line| line.starts_with("  tool"))
                .count(),
            MAX_EXCLUSION_LINES
        );
        assert!(err.contains("  ... and 4 more excluded"), "{err}");
    }

    #[test]
    fn test_requires_eligible_entry_and_never_probes_blocked_servers() {
        let temp = tempfile::tempdir().unwrap();
        let env = FakeEnv::temp(temp.path());
        let setup = FakeProbe::default();
        assert_eq!(
            run_cmd(
                &["add", "local", "--disabled", "--", "/bin/x"],
                &env,
                &setup
            )
            .0,
            0
        );
        assert_eq!(
            run_cmd(
                &[
                    "add",
                    "gated",
                    "--url",
                    "https://docs.example.org/mcp",
                    "--bearer-env",
                    "MISSING_TOKEN"
                ],
                &env,
                &setup
            )
            .0,
            0
        );

        let probe = FakeProbe::default();
        let (code, out, err) = run_cmd(&["test", "local"], &env, &probe);
        assert_eq!(code, 1);
        assert!(out.is_empty());
        assert!(err.contains("disabled"));
        assert_eq!(probe.calls.get(), 0);

        let (code, out, err) = run_cmd(&["test", "gated"], &env, &probe);
        assert_eq!(code, 1);
        assert!(out.is_empty());
        assert!(err.contains("missing credential"));
        assert!(err.contains("MISSING_TOKEN"));
        assert_eq!(probe.calls.get(), 0);

        let (code, _, err) = run_cmd(&["test", "absent"], &env, &probe);
        assert_eq!(code, 1);
        assert!(err.contains("absent"));
        assert_eq!(probe.calls.get(), 0);
    }

    #[test]
    fn invalid_file_data_is_a_failure_not_usage() {
        let temp = tempfile::tempdir().unwrap();
        let env = FakeEnv::temp(temp.path());
        let path = store_path(&env);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            &path,
            "version = 2\n[servers.x]\ntransport = \"stdio\"\ncommand = \"/bin/x\"\n",
        )
        .unwrap();
        let probe = FakeProbe::default();
        let (code, out, err) = run_cmd(&["list"], &env, &probe);
        assert_eq!(code, 1);
        assert!(out.is_empty());
        assert!(err.starts_with("nexi mcp: "));
    }

    #[test]
    fn add_parses_stored_oauth_and_stdio_marker() {
        let Parsed::Add(args) = parse(&os(&[
            "add",
            "docs",
            "--url",
            "https://docs.example.org/mcp",
            "--stored",
        ]))
        .unwrap() else {
            panic!("expected add");
        };
        assert_eq!(args.server.auth_kind(), "stored");
        assert!(matches!(args.server.http().unwrap().auth, Auth::Stored));

        let Parsed::Add(args) = parse(&os(&[
            "add",
            "docs",
            "--url",
            "https://docs.example.org/mcp",
            "--oauth",
        ]))
        .unwrap() else {
            panic!("expected add");
        };
        assert_eq!(args.server.auth_kind(), "oauth");
        assert_eq!(args.server.http().unwrap().auth.client_id(), None);

        let Parsed::Add(args) = parse(&os(&[
            "add",
            "docs",
            "--url=https://docs.example.org/mcp",
            "--oauth",
            "--client-id=public-client",
        ]))
        .unwrap() else {
            panic!("expected add");
        };
        assert_eq!(
            args.server.http().unwrap().auth.client_id(),
            Some("public-client")
        );

        let Parsed::Add(args) = parse(&os(&[
            "add",
            "local",
            "--env",
            "APP_KEY=@stored",
            "--",
            "/bin/x",
        ]))
        .unwrap() else {
            panic!("expected add");
        };
        assert_eq!(
            args.server
                .stdio()
                .unwrap()
                .env
                .get("APP_KEY")
                .map(String::as_str),
            Some("@stored")
        );
    }

    #[test]
    fn auth_modes_reject_conflicts_and_non_oauth_client_id() {
        let cases: &[(&[&str], &str)] = &[
            (
                &[
                    "add",
                    "docs",
                    "--url",
                    "https://docs.example.org/mcp",
                    "--stored",
                    "--oauth",
                ],
                "only one of",
            ),
            (
                &[
                    "add",
                    "docs",
                    "--url",
                    "https://docs.example.org/mcp",
                    "--bearer-env",
                    "TOKEN",
                    "--stored",
                ],
                "only one of",
            ),
            (
                &[
                    "add",
                    "docs",
                    "--url",
                    "https://docs.example.org/mcp",
                    "--stored",
                    "--client-id",
                    "abc",
                ],
                "only to --oauth",
            ),
            (
                &[
                    "add",
                    "docs",
                    "--url",
                    "https://docs.example.org/mcp",
                    "--client-id",
                    "abc",
                ],
                "only to --oauth",
            ),
            (
                &[
                    "add",
                    "docs",
                    "--url",
                    "https://docs.example.org/mcp",
                    "--oauth",
                    "--client-id",
                    "has space",
                ],
                "client_id",
            ),
            (
                &["add", "local", "--stored", "--", "/bin/x"],
                "HTTP servers",
            ),
            (&["add", "local", "--oauth", "--", "/bin/x"], "HTTP servers"),
            (
                &["add", "local", "--client-id", "abc", "--", "/bin/x"],
                "HTTP servers",
            ),
            (
                &["add", "docs", "--url", "http://127.0.0.1:9/mcp", "--stored"],
                "anonymous access",
            ),
            (&["auth", "docs", "--stored", "--oauth"], "only one of"),
            (
                &["auth", "docs", "--client-id", "abc", "--stored"],
                "only to --oauth",
            ),
            (
                &["auth", "docs", "--oauth", "--client-id", "a b"],
                "client_id",
            ),
            (&["auth", "docs", "--stored", "--stored"], "only once"),
        ];
        for (args, expected) in cases {
            let error = parse(&os(args)).unwrap_err();
            assert!(matches!(error, CliError::Usage(_)), "{args:?}");
            assert!(
                error.message().contains(expected),
                "{args:?}: {} !~ {expected}",
                error.message()
            );
        }
    }

    #[test]
    fn stored_and_oauth_auth_round_trip_through_the_store_only() {
        let temp = tempfile::tempdir().unwrap();
        let env = FakeEnv::temp(temp.path());
        let probe = FakeProbe::default();
        assert_eq!(
            run_cmd(
                &["add", "docs", "--url", "https://docs.example.org/mcp"],
                &env,
                &probe
            )
            .0,
            0
        );
        assert_eq!(
            run_cmd(
                &["auth", "docs", "--oauth", "--client-id", "cid"],
                &env,
                &probe
            )
            .0,
            0
        );
        let text = std::fs::read_to_string(store_path(&env)).unwrap();
        assert!(text.contains("kind = \"oauth\""), "{text}");
        assert!(text.contains("client_id = \"cid\""), "{text}");
        assert_eq!(run_cmd(&["auth", "docs", "--stored"], &env, &probe).0, 0);
        let text = std::fs::read_to_string(store_path(&env)).unwrap();
        assert!(text.contains("kind = \"stored\""), "{text}");
        assert!(!text.contains("client_id"), "{text}");
        assert_eq!(run_cmd(&["auth", "docs", "--none"], &env, &probe).0, 0);
        let text = std::fs::read_to_string(store_path(&env)).unwrap();
        assert!(text.contains("kind = \"none\""), "{text}");
    }

    #[test]
    fn stdio_stored_marker_is_written_without_a_secret_and_shown_disabled() {
        let temp = tempfile::tempdir().unwrap();
        let env = FakeEnv::temp(temp.path());
        let probe = FakeProbe::default();
        let (code, _, err) = run_cmd(
            &[
                "add",
                "local",
                "--disabled",
                "--env",
                "APP_KEY=@stored",
                "--",
                "/bin/x",
            ],
            &env,
            &probe,
        );
        assert_eq!(code, 0, "{err}");
        let text = std::fs::read_to_string(store_path(&env)).unwrap();
        assert!(text.contains("@stored"), "{text}");
        let (code, out, err) = run_cmd(&["show", "local"], &env, &probe);
        assert_eq!(code, 0, "{err}");
        assert!(out.contains("env: APP_KEY=@stored"), "{out}");
        assert!(out.contains("health: disabled"), "{out}");
    }

    #[test]
    fn login_and_logout_reject_inapplicable_entries_before_credentials() {
        let temp = tempfile::tempdir().unwrap();
        let env = FakeEnv::temp(temp.path());
        let probe = FakeProbe::default();
        for args in [
            vec!["add", "anonymous", "--url", "https://a.example/mcp"],
            vec![
                "add",
                "gated",
                "--url",
                "https://b.example/mcp",
                "--bearer-env",
                "TOKEN",
            ],
            vec![
                "add",
                "stored",
                "--url",
                "https://c.example/mcp",
                "--stored",
            ],
            vec!["add", "oauth", "--url", "https://d.example/mcp", "--oauth"],
            vec!["add", "local", "--", "/bin/x"],
            vec!["add", "one", "--env", "A=@stored", "--", "/bin/x"],
            vec![
                "add",
                "many",
                "--env",
                "A=@stored",
                "--env",
                "B=@stored",
                "--",
                "/bin/x",
            ],
            vec![
                "add",
                "mixed",
                "--env",
                "A=@stored",
                "--env",
                "B=HOST_VAR",
                "--",
                "/bin/x",
            ],
        ] {
            assert_eq!(run_cmd(&args, &env, &probe).0, 0, "{args:?}");
        }

        let (code, out, err) = run_cmd(&["login", "ghost"], &env, &probe);
        assert_eq!(code, 1);
        assert!(out.is_empty());
        assert!(err.contains("ghost"), "{err}");

        let (code, _, err) = run_cmd(&["logout", "ghost"], &env, &probe);
        assert_eq!(code, 1);
        assert!(err.contains("ghost"), "{err}");

        for (name, needle) in [("anonymous", "stored or oauth"), ("gated", "bearer-env")] {
            let (code, _, err) = run_cmd(&["login", name], &env, &probe);
            assert_eq!(code, 2, "{name}: {err}");
            assert!(err.contains(needle), "{name}: {err}");
        }
        let (code, _, err) = run_cmd(&["login", "stored", "--child", "APP_KEY"], &env, &probe);
        assert_eq!(code, 2);
        assert!(err.contains("--child"), "{err}");
        let (code, _, err) = run_cmd(&["login", "oauth", "--token-stdin"], &env, &probe);
        assert_eq!(code, 2);
        assert!(err.contains("--token-stdin"), "{err}");

        let (code, _, err) = run_cmd(&["login", "local"], &env, &probe);
        assert_eq!(code, 1);
        assert!(err.contains("@stored"), "{err}");
        let (code, _, err) = run_cmd(&["login", "many"], &env, &probe);
        assert_eq!(code, 2);
        assert!(err.contains("A") && err.contains("B"), "{err}");
        let (code, _, err) = run_cmd(&["login", "many", "--child", "C"], &env, &probe);
        assert_eq!(code, 2);
        assert!(err.contains("C"), "{err}");
        let (code, _, err) = run_cmd(&["login", "mixed", "--child", "B"], &env, &probe);
        assert_eq!(code, 2);
        assert!(err.contains("B") && err.contains("@stored"), "{err}");
    }

    #[test]
    fn stdin_token_parsing_strips_one_line_and_never_echoes() {
        assert_eq!(single_token_line(b"secret\n").unwrap(), "secret");
        assert_eq!(single_token_line(b"secret\r\n").unwrap(), "secret");
        assert_eq!(single_token_line(b"secret").unwrap(), "secret");
        assert_eq!(single_token_line(b"secret\n\n").unwrap(), "secret");
        let cases: [(&[u8], &str); 3] = [
            (b"first\nsecond\n", "exactly one line"),
            (b"tok\x00en", "NUL"),
            (&[0xff, b'\n'], "UTF-8"),
        ];
        for (input, needle) in cases {
            let error = single_token_line(input).unwrap_err();
            assert!(matches!(error, CliError::Usage(_)), "{input:?}");
            assert!(
                error.message().contains(needle),
                "{input:?}: {}",
                error.message()
            );
            assert!(
                !error.message().contains("tok"),
                "{input:?}: {}",
                error.message()
            );
            assert!(
                !error.message().contains("second"),
                "{input:?}: {}",
                error.message()
            );
        }
    }

    #[test]
    fn remove_purges_stored_stdio_secrets_before_deleting_the_entry() {
        let temp = tempfile::tempdir().unwrap();
        let env = FakeEnv::temp(temp.path());
        let probe = FakeProbe::default();
        assert_eq!(
            run_cmd(
                &["add", "local", "--env", "APP_KEY=@stored", "--", "/bin/x"],
                &env,
                &probe
            )
            .0,
            0
        );
        let path = store_path(&env);
        let snapshot = Store::new(path.clone()).load().unwrap();
        let stdio = snapshot.get("local").unwrap().stdio().unwrap().clone();
        let backend = crate::mcp::credentials::test_support::FakeBackend::new();
        let outcome = crate::mcp::credentials::test_support::with_fake_backend(
            std::sync::Arc::clone(&backend),
            || {
                crate::mcp::childkey::save("local", &stdio, "APP_KEY", "s3cret-value").unwrap();
                assert!(
                    backend
                        .snapshot()
                        .values()
                        .any(|value| value == "s3cret-value")
                );
                let outcome = run_cmd(&["remove", "local"], &env, &probe);
                assert!(backend.snapshot().is_empty(), "{:?}", backend.snapshot());
                outcome
            },
        );
        assert_eq!(outcome.0, 0, "{}", outcome.2);
        assert!(!std::fs::read_to_string(&path).unwrap().contains("local"));
    }

    #[test]
    fn remove_keeps_a_stored_stdio_entry_when_credentials_cannot_be_purged() {
        let temp = tempfile::tempdir().unwrap();
        let env = FakeEnv::temp(temp.path());
        let probe = FakeProbe::default();
        assert_eq!(
            run_cmd(
                &["add", "local", "--env", "APP_KEY=@stored", "--", "/bin/x"],
                &env,
                &probe
            )
            .0,
            0
        );
        let backend = crate::mcp::credentials::test_support::FakeBackend::unavailable(
            "session bus is not running",
        );
        let outcome = crate::mcp::credentials::test_support::with_fake_backend(backend, || {
            run_cmd(&["remove", "local"], &env, &probe)
        });
        assert_eq!(outcome.0, 1);
        assert!(outcome.1.is_empty());
        assert!(
            outcome.2.contains("credential store is unavailable"),
            "{}",
            outcome.2
        );
        let text = std::fs::read_to_string(store_path(&env)).unwrap();
        assert!(text.contains("local"), "{text}");
    }

    #[test]
    fn remove_without_stored_bindings_ignores_an_unavailable_store() {
        let temp = tempfile::tempdir().unwrap();
        let env = FakeEnv::temp(temp.path());
        let probe = FakeProbe::default();
        assert_eq!(
            run_cmd(&["add", "local", "--", "/bin/x"], &env, &probe).0,
            0
        );
        assert_eq!(
            run_cmd(
                &["add", "docs", "--url", "https://docs.example.org/mcp"],
                &env,
                &probe
            )
            .0,
            0
        );
        // An anonymous HTTP entry with no indexed credential needs no keyring.
        let removed_docs = run_cmd(&["remove", "docs"], &env, &probe);
        assert_eq!(removed_docs.0, 0, "{}", removed_docs.2);
        assert!(
            !std::fs::read_to_string(store_path(&env))
                .unwrap()
                .contains("docs")
        );
        // A stdio entry with no @stored binding still removes without a store.
        let backend = crate::mcp::credentials::test_support::FakeBackend::unavailable(
            "session bus is not running",
        );
        let removed_local =
            crate::mcp::credentials::test_support::with_fake_backend(backend, || {
                run_cmd(&["remove", "local"], &env, &probe)
            });
        assert_eq!(removed_local.0, 0, "{}", removed_local.2);
        assert_eq!(run_cmd(&["list"], &env, &probe).1, "");
    }

    fn index_id(name: &str) -> String {
        use std::fmt::Write as _;
        let mut material = Vec::with_capacity(64 + name.len());
        material.extend_from_slice(b"nexi.mcp.auth.index.v1\n");
        material.extend_from_slice(name.as_bytes());
        let digest = ring::digest::digest(&ring::digest::SHA256, &material);
        let mut id = String::with_capacity(64);
        for byte in digest.as_ref() {
            let _ = write!(id, "{byte:02x}");
        }
        id
    }

    fn seed_indexed_credential(env: &dyn Environment, name: &str, key: &str) {
        use std::os::unix::fs::PermissionsExt;
        let dir = store_path(env).parent().unwrap().join("mcp-auth");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        let state = dir.join("state.json");
        let text = format!(
            "{{\"v\":1,\"keys\":{{}},\"index\":{{\"{}\":[\"{}\"]}}}}",
            index_id(name),
            key
        );
        std::fs::write(&state, text).unwrap();
        std::fs::set_permissions(&state, std::fs::Permissions::from_mode(0o600)).unwrap();
    }

    #[test]
    fn http_remove_purges_indexed_credentials_before_deleting_the_entry() {
        let temp = tempfile::tempdir().unwrap();
        let env = FakeEnv::temp(temp.path());
        let probe = FakeProbe::default();
        assert_eq!(
            run_cmd(
                &[
                    "add",
                    "docs",
                    "--url",
                    "https://docs.example.org/mcp",
                    "--stored"
                ],
                &env,
                &probe
            )
            .0,
            0
        );
        let key = "mcp-auth/test-docs";
        seed_indexed_credential(&env, "docs", key);
        let backend = crate::mcp::credentials::test_support::FakeBackend::new();
        let outcome = crate::mcp::credentials::test_support::with_fake_backend(
            std::sync::Arc::clone(&backend),
            || {
                crate::mcp::credentials::set(key, "opaque-record").unwrap();
                assert!(backend.snapshot().contains_key(key));
                let outcome = run_cmd(&["remove", "docs"], &env, &probe);
                assert!(
                    !backend.snapshot().contains_key(key),
                    "credential survived remove: {:?}",
                    backend.snapshot()
                );
                outcome
            },
        );
        assert_eq!(outcome.0, 0, "{}", outcome.2);
        assert!(
            !std::fs::read_to_string(store_path(&env))
                .unwrap()
                .contains("docs")
        );
    }

    #[test]
    fn http_auth_change_purges_indexed_credentials_only_when_auth_differs() {
        let temp = tempfile::tempdir().unwrap();
        let env = FakeEnv::temp(temp.path());
        let probe = FakeProbe::default();
        assert_eq!(
            run_cmd(
                &[
                    "add",
                    "docs",
                    "--url",
                    "https://docs.example.org/mcp",
                    "--oauth",
                    "--client-id",
                    "first"
                ],
                &env,
                &probe
            )
            .0,
            0
        );
        let backend = crate::mcp::credentials::test_support::FakeBackend::new();
        let key = "mcp-auth/test-switch";
        let outcome = crate::mcp::credentials::test_support::with_fake_backend(
            std::sync::Arc::clone(&backend),
            || {
                seed_indexed_credential(&env, "docs", key);
                crate::mcp::credentials::set(key, "opaque-record").unwrap();
                let switched = run_cmd(&["auth", "docs", "--stored"], &env, &probe);
                assert!(
                    !backend.snapshot().contains_key(key),
                    "credential survived auth switch: {:?}",
                    backend.snapshot()
                );
                assert_eq!(switched.0, 0, "{}", switched.2);
                // Re-applying the same auth is a no-op and must keep new credentials.
                seed_indexed_credential(&env, "docs", key);
                crate::mcp::credentials::set(key, "opaque-record").unwrap();
                let unchanged = run_cmd(&["auth", "docs", "--stored"], &env, &probe);
                assert!(
                    backend.snapshot().contains_key(key),
                    "idempotent auth purged credentials: {:?}",
                    backend.snapshot()
                );
                (switched.0, unchanged.0)
            },
        );
        assert_eq!(outcome, (0, 0));
        let text = std::fs::read_to_string(store_path(&env)).unwrap();
        assert!(text.contains("kind = \"stored\""), "{text}");
    }

    #[test]
    fn http_purge_failure_leaves_the_entry_and_auth_unchanged() {
        let temp = tempfile::tempdir().unwrap();
        let env = FakeEnv::temp(temp.path());
        let probe = FakeProbe::default();
        assert_eq!(
            run_cmd(
                &[
                    "add",
                    "docs",
                    "--url",
                    "https://docs.example.org/mcp",
                    "--stored"
                ],
                &env,
                &probe
            )
            .0,
            0
        );
        let key = "mcp-auth/test-failure";
        seed_indexed_credential(&env, "docs", key);
        let backend = crate::mcp::credentials::test_support::FakeBackend::unavailable(
            "session bus is not running",
        );
        let (removed, switched) =
            crate::mcp::credentials::test_support::with_fake_backend(backend, || {
                let removed = run_cmd(&["remove", "docs"], &env, &probe);
                let switched = run_cmd(&["auth", "docs", "--oauth"], &env, &probe);
                (removed, switched)
            });
        assert_eq!(removed.0, 1);
        assert!(removed.1.is_empty());
        assert!(
            removed.2.contains("credential store is unavailable"),
            "{}",
            removed.2
        );
        assert_eq!(switched.0, 1);
        let text = std::fs::read_to_string(store_path(&env)).unwrap();
        assert!(text.contains("docs"), "remove lost the entry: {text}");
        assert!(
            text.contains("kind = \"stored\""),
            "auth changed despite purge failure: {text}"
        );
    }
}
