//! `nexi mcp` command surface (contract C1).
//!
//! Arguments are read as [`OsString`] and never shell-split or expanded:
//! everything after `--` stays literal argv, including empty strings and
//! option-looking tokens. Invalid UTF-8 is rejected without echoing it.
//! All validation and persistence goes through [`crate::mcp::store`], so the
//! CLI and the composer wizard share one store and one validation policy.

use crate::mcp::manager::ProbeExclusion;
use crate::mcp::store::{
    self, Auth, CredentialsStore, Error as StoreError, Http, Server, Snapshot, Stdio, Store,
    Transport,
};
#[cfg(unix)]
use rustix::termios::{self, LocalModes, OptionalActions, SpecialCodeIndex, Termios};
use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
#[cfg(unix)]
use std::fs::OpenOptions;
use std::io::{IsTerminal, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

struct Verb {
    name: &'static str,
    forms: &'static [&'static str],
    summary_args: &'static str,
    summary: &'static str,
    parse: fn(&str, &[OsString]) -> Result<Parsed, CliError>,
}

const VERBS: &[Verb] = &[
    Verb {
        name: "list",
        forms: &[""],
        summary_args: "",
        summary: "List configured servers (never starts a server)",
        parse: |_, args| match args {
            [] => Ok(Parsed::List),
            _ => Err(usage("list takes no arguments")),
        },
    },
    Verb {
        name: "show",
        forms: &[" NAME"],
        summary_args: " NAME",
        summary: "Show one server's safe configuration summary",
        parse: |verb, args| single_name(args, verb).map(Parsed::Show),
    },
    Verb {
        name: "add",
        forms: &[
            " NAME [--disabled] [--always-loaded] [--cwd DIR]
               [--env CHILD=SOURCE]... -- PROGRAM [ARG...]",
            " NAME [--disabled] [--always-loaded] --url URL [AUTH] [HEADER...]",
        ],
        summary_args: " NAME ...",
        summary: "Add a server. Choose exactly one transport:
                  -- PROGRAM [ARG...] or --url URL",
        parse: |_, args| parse_add(args),
    },
    Verb {
        name: "auth",
        forms: &[" NAME AUTH"],
        summary_args: " NAME ...",
        summary: "Set HTTP authentication to --bearer-env, --stored,
                  --oauth or --none",
        parse: |_, args| parse_auth(args),
    },
    Verb {
        name: "login",
        forms: &[" NAME [--token-stdin | --from-env VAR]
                 [--child CHILD] [--header HEADER] [--no-browser]"],
        summary_args: " NAME",
        summary: "Store a credential. Type it without echo at the prompt,
                  read one line with --token-stdin, or use --from-env VAR.
                  OAuth prints the browser URL and waits for the callback
                  or cancellation.",
        parse: |_, args| parse_login(args),
    },
    Verb {
        name: "logout",
        forms: &[" NAME"],
        summary_args: " NAME",
        summary: "Remove stored credentials but keep the server configured",
        parse: |verb, args| single_name(args, verb).map(Parsed::Logout),
    },
    Verb {
        name: "credentials",
        forms: &[" [--store auto|keyring|file]
                       [--path PATH | --default-path]"],
        summary_args: "",
        summary: "Show or configure where stored MCP credentials are kept",
        parse: |_, args| parse_credentials(args),
    },
    Verb {
        name: "enable",
        forms: &[" NAME"],
        summary_args: " NAME",
        summary: "Enable a server (repeating is a no-op)",
        parse: |verb, args| single_name(args, verb).map(Parsed::Enable),
    },
    Verb {
        name: "disable",
        forms: &[" NAME"],
        summary_args: " NAME",
        summary: "Disable a server (repeating is a no-op)",
        parse: |verb, args| single_name(args, verb).map(Parsed::Disable),
    },
    Verb {
        name: "remove",
        forms: &[" NAME [--force]"],
        summary_args: " NAME",
        summary: "Remove a server entry and its stored credentials",
        parse: |_, args| parse_remove(args),
    },
    Verb {
        name: "test",
        forms: &[" NAME"],
        summary_args: " NAME",
        summary: "Probe discovery only; prints the sanitized target first",
        parse: |verb, args| single_name(args, verb).map(Parsed::Test),
    },
];

fn write_help(out: &mut dyn Write) -> std::io::Result<()> {
    writeln!(
        out,
        "Manage MCP (Model Context Protocol) tool servers.\n\nUsage:"
    )?;
    for verb in VERBS {
        for form in verb.forms {
            writeln!(out, "  nexi mcp {}{form}", verb.name)?;
        }
    }
    writeln!(out, "  nexi mcp --help\n\nCommands:")?;
    for verb in VERBS {
        let label = format!("{}{}", verb.name, verb.summary_args);
        writeln!(out, "  {label:<16}{}", verb.summary)?;
    }
    out.write_all(
        b"
AUTH is one of:
  --bearer-env SOURCE [--auth-header NAME] [--auth-prefix PREFIX]
  --stored [--auth-header NAME] [--auth-prefix PREFIX]
  --oauth [--client-id ID] [--client-secret-env ENV] [--scope SCOPE]...
          [--callback-port PORT] [--login-timeout SECS]
  --none  (default for add)

HEADER options (HTTP only, repeatable in any combination):
  --header NAME=VALUE
  --header-env NAME=ENV_VAR
  --header-stored NAME

Options:
  --cwd DIR                 Server working directory (stdio only; absolute
                            path or ~/...)
  --env CHILD=SOURCE        Bind child variable to a parent variable or @stored
                            (stdio, repeatable; @stored is filled by login)
  --url URL                 Streamable HTTP endpoint
  --bearer-env SOURCE       Parent variable holding the HTTP auth credential
  --stored                  Keep the HTTP credential in the credential store
  --auth-header NAME        Custom header name for --bearer-env or --stored
  --auth-prefix PREFIX      Custom header prefix for --bearer-env or --stored
  --header NAME=VALUE       Literal HTTP header (repeatable, HTTP only)
  --header-env NAME=VAR     Read an HTTP header from an environment variable
                            (repeatable)
  --header-stored NAME      Store an HTTP header via login (repeatable,
                            HTTP only)
  --oauth                   Sign in with OAuth (HTTP only)
  --client-id ID            OAuth client id; omit for dynamic registration
  --client-secret-env ENV   Parent variable holding the OAuth client secret
  --scope SCOPE             OAuth scope to request (repeatable)
  --callback-port PORT      Fixed loopback port for OAuth callback (1-65535)
  --login-timeout SECS      OAuth login timeout in seconds (30-600)
  --none                    Anonymous HTTP access
  --disabled                Add the server disabled
  --always-loaded           Advertise server schemas directly (up to 64 KiB)
  --token-stdin             Read a stored secret as one line from standard input
  --from-env VAR            Read a stored secret from environment variable VAR
  --child CHILD             Stdio child variable to store (required with
                            multiple @stored bindings)
  --header HEADER           HTTP @stored header to store during login
  --no-browser              Do not open a browser during OAuth login
  --store MODE              Credential store mode: auto, keyring or file
  --path PATH               Custom credential file path (absolute or ~/...)
  --default-path            Reset credential file path to the default location
  --force                   Remove an entry even when the credential store
                            is unavailable
  --                        End option parsing; everything after is literal argv

Configuration:
  $XDG_CONFIG_HOME/nexi-agent/mcp.toml
  Default: ~/.config/nexi-agent/mcp.toml

Exit status: 0 success, 1 other failure, 2 usage error.
",
    )
}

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
    Credentials(CredentialsArgs),
    Enable(String),
    Disable(String),
    Remove(RemoveArgs),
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
    from_env: Option<String>,
    child: Option<String>,
    header: Option<String>,
    no_browser: bool,
}

#[derive(Debug)]
struct CredentialsArgs {
    store: Option<CredentialsStore>,
    path: Option<String>,
    default_path: bool,
}

#[derive(Debug)]
struct RemoveArgs {
    name: String,
    force: bool,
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

fn set_once(slot: &mut Option<String>, option: &str, value: String) -> Result<(), CliError> {
    if slot.is_some() {
        return Err(repeated(option));
    }
    *slot = Some(value);
    Ok(())
}

fn match_value_option(
    token: &str,
    args: &[OsString],
    index: &mut usize,
    option: &str,
) -> Result<Option<String>, CliError> {
    if token == option {
        Ok(Some(next_value(args, index, option)?))
    } else if let Some(value) = option_value(token, option) {
        Ok(Some(value.to_owned()))
    } else {
        Ok(None)
    }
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

fn has_header_ci(map: &BTreeMap<String, String>, name: &str) -> bool {
    map.keys().any(|key| key.eq_ignore_ascii_case(name))
}

fn insert_unique_header(
    target: &mut BTreeMap<String, String>,
    other: &BTreeMap<String, String>,
    name: String,
    value: String,
) -> Result<(), CliError> {
    if has_header_ci(target, &name) || has_header_ci(other, &name) {
        return Err(usage(format!("duplicate header: {}", display(&name))));
    }
    target.insert(name, value);
    Ok(())
}

#[derive(Default)]
struct AuthFlags {
    bearer_env: Option<String>,
    stored: bool,
    oauth: bool,
    none: bool,
    auth_header: Option<String>,
    auth_prefix: Option<String>,
    client_id: Option<String>,
    client_secret_env: Option<String>,
    scopes: Vec<String>,
    callback_port: Option<u16>,
    login_timeout: Option<u64>,
}

impl AuthFlags {
    fn try_consume(
        &mut self,
        token: &str,
        args: &[OsString],
        index: &mut usize,
    ) -> Result<bool, CliError> {
        if let Some(value) = match_value_option(token, args, index, "--bearer-env")? {
            set_once(&mut self.bearer_env, "--bearer-env", value)?;
        } else if token == "--stored" {
            if self.stored {
                return Err(repeated("--stored"));
            }
            self.stored = true;
        } else if token == "--oauth" {
            if self.oauth {
                return Err(repeated("--oauth"));
            }
            self.oauth = true;
        } else if token == "--none" {
            if self.none {
                return Err(repeated("--none"));
            }
            self.none = true;
        } else if let Some(value) = match_value_option(token, args, index, "--auth-header")? {
            set_once(&mut self.auth_header, "--auth-header", value)?;
        } else if let Some(value) = match_value_option(token, args, index, "--auth-prefix")? {
            set_once(&mut self.auth_prefix, "--auth-prefix", value)?;
        } else if let Some(value) = match_value_option(token, args, index, "--client-id")? {
            set_once(&mut self.client_id, "--client-id", value)?;
        } else if let Some(value) = match_value_option(token, args, index, "--client-secret-env")? {
            set_once(&mut self.client_secret_env, "--client-secret-env", value)?;
        } else if let Some(value) = match_value_option(token, args, index, "--scope")? {
            self.scopes.push(value);
        } else if let Some(value) = match_value_option(token, args, index, "--callback-port")? {
            if self.callback_port.is_some() {
                return Err(repeated("--callback-port"));
            }
            let port = value
                .parse::<u16>()
                .map_err(|_| usage("--callback-port must be an integer from 1 to 65535"))?;
            self.callback_port = Some(port);
        } else if let Some(value) = match_value_option(token, args, index, "--login-timeout")? {
            if self.login_timeout.is_some() {
                return Err(repeated("--login-timeout"));
            }
            let secs = value.parse::<u64>().map_err(|_| {
                usage("--login-timeout must be an integer number of seconds from 30 to 600")
            })?;
            self.login_timeout = Some(secs);
        } else {
            return Ok(false);
        }
        Ok(true)
    }

    fn reject_for_stdio(&self) -> Result<(), CliError> {
        if self.bearer_env.is_some() {
            return Err(usage("--bearer-env applies only to HTTP servers"));
        }
        if self.stored || self.oauth || self.none {
            return Err(usage(
                "--stored, --oauth and --none apply only to HTTP servers",
            ));
        }
        if self.auth_header.is_some() || self.auth_prefix.is_some() {
            return Err(usage(
                "--auth-header and --auth-prefix apply only to HTTP servers",
            ));
        }
        if self.client_id.is_some() {
            return Err(usage("--client-id applies only to HTTP servers"));
        }
        if self.client_secret_env.is_some()
            || !self.scopes.is_empty()
            || self.callback_port.is_some()
            || self.login_timeout.is_some()
        {
            return Err(usage("OAuth options apply only to HTTP servers"));
        }
        Ok(())
    }

    fn into_auth(self, require_mode: bool) -> Result<Auth, CliError> {
        let selected = usize::from(self.bearer_env.is_some())
            + usize::from(self.stored)
            + usize::from(self.oauth)
            + usize::from(self.none);
        if selected > 1 {
            return Err(usage(
                "auth accepts only one of --bearer-env, --stored, --oauth or --none",
            ));
        }
        let is_token_mode = self.bearer_env.is_some() || self.stored;
        if self.auth_header.is_some() && !is_token_mode {
            return Err(usage(
                "--auth-header applies only to --bearer-env or --stored",
            ));
        }
        if self.auth_prefix.is_some() && !is_token_mode {
            return Err(usage(
                "--auth-prefix applies only to --bearer-env or --stored",
            ));
        }
        if !self.oauth {
            if self.client_id.is_some() {
                return Err(usage("--client-id applies only to --oauth"));
            }
            if self.client_secret_env.is_some() {
                return Err(usage("--client-secret-env applies only to --oauth"));
            }
            if !self.scopes.is_empty() {
                return Err(usage("--scope applies only to --oauth"));
            }
            if self.callback_port.is_some() {
                return Err(usage("--callback-port applies only to --oauth"));
            }
            if self.login_timeout.is_some() {
                return Err(usage("--login-timeout applies only to --oauth"));
            }
        }
        if let Some(source) = self.bearer_env {
            Auth::new_bearer_env_with(
                &source,
                self.auth_header.as_deref(),
                self.auth_prefix.as_deref(),
            )
            .map_err(store_error)
        } else if self.stored {
            Auth::new_stored_with(self.auth_header.as_deref(), self.auth_prefix.as_deref())
                .map_err(store_error)
        } else if self.oauth {
            Auth::new_oauth_with(
                self.client_id.as_deref(),
                self.client_secret_env.as_deref(),
                self.scopes,
                self.callback_port,
                self.login_timeout,
            )
            .map_err(store_error)
        } else if self.none || !require_mode {
            Ok(Auth::None)
        } else {
            Err(usage(
                "auth requires --bearer-env SOURCE, --stored, --oauth or --none",
            ))
        }
    }
}

fn parse_add(args: &[OsString]) -> Result<Parsed, CliError> {
    let Some((name_arg, rest)) = args.split_first() else {
        return Err(usage("add requires a server name"));
    };
    let name = validate_name(utf8(name_arg, "server name")?)?;
    let mut disabled = false;
    let mut always_loaded = false;
    let mut cwd: Option<String> = None;
    let mut url: Option<String> = None;
    let mut auth_flags = AuthFlags::default();
    let mut headers: BTreeMap<String, String> = BTreeMap::new();
    let mut header_env: BTreeMap<String, String> = BTreeMap::new();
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
        } else if token == "--always-loaded" {
            if always_loaded {
                return Err(repeated("--always-loaded"));
            }
            always_loaded = true;
        } else if let Some(value) = match_value_option(token, rest, &mut index, "--cwd")? {
            set_once(&mut cwd, "--cwd", value)?;
        } else if let Some(value) = match_value_option(token, rest, &mut index, "--url")? {
            set_once(&mut url, "--url", value)?;
        } else if auth_flags.try_consume(token, rest, &mut index)? {
            // Consumed into auth_flags.
        } else if let Some(raw) = match_value_option(token, rest, &mut index, "--header")? {
            let Some((key, value)) = raw.split_once('=') else {
                return Err(usage("--header expects NAME=VALUE"));
            };
            insert_unique_header(&mut headers, &header_env, key.to_owned(), value.to_owned())?;
        } else if let Some(raw) = match_value_option(token, rest, &mut index, "--header-env")? {
            let Some((key, var)) = raw.split_once('=') else {
                return Err(usage("--header-env expects NAME=ENV_VAR"));
            };
            insert_unique_header(&mut header_env, &headers, key.to_owned(), var.to_owned())?;
        } else if let Some(key) = match_value_option(token, rest, &mut index, "--header-stored")? {
            insert_unique_header(
                &mut headers,
                &header_env,
                key,
                store::STORED_ENV_SOURCE.to_owned(),
            )?;
        } else if let Some(value) = match_value_option(token, rest, &mut index, "--env")? {
            mappings.push(value);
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
            if cwd.is_some() {
                return Err(usage("--cwd applies only to stdio servers"));
            }
            if !bindings.is_empty() {
                return Err(usage("--env applies only to stdio servers"));
            }
            let auth = auth_flags.into_auth(false)?;
            let http = Http::with_headers(url, auth, headers, header_env).map_err(store_error)?;
            let mut server = Server::with_enabled(Transport::Http(http), !disabled);
            server.always_loaded = always_loaded;
            server
        }
        (None, Some(mut program)) => {
            auth_flags.reject_for_stdio()?;
            if !headers.is_empty() || !header_env.is_empty() {
                return Err(usage(
                    "--header, --header-env and --header-stored apply only to HTTP servers",
                ));
            }
            if program.is_empty() {
                return Err(usage("add requires a PROGRAM after --"));
            }
            let command = program.remove(0);
            if command.is_empty() {
                return Err(usage("the PROGRAM after -- must not be empty"));
            }
            if let Some(ref dir) = cwd {
                store::validate_cwd(dir).map_err(store_error)?;
            }
            let mut server = Server::with_enabled(
                Transport::Stdio(Stdio {
                    command,
                    args: program,
                    env: bindings,
                    cwd,
                }),
                !disabled,
            );
            server.always_loaded = always_loaded;
            server
        }
    };
    Ok(Parsed::Add(AddArgs { name, server }))
}

fn parse_auth(args: &[OsString]) -> Result<Parsed, CliError> {
    let mut name: Option<String> = None;
    let mut auth_flags = AuthFlags::default();
    let mut index = 0;
    while index < args.len() {
        let token = utf8(&args[index], "argument")?;
        if auth_flags.try_consume(token, args, &mut index)? {
            // Consumed into auth_flags.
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
    let auth = auth_flags.into_auth(true)?;
    Ok(Parsed::Auth(AuthArgs { name, auth }))
}

fn parse_login(args: &[OsString]) -> Result<Parsed, CliError> {
    let mut name: Option<String> = None;
    let mut token_stdin = false;
    let mut from_env: Option<String> = None;
    let mut child: Option<String> = None;
    let mut header: Option<String> = None;
    let mut no_browser = false;
    let mut index = 0;
    while index < args.len() {
        let token = utf8(&args[index], "argument")?;
        if token == "--token-stdin" {
            if token_stdin {
                return Err(repeated("--token-stdin"));
            }
            token_stdin = true;
        } else if let Some(value) = match_value_option(token, args, &mut index, "--from-env")? {
            if from_env.is_some() {
                return Err(repeated("--from-env"));
            }
            store::validate_env_name(&value).map_err(store_error)?;
            from_env = Some(value);
        } else if let Some(value) = match_value_option(token, args, &mut index, "--child")? {
            if child.is_some() {
                return Err(repeated("--child"));
            }
            store::validate_env_name(&value).map_err(store_error)?;
            child = Some(value);
        } else if let Some(value) = match_value_option(token, args, &mut index, "--header")? {
            if header.is_some() {
                return Err(repeated("--header"));
            }
            store::validate_header_name(&value).map_err(usage)?;
            header = Some(value);
        } else if token == "--no-browser" {
            if no_browser {
                return Err(repeated("--no-browser"));
            }
            no_browser = true;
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
    if token_stdin && from_env.is_some() {
        return Err(usage(
            "--token-stdin and --from-env cannot be used together",
        ));
    }
    if child.is_some() && header.is_some() {
        return Err(usage("--child and --header cannot be used together"));
    }
    if no_browser && (token_stdin || from_env.is_some() || child.is_some() || header.is_some()) {
        return Err(usage("--no-browser applies only to OAuth login"));
    }
    Ok(Parsed::Login(LoginArgs {
        name,
        token_stdin,
        from_env,
        child,
        header,
        no_browser,
    }))
}

fn parse_credentials(args: &[OsString]) -> Result<Parsed, CliError> {
    let mut store: Option<CredentialsStore> = None;
    let mut path: Option<String> = None;
    let mut default_path = false;
    let mut index = 0;
    while index < args.len() {
        let token = utf8(&args[index], "argument")?;
        if let Some(value) = match_value_option(token, args, &mut index, "--store")? {
            if store.is_some() {
                return Err(repeated("--store"));
            }
            let parsed = CredentialsStore::parse(&value)
                .ok_or_else(|| usage("--store must be auto, keyring or file"))?;
            store = Some(parsed);
        } else if let Some(value) = match_value_option(token, args, &mut index, "--path")? {
            if path.is_some() {
                return Err(repeated("--path"));
            }
            store::validate_credentials_path(&value).map_err(store_error)?;
            path = Some(value);
        } else if token == "--default-path" {
            if default_path {
                return Err(repeated("--default-path"));
            }
            default_path = true;
        } else if token.starts_with('-') {
            return Err(usage(format!("unknown option: {}", display(token))));
        } else {
            return Err(usage("credentials accepts no positional arguments"));
        }
        index += 1;
    }
    if path.is_some() && default_path {
        return Err(usage("--path and --default-path cannot be used together"));
    }
    Ok(Parsed::Credentials(CredentialsArgs {
        store,
        path,
        default_path,
    }))
}

fn parse_remove(args: &[OsString]) -> Result<Parsed, CliError> {
    let mut name: Option<String> = None;
    let mut force = false;
    for raw in args {
        let token = utf8(raw, "argument")?;
        if token == "--force" {
            if force {
                return Err(repeated("--force"));
            }
            force = true;
        } else if token.starts_with('-') {
            return Err(usage(format!("unknown option: {}", display(token))));
        } else if name.is_some() {
            return Err(usage("remove accepts exactly one server name"));
        } else {
            name = Some(validate_name(token)?);
        }
    }
    let Some(name) = name else {
        return Err(usage("remove requires a server name"));
    };
    Ok(Parsed::Remove(RemoveArgs { name, force }))
}

fn parse(args: &[OsString]) -> Result<Parsed, CliError> {
    let Some((command, rest)) = args.split_first() else {
        return Err(usage("missing command; see nexi mcp --help"));
    };
    let command = utf8(command, "command")?;
    if matches!(command, "--help" | "-h") {
        return match rest {
            [] => Ok(Parsed::Help),
            _ => Err(usage("--help takes no arguments")),
        };
    }
    let verb = VERBS
        .iter()
        .find(|verb| verb.name == command)
        .ok_or_else(|| usage(format!("unknown command: {}", display(command))))?;
    (verb.parse)(verb.name, rest)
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

/// Whether this entry's primary auth health comes from the credential store
/// rather than the process environment alone.
fn uses_stored_credentials(server: &Server) -> bool {
    matches!(
        server.http().map(|http| &http.auth),
        Some(Auth::Stored { .. } | Auth::OAuth { .. })
    )
}

fn active_store_display(path: &Path) -> String {
    match crate::mcp::auth::active_store_label_at(path) {
        Ok(label) => label,
        Err(reason) => format!("unavailable ({reason})"),
    }
}

/// First stored HTTP header that blocks the entry, as (label, reason).
fn stored_header_block(path: &Path, name: &str, server: &Server) -> Option<(String, String)> {
    let http = server.http()?;
    for header in http.stored_header_names() {
        match crate::mcp::auth::header_status_at(path, name, server, header) {
            Ok(crate::mcp::auth::Status::SignedIn { .. }) => {}
            Ok(crate::mcp::auth::Status::Unavailable { reason }) | Err(reason) => {
                return Some(("credential store unavailable".to_owned(), reason));
            }
            Ok(_) => {
                return Some((
                    "missing credential".to_owned(),
                    format!("missing credential (header {header})"),
                ));
            }
        }
    }
    None
}

/// Safe health label shared by `list` and `show`. Disabled entries keep the
/// disabled label; stored/oauth entries ask the shared auth status (never a
/// secret value).
fn entry_label(path: &Path, name: &str, server: &Server, env: &dyn Environment) -> String {
    if !server.enabled {
        return "disabled".to_owned();
    }
    if uses_stored_credentials(server) {
        let status = crate::mcp::auth::status_at(path, name, server);
        if status.reason().is_some() {
            return status.label().to_owned();
        }
        let health = store::health(server, &|key| env.var(key));
        if health.reason().is_some() {
            return health.label().to_owned();
        }
        if let Some((label, _)) = stored_header_block(path, name, server) {
            return label;
        }
        return status.label().to_owned();
    }
    let health = store::health(server, &|key| env.var(key));
    if health.reason().is_some() {
        return health.label().to_owned();
    }
    if let Some((label, _)) = stored_header_block(path, name, server) {
        return label;
    }
    if let Some(stdio) = server.stdio()
        && let Some((label, _)) = stored_child_block(path, name, stdio)
    {
        return label;
    }
    health.label().to_owned()
}

/// First stored stdio child that blocks the entry, as (label, reason).
fn stored_child_block(path: &Path, name: &str, stdio: &Stdio) -> Option<(String, String)> {
    for child in crate::mcp::childkey::stored_children(&stdio.env) {
        match crate::mcp::childkey::status_at(path, name, stdio, &child) {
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
fn entry_reason(path: &Path, name: &str, server: &Server, env: &dyn Environment) -> Option<String> {
    if !server.enabled {
        return None;
    }
    if uses_stored_credentials(server)
        && let Some(reason) = crate::mcp::auth::status_at(path, name, server).reason()
    {
        return Some(reason);
    }
    let health = store::health(server, &|key| env.var(key));
    if let Some(reason) = health.reason() {
        return Some(reason);
    }
    if let Some((_, reason)) = stored_header_block(path, name, server) {
        return Some(reason);
    }
    if let Some(stdio) = server.stdio() {
        return stored_child_block(path, name, stdio).map(|(_, reason)| reason);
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
    path: &Path,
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
                entry_label(path, name, server, env),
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
    path: &Path,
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
        format!("credentials_store: {}", active_store_display(path)),
    ];
    if let Some(http) = server.http() {
        lines.push(format!("endpoint: {}", http.url));
        if let Some((header, prefix)) = http.auth.effective_header()
            && matches!(http.auth, Auth::BearerEnv { .. } | Auth::Stored { .. })
            && (!header.eq_ignore_ascii_case("authorization") || prefix != "Bearer ")
        {
            lines.push(format!("auth_header: {header}"));
            let prefix_display = if prefix.is_empty() { "(none)" } else { prefix };
            lines.push(format!("auth_prefix: {prefix_display}"));
        }
        if let Some(client_id) = http.auth.client_id() {
            lines.push(format!("client_id: {}", display(client_id)));
        }
        if let Some(secret_env) = http.auth.client_secret_env() {
            lines.push(format!("client_secret_env: {secret_env}"));
        }
        if !http.auth.scopes().is_empty() {
            lines.push(format!("scopes: {}", http.auth.scopes().join(" ")));
        }
        if let Some(port) = http.auth.callback_port() {
            lines.push(format!("callback_port: {port}"));
        }
        if let Some(timeout) = http.auth.login_timeout_secs() {
            lines.push(format!("login_timeout_secs: {timeout}"));
        }
        if server.enabled
            && matches!(http.auth, Auth::OAuth { .. })
            && let Ok(Some(summary)) = crate::mcp::auth::session_summary_at(path, name, server)
        {
            lines.push(format!("oauth_issuer: {}", summary.issuer));
            let granted = if summary.scopes.is_empty() {
                "none".to_owned()
            } else {
                summary.scopes.join(" ")
            };
            lines.push(format!("oauth_scopes: {granted}"));
            if let Some(expires_at) = summary.expires_at {
                lines.push(format!("oauth_expires_at: {expires_at}"));
            }
        }
        if !http.headers.is_empty() {
            let formatted: Vec<String> = http
                .headers
                .iter()
                .map(|(header, value)| {
                    if store::is_stored_env_source(value) {
                        if !server.enabled {
                            format!("{header}=(stored)")
                        } else {
                            let state = match crate::mcp::auth::header_status_at(
                                path, name, server, header,
                            ) {
                                Ok(crate::mcp::auth::Status::SignedIn { .. }) => "present",
                                Ok(crate::mcp::auth::Status::Unavailable { .. }) | Err(_) => {
                                    "unavailable"
                                }
                                Ok(_) => "missing",
                            };
                            format!("{header}=(stored: {state})")
                        }
                    } else {
                        format!("{header}=(set)")
                    }
                })
                .collect();
            lines.push(format!("headers: {}", formatted.join(", ")));
        }
        if !http.header_env.is_empty() {
            let formatted: Vec<String> = http
                .header_env
                .iter()
                .map(|(header, var)| format!("{header}={var}"))
                .collect();
            lines.push(format!("header_env: {}", formatted.join(", ")));
        }
    }
    if let Some(stdio) = server.stdio() {
        if let Some(cwd) = &stdio.cwd {
            lines.push(format!("cwd: {cwd}"));
        }
        let bindings: Vec<String> = stdio
            .env
            .iter()
            .map(|(child, source)| {
                if server.enabled && store::is_stored_env_source(source) {
                    let state = match crate::mcp::childkey::status_at(path, name, stdio, child) {
                        crate::mcp::childkey::StoredStatus::Present => "present",
                        crate::mcp::childkey::StoredStatus::Missing => "missing",
                        crate::mcp::childkey::StoredStatus::Invalid => "invalid",
                        crate::mcp::childkey::StoredStatus::Unavailable => "unavailable",
                    };
                    format!("{child}={source} ({state})")
                } else {
                    format!("{child}={source}")
                }
            })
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
    if server.always_loaded {
        lines.push("always_loaded: true".to_owned());
    }
    lines.push(format!("health: {}", entry_label(path, name, server, env)));
    for line in lines {
        writeln!(out, "{line}").map_err(io_failure)?;
    }
    Ok(())
}

fn should_purge_auth(old: &Auth, new: &Auth) -> bool {
    let old_header = old.header_name().map(str::to_ascii_lowercase);
    let new_header = new.header_name().map(str::to_ascii_lowercase);
    old.kind() != new.kind() || old.client_id() != new.client_id() || old_header != new_header
}

fn run_credentials(
    args: &CredentialsArgs,
    env: &dyn Environment,
    out: &mut dyn Write,
) -> Result<(), CliError> {
    let path = config_path(env)?;
    let store = Store::new(path.clone());
    let current = store.load().map_err(store_error)?;
    let snapshot = if args.store.is_none() && args.path.is_none() && !args.default_path {
        current
    } else {
        let mode = args.store.unwrap_or(current.credentials_store());
        let next_path = if args.default_path {
            None
        } else if let Some(custom) = &args.path {
            Some(custom.clone())
        } else {
            current.credentials_path().map(str::to_owned)
        };
        store
            .set_credentials_store(mode, next_path)
            .map_err(store_error)?
    };
    writeln!(
        out,
        "credentials_store: {}",
        snapshot.credentials_store().as_str()
    )
    .map_err(io_failure)?;
    writeln!(
        out,
        "credentials_path: {}",
        snapshot.credentials_path().unwrap_or("default")
    )
    .map_err(io_failure)?;
    writeln!(out, "active: {}", active_store_display(&path)).map_err(io_failure)?;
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
            write_help(out).map_err(io_failure)?;
            Ok(())
        }
        Parsed::List => {
            let path = config_path(env)?;
            let snapshot = Store::new(path.clone()).load().map_err(store_error)?;
            write_list(&path, &snapshot, env, out)
        }
        Parsed::Show(name) => {
            let path = config_path(env)?;
            let snapshot = Store::new(path.clone()).load().map_err(store_error)?;
            let server = snapshot
                .get(&name)
                .ok_or_else(|| failure(format!("no MCP server named '{name}'")))?;
            write_show(&path, &name, server, env, out)
        }
        Parsed::Add(args) => {
            open_store(env)?
                .add(&args.name, args.server)
                .map_err(store_error)?;
            Ok(())
        }
        Parsed::Auth(args) => {
            let path = config_path(env)?;
            let store = Store::new(path.clone());
            let snapshot = store.load().map_err(store_error)?;
            if let Some(http) = snapshot.get(&args.name).and_then(|server| server.http()) {
                // Validate against the existing headers before purging so a
                // conflicting auth header leaves stored credentials intact.
                Http::with_headers(
                    http.url.clone(),
                    args.auth.clone(),
                    http.headers.clone(),
                    http.header_env.clone(),
                )
                .map_err(store_error)?;
                if should_purge_auth(&http.auth, &args.auth) {
                    crate::mcp::auth::purge_at(&path, &args.name).map_err(failure)?;
                }
            }
            store.set_auth(&args.name, args.auth).map_err(store_error)?;
            Ok(())
        }
        Parsed::Login(args) => run_login(&args, env, out, err),
        Parsed::Logout(name) => run_logout(&name, env, out),
        Parsed::Credentials(args) => run_credentials(&args, env, out),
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
        Parsed::Remove(args) => run_remove(&args, env, err),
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
    let path = config_path(env)?;
    let snapshot = Store::new(path.clone()).load().map_err(store_error)?;
    let server = snapshot
        .get(name)
        .ok_or_else(|| failure(format!("no MCP server named '{name}'")))?;
    if !server.enabled {
        return Err(failure(format!(
            "test requires an enabled server; '{name}' is disabled"
        )));
    }
    if let Some(reason) = entry_reason(&path, name, server, env) {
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
fn purge_stdio_entry(
    path: &Path,
    name: &str,
    server: &Server,
    force: bool,
    err: &mut dyn Write,
) -> Result<usize, CliError> {
    let has_bindings = server
        .stdio()
        .is_some_and(|stdio| !crate::mcp::childkey::stored_children(&stdio.env).is_empty());
    match crate::mcp::childkey::purge_at(path, name) {
        Ok(removed) => Ok(removed),
        Err(error) => {
            let unavailable = matches!(&error, crate::mcp::childkey::ChildKeyError::Unavailable(_))
                || crate::mcp::credentials::is_unavailable_error(&error.to_string());
            if !has_bindings && unavailable {
                Ok(0)
            } else if force && unavailable {
                warn_forced_remove(name, err)?;
                Ok(0)
            } else {
                Err(childkey_error(error))
            }
        }
    }
}

fn warn_forced_remove(name: &str, err: &mut dyn Write) -> Result<(), CliError> {
    writeln!(
        err,
        "warning: credential store is unavailable; removing '{name}' anyway (stored credentials may remain in the unavailable store)"
    )
    .map_err(io_failure)
}

fn run_remove(
    args: &RemoveArgs,
    env: &dyn Environment,
    err: &mut dyn Write,
) -> Result<(), CliError> {
    let path = config_path(env)?;
    let store = Store::new(path.clone());
    let snapshot = store.load().map_err(store_error)?;
    let server = snapshot
        .get(&args.name)
        .ok_or_else(|| failure(format!("no MCP server named '{}'", args.name)))?;
    if server.stdio().is_some() {
        purge_stdio_entry(&path, &args.name, server, args.force, err)?;
    } else if let Err(message) = crate::mcp::auth::purge_at(&path, &args.name) {
        if args.force && crate::mcp::credentials::is_unavailable_error(&message) {
            warn_forced_remove(&args.name, err)?;
        } else {
            return Err(failure(message));
        }
    }
    store.remove(&args.name).map_err(store_error)?;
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
#[cfg(unix)]
struct EchoRestore {
    tty: std::fs::File,
    original: Termios,
}

#[cfg(unix)]
impl Drop for EchoRestore {
    fn drop(&mut self) {
        let _ = termios::tcsetattr(&self.tty, OptionalActions::Now, &self.original);
    }
}

fn tty_prompt_unavailable() -> CliError {
    usage("interactive login needs a terminal; use --token-stdin or --from-env for automation")
}

/// Prompt for one secret on the controlling terminal with echo and canonical
/// processing disabled. Ctrl+C, Ctrl+D or Escape cancels and always restores
/// the terminal before returning. Nothing typed is echoed or logged.
fn read_tty_secret(prompt: &str) -> Result<String, CliError> {
    if !std::io::stdin().is_terminal() {
        return Err(tty_prompt_unavailable());
    }
    #[cfg(unix)]
    let mut guard = {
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
        EchoRestore { tty, original }
    };
    #[cfg(windows)]
    let mut guard = crate::windows::SecretInput::new().map_err(|_| tty_prompt_unavailable())?;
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

fn read_env_secret(env: &dyn Environment, var: &str) -> Result<String, CliError> {
    let Some(raw) = env.var(var) else {
        return Err(usage(format!("environment variable {var} is not set")));
    };
    let value = raw
        .to_str()
        .ok_or_else(|| usage(format!("environment variable {var} is not valid UTF-8")))?;
    if value.as_bytes().contains(&0) {
        return Err(usage(format!(
            "environment variable {var} must not contain NUL bytes"
        )));
    }
    if value.len() > MAX_TOKEN_INPUT_BYTES {
        return Err(usage(format!("environment variable {var} is too long")));
    }
    if value.bytes().any(|byte| byte == b'\n' || byte == b'\r') {
        return Err(usage(format!(
            "environment variable {var} must not contain line breaks"
        )));
    }
    if value
        .trim_matches(|ch: char| ch.is_ascii_whitespace())
        .is_empty()
    {
        return Err(usage(format!("environment variable {var} is empty")));
    }
    Ok(value.to_owned())
}

fn acquire_secret(
    args: &LoginArgs,
    env: &dyn Environment,
    prompt: &str,
) -> Result<String, CliError> {
    if let Some(var) = &args.from_env {
        read_env_secret(env, var)
    } else if args.token_stdin {
        read_stdin_token()
    } else {
        read_tty_secret(prompt)
    }
}

fn store_header_login(
    path: &Path,
    server: &Server,
    configured: &str,
    args: &LoginArgs,
    env: &dyn Environment,
    out: &mut dyn Write,
) -> Result<(), CliError> {
    let prompt = format!("Secret for header {configured} on '{}': ", args.name);
    let value = acquire_secret(args, env, &prompt)?;
    if let Some(var) = &args.from_env {
        let trimmed = value.trim_matches(|ch: char| ch.is_ascii_whitespace());
        if !store::header_value_usable(trimmed) {
            return Err(usage(format!(
                "environment variable {var} contains an invalid header value"
            )));
        }
    }
    crate::mcp::auth::login_header_at(path, &args.name, server, configured, &value)
        .map_err(failure)?;
    writeln!(
        out,
        "stored credential for header {configured} on {}",
        args.name
    )
    .map_err(io_failure)?;
    Ok(())
}

fn run_login(
    args: &LoginArgs,
    env: &dyn Environment,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> Result<(), CliError> {
    let path = config_path(env)?;
    let snapshot = Store::new(path.clone()).load().map_err(store_error)?;
    let server = snapshot
        .get(&args.name)
        .ok_or_else(|| failure(format!("no MCP server named '{}'", args.name)))?;
    if let Some(stdio) = server.stdio() {
        if args.header.is_some() {
            return Err(usage("--header applies only to HTTP servers"));
        }
        if args.no_browser {
            return Err(usage("--no-browser applies only to OAuth login"));
        }
        let child = crate::mcp::childkey::target_child(&stdio.env, args.child.as_deref())
            .map_err(childkey_error)?;
        let prompt = format!("Secret for {child} on '{}': ", args.name);
        let secret = acquire_secret(args, env, &prompt)?;
        if let Some(var) = &args.from_env
            && secret.len() > store::MAX_SECRET_BYTES
        {
            return Err(usage(format!(
                "environment variable {var} exceeds the maximum credential size"
            )));
        }
        crate::mcp::childkey::save_at(&path, &args.name, stdio, &child, &secret)
            .map_err(childkey_error)?;
        writeln!(out, "stored credential for {child} on {}", args.name).map_err(io_failure)?;
        return Ok(());
    }
    if args.child.is_some() {
        return Err(usage("--child applies only to stdio servers"));
    }
    let Some(http) = server.http() else {
        return Err(failure(format!("no MCP server named '{}'", args.name)));
    };
    if let Some(requested) = &args.header {
        if args.no_browser {
            return Err(usage("--no-browser applies only to OAuth login"));
        }
        let Some((configured, binding)) = http
            .headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(requested))
        else {
            return Err(usage(format!(
                "header '{}' is not configured on {}",
                display(requested),
                args.name
            )));
        };
        if !store::is_stored_env_source(binding) {
            return Err(usage(format!(
                "header '{configured}' on {} is not set to @stored",
                args.name
            )));
        }
        return store_header_login(&path, server, configured, args, env, out);
    }
    match &http.auth {
        Auth::Stored { .. } => {
            if args.no_browser {
                return Err(usage("--no-browser applies only to OAuth login"));
            }
            // Reject an absent terminal or malformed stdin/env input before
            // touching the credential store; the review still precedes the
            // hidden prompt so a concurrent edit cannot rebind the typed token.
            let pending = if let Some(var) = &args.from_env {
                let value = read_env_secret(env, var)?;
                let trimmed = value.trim_matches(|ch: char| ch.is_ascii_whitespace());
                if !store::auth_value_usable(trimmed, http.auth.header_prefix()) {
                    return Err(usage(format!(
                        "environment variable {var} contains an invalid credential"
                    )));
                }
                Some(value)
            } else if args.token_stdin {
                Some(read_stdin_token()?)
            } else {
                if !std::io::stdin().is_terminal() {
                    return Err(tty_prompt_unavailable());
                }
                None
            };
            let reviewed = crate::mcp::auth::review_at(&path, &args.name).map_err(failure)?;
            let prompt = format!("Token for '{}': ", args.name);
            let token = match pending {
                Some(token) => token,
                None => read_tty_secret(&prompt)?,
            };
            let cancel = AtomicBool::new(false);
            crate::mcp::auth::login_stored_at(&path, &reviewed, token, &cancel).map_err(failure)?;
            writeln!(out, "signed in to {}", args.name).map_err(io_failure)?;
            Ok(())
        }
        Auth::OAuth { .. } => {
            if args.token_stdin {
                return Err(usage("--token-stdin applies only to stored credentials"));
            }
            if args.from_env.is_some() {
                return Err(usage("--from-env applies only to stored credentials"));
            }
            run_oauth_login(&path, &args.name, args.no_browser, out, err)
        }
        Auth::BearerEnv { .. } | Auth::None => {
            let stored_headers = http.stored_header_names();
            if let [configured] = stored_headers.as_slice() {
                if args.no_browser {
                    return Err(usage("--no-browser applies only to OAuth login"));
                }
                store_header_login(&path, server, configured, args, env, out)
            } else if stored_headers.len() > 1 {
                Err(usage(format!(
                    "{} has multiple @stored headers ({}); select one with --header HEADER",
                    args.name,
                    stored_headers.join(", ")
                )))
            } else if matches!(http.auth, Auth::BearerEnv { .. }) {
                Err(usage(format!(
                    "{} uses --bearer-env; login applies only to stored, oauth or @stored header authentication",
                    args.name
                )))
            } else {
                Err(usage(format!(
                    "{} does not use stored or oauth authentication",
                    args.name
                )))
            }
        }
    }
}

fn run_logout(name: &str, env: &dyn Environment, out: &mut dyn Write) -> Result<(), CliError> {
    let path = config_path(env)?;
    let snapshot = Store::new(path.clone()).load().map_err(store_error)?;
    let server = snapshot
        .get(name)
        .ok_or_else(|| failure(format!("no MCP server named '{name}'")))?;
    if let Some(stdio) = server.stdio() {
        let removed =
            crate::mcp::childkey::logout_at(&path, name, stdio).map_err(childkey_error)?;
        writeln!(out, "removed {removed} stored credentials for {name}").map_err(io_failure)?;
        return Ok(());
    }
    let report = crate::mcp::auth::logout_report_at(&path, name).map_err(failure)?;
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
                #[cfg(unix)]
                {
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
                }
                #[cfg(windows)]
                {
                    let Ok(mut interrupt) = tokio::signal::windows::ctrl_c() else {
                        return;
                    };
                    let _ = ready_tx.send(());
                    interrupt.recv().await;
                }
                cancel.store(true, Ordering::SeqCst);
            });
        });
    if spawned.is_ok() {
        let _ = ready_rx.recv_timeout(std::time::Duration::from_millis(500));
    }
}

fn spawn_manual_callback_reader(tx: std::sync::mpsc::Sender<String>, cancel: Arc<AtomicBool>) {
    let _ = std::thread::Builder::new()
        .name("nexi-mcp-callback".to_owned())
        .spawn(move || {
            use std::io::BufRead;
            let stdin = std::io::stdin();
            let mut line = String::new();
            while !cancel.load(Ordering::SeqCst) {
                line.clear();
                match stdin.lock().read_line(&mut line) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        let trimmed = line.trim();
                        if !trimmed.is_empty() && tx.send(trimmed.to_owned()).is_err() {
                            break;
                        }
                    }
                }
            }
        });
}

/// Run the shared OAuth login on this thread so every summary line is written
/// before the browser opens, while the watcher thread sets the cancel flag.
fn run_oauth_login(
    path: &Path,
    name: &str,
    no_browser: bool,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> Result<(), CliError> {
    // Bind the reviewed configuration before the browser flow starts.
    let reviewed = crate::mcp::auth::review_at(path, name).map_err(failure)?;
    let cancel = Arc::new(AtomicBool::new(false));
    spawn_signal_watcher(Arc::clone(&cancel));
    let (manual_tx, manual_rx) = std::sync::mpsc::channel::<String>();
    let mut manual_tx = Some(manual_tx);
    let params = crate::mcp::auth::OAuthLoginParams {
        open_browser: !no_browser,
        manual_callback: Some(manual_rx),
    };
    let mut on_event = |event: crate::mcp::oauth::LoginEvent| -> Result<(), String> {
        match event {
            crate::mcp::oauth::LoginEvent::Prompt(prompt) => {
                let scopes = if prompt.scopes.is_empty() {
                    "(none)".to_owned()
                } else {
                    prompt.scopes.join(" ")
                };
                let _ = writeln!(err, "Resource: {}", prompt.resource);
                let _ = writeln!(err, "Issuer: {}", prompt.issuer);
                let _ = writeln!(err, "Scopes: {scopes}");
                let _ = writeln!(err, "Authorization URL: {}", prompt.url);
                let _ = err.flush();
            }
            crate::mcp::oauth::LoginEvent::Browser { attempted, opened } => {
                if opened {
                    let _ = writeln!(err, "Opened browser to complete sign-in.");
                } else if attempted {
                    let _ = writeln!(
                        err,
                        "Could not open a browser automatically; open the authorization URL above."
                    );
                } else {
                    let _ = writeln!(
                        err,
                        "Browser launch skipped; open the authorization URL above."
                    );
                }
                let _ = writeln!(err, "Waiting for callback (press Ctrl+C to cancel)...");
                if !opened
                    && std::io::stdin().is_terminal()
                    && let Some(tx) = manual_tx.take()
                {
                    let _ = writeln!(err, "Or paste the full callback URL and press Enter:");
                    spawn_manual_callback_reader(tx, Arc::clone(&cancel));
                }
                let _ = err.flush();
            }
        }
        Ok(())
    };
    crate::mcp::auth::login_oauth_at(path, &reviewed, params, &mut on_event, cancel.as_ref())
        .map_err(failure)?;
    cancel.store(true, Ordering::SeqCst);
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
    fn target(&self, name: &str, server: &Server) -> Result<String, String> {
        if let Some(http) = server.http() {
            return crate::mcp::http::destination_http(http).map_err(|error| error.to_string());
        }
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
    use crate::mcp::private_temp as tempfile;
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
            matches!(parse(&os(&["remove", "docs"])).unwrap(), Parsed::Remove(args) if args.name == "docs" && !args.force)
        );
        assert!(
            matches!(parse(&os(&["remove", "--force", "docs"])).unwrap(), Parsed::Remove(args) if args.name == "docs" && args.force)
        );
        assert!(
            matches!(parse(&os(&["credentials"])).unwrap(), Parsed::Credentials(args) if args.store.is_none() && args.path.is_none() && !args.default_path)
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
            vec!["auth", "docs", "--none", "--none"],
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
        #[cfg(unix)]
        use std::os::unix::ffi::OsStringExt;
        #[cfg(unix)]
        let bad = OsString::from_vec(vec![b'd', b'o', b'c', 0xff, b's']);
        #[cfg(windows)]
        let bad = <OsString as std::os::windows::ffi::OsStringExt>::from_wide(&[
            100, 111, 99, 0xd800, 115,
        ]);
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
        let xdg = std::env::temp_dir().join("xdg/config");
        env.xdg = Some(xdg.clone().into_os_string());
        assert_eq!(store_path(&env), xdg.join("nexi-agent/mcp.toml"));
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
    fn help_lists_each_registered_usage_form_and_one_summary_per_verb() {
        let mut output = Vec::new();
        write_help(&mut output).unwrap();
        let help = String::from_utf8(output).unwrap();
        let (usage, commands) = help.split_once("\nCommands:\n").unwrap();
        let commands = commands.split_once("\n\n").unwrap().0;
        for verb in VERBS {
            let forms = usage
                .lines()
                .filter_map(|line| line.strip_prefix("  nexi mcp "));
            assert_eq!(
                forms
                    .filter(|form| form.split_whitespace().next() == Some(verb.name))
                    .count(),
                verb.forms.len()
            );
            let prefix = format!("  {} ", verb.name);
            assert_eq!(
                commands
                    .lines()
                    .filter(|line| line.starts_with(&prefix))
                    .count(),
                1
            );
        }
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
            "list",
            "show",
            "add",
            "auth",
            "login",
            "logout",
            "credentials",
            "enable",
            "disable",
            "remove",
            "test",
        ] {
            assert!(out.contains(verb), "missing verb {verb}");
        }
        for option in [
            "--bearer-env",
            "--stored",
            "--oauth",
            "--none",
            "--auth-header",
            "--auth-prefix",
            "--header",
            "--header-env",
            "--header-stored",
            "--client-id",
            "--client-secret-env",
            "--scope",
            "--callback-port",
            "--login-timeout",
            "--token-stdin",
            "--from-env",
            "--child",
            "--no-browser",
            "--store",
            "--path",
            "--default-path",
            "--force",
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
        assert!(matches!(
            args.server.http().unwrap().auth,
            Auth::Stored { .. }
        ));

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
                &["add", "docs", "--url", "http://example.com/mcp", "--stored"],
                "loopback",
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
                crate::mcp::childkey::save_at(&path, "local", &stdio, "APP_KEY", "s3cret-value")
                    .unwrap();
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
        #[cfg(unix)]
        use std::os::unix::fs::PermissionsExt;
        let dir = store_path(env).parent().unwrap().join("mcp-auth");
        std::fs::create_dir_all(&dir).unwrap();
        #[cfg(unix)]
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        let state = dir.join("state.json");
        let text = format!(
            "{{\"v\":1,\"keys\":{{}},\"index\":{{\"{}\":[\"{}\"]}}}}",
            index_id(name),
            key
        );
        std::fs::write(&state, text).unwrap();
        #[cfg(unix)]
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

    #[test]
    fn add_accepts_none_loopback_auth_custom_headers_and_oauth_options() {
        let Parsed::Add(none_args) = parse(&os(&[
            "add",
            "open",
            "--url",
            "https://open.example.org/mcp",
            "--none",
        ]))
        .unwrap() else {
            panic!("expected add");
        };
        assert_eq!(none_args.server.auth_kind(), "none");

        let Parsed::Add(loopback) = parse(&os(&[
            "add",
            "localhttp",
            "--url",
            "http://127.0.0.1:9000/mcp",
            "--stored",
            "--auth-header",
            "X-API-Key",
            "--auth-prefix=",
            "--header",
            "X-Tenant=acme-secret",
            "--header-env",
            "X-Region=REGION_VAR",
            "--header-stored",
            "X-Extra-Key",
        ]))
        .unwrap() else {
            panic!("expected add");
        };
        let http = loopback.server.http().unwrap();
        assert_eq!(http.auth.effective_header(), Some(("X-API-Key", "")));
        assert_eq!(
            http.headers.get("X-Tenant").map(String::as_str),
            Some("acme-secret")
        );
        assert_eq!(
            http.headers.get("X-Extra-Key").map(String::as_str),
            Some("@stored")
        );
        assert_eq!(
            http.header_env.get("X-Region").map(String::as_str),
            Some("REGION_VAR")
        );

        let Parsed::Add(oauth) = parse(&os(&[
            "add",
            "oauthsrv",
            "--url",
            "https://oauth.example.org/mcp",
            "--oauth",
            "--client-id",
            "cid-1",
            "--client-secret-env",
            "CID_SECRET",
            "--scope",
            "read",
            "--scope=write",
            "--callback-port",
            "43123",
            "--login-timeout",
            "120",
        ]))
        .unwrap() else {
            panic!("expected add");
        };
        let auth = &oauth.server.http().unwrap().auth;
        assert_eq!(auth.client_id(), Some("cid-1"));
        assert_eq!(auth.client_secret_env(), Some("CID_SECRET"));
        assert_eq!(auth.scopes(), &["read".to_owned(), "write".to_owned()]);
        assert_eq!(auth.callback_port(), Some(43123));
        assert_eq!(auth.login_timeout_secs(), Some(120));
    }

    #[test]
    fn new_flags_reject_invalid_combinations() {
        let cases: &[(&[&str], &str)] = &[
            (
                &[
                    "add",
                    "docs",
                    "--url",
                    "https://a.example/mcp",
                    "--none",
                    "--none",
                ],
                "only once",
            ),
            (
                &[
                    "add",
                    "docs",
                    "--url",
                    "https://a.example/mcp",
                    "--none",
                    "--auth-header",
                    "X-Key",
                ],
                "--bearer-env or --stored",
            ),
            (
                &[
                    "add",
                    "docs",
                    "--url",
                    "https://a.example/mcp",
                    "--oauth",
                    "--auth-prefix",
                    "Token ",
                ],
                "--bearer-env or --stored",
            ),
            (
                &[
                    "add",
                    "docs",
                    "--url",
                    "https://a.example/mcp",
                    "--stored",
                    "--scope",
                    "read",
                ],
                "only to --oauth",
            ),
            (
                &[
                    "add",
                    "docs",
                    "--url",
                    "https://a.example/mcp",
                    "--stored",
                    "--client-secret-env",
                    "SEC",
                ],
                "only to --oauth",
            ),
            (
                &[
                    "add",
                    "docs",
                    "--url",
                    "https://a.example/mcp",
                    "--stored",
                    "--callback-port",
                    "8080",
                ],
                "only to --oauth",
            ),
            (
                &[
                    "add",
                    "docs",
                    "--url",
                    "https://a.example/mcp",
                    "--stored",
                    "--login-timeout",
                    "60",
                ],
                "only to --oauth",
            ),
            (
                &[
                    "add",
                    "docs",
                    "--url",
                    "https://a.example/mcp",
                    "--oauth",
                    "--callback-port",
                    "0",
                ],
                "callback_port",
            ),
            (
                &[
                    "add",
                    "docs",
                    "--url",
                    "https://a.example/mcp",
                    "--oauth",
                    "--login-timeout",
                    "10",
                ],
                "login_timeout",
            ),
            (
                &[
                    "add",
                    "docs",
                    "--url",
                    "https://a.example/mcp",
                    "--header",
                    "NO_EQUALS",
                ],
                "NAME=VALUE",
            ),
            (
                &[
                    "add",
                    "docs",
                    "--url",
                    "https://a.example/mcp",
                    "--header-env",
                    "NO_EQUALS",
                ],
                "NAME=ENV_VAR",
            ),
            (
                &[
                    "add",
                    "docs",
                    "--url",
                    "https://a.example/mcp",
                    "--header",
                    "X-Key=a",
                    "--header-env",
                    "x-key=VAR",
                ],
                "duplicate header",
            ),
            (
                &[
                    "add",
                    "docs",
                    "--url",
                    "https://a.example/mcp",
                    "--header-stored",
                    "X-Key",
                    "--header",
                    "X-Key=lit",
                ],
                "duplicate header",
            ),
            (
                &["add", "local", "--header", "X-Key=a", "--", "/bin/x"],
                "HTTP servers",
            ),
            (&["add", "local", "--none", "--", "/bin/x"], "HTTP servers"),
            (
                &["login", "docs", "--token-stdin", "--from-env", "TOK"],
                "cannot be used together",
            ),
            (
                &["login", "docs", "--child", "A", "--header", "X-Key"],
                "cannot be used together",
            ),
            (
                &["login", "docs", "--no-browser", "--token-stdin"],
                "OAuth login",
            ),
            (
                &["login", "docs", "--no-browser", "--from-env", "TOK"],
                "OAuth login",
            ),
            (
                &["login", "docs", "--no-browser", "--header", "X-Key"],
                "OAuth login",
            ),
            (&["login", "docs", "--from-env", "1BAD"], "environment"),
            (&["login", "docs", "--header", "bad header"], "header name"),
            (
                &["credentials", "--store", "memory"],
                "auto, keyring or file",
            ),
            (
                &["credentials", "--store", "file", "--store", "auto"],
                "only once",
            ),
            (
                &["credentials", "--path", "/tmp/a", "--default-path"],
                "cannot be used together",
            ),
            (
                &["credentials", "--path", "relative/file"],
                "credentials_path",
            ),
            (&["credentials", "extra"], "positional"),
            (&["remove", "docs", "--force", "--force"], "only once"),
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
    fn credentials_verb_reads_and_updates_store_settings() {
        let temp = tempfile::tempdir().unwrap();
        let env = FakeEnv::temp(temp.path());
        let probe = FakeProbe::default();

        let (code, out, err) = run_cmd(&["credentials"], &env, &probe);
        assert_eq!(code, 0, "{err}");
        assert!(out.contains("credentials_store: auto"), "{out}");
        assert!(out.contains("credentials_path: default"), "{out}");
        assert!(out.contains("active: file ("), "{out}");
        assert!(!store_path(&env).exists());

        let custom = temp.path().join("custom-creds.json");
        let custom_str = custom.to_str().unwrap();
        let (code, out, err) = run_cmd(
            &["credentials", "--store", "file", "--path", custom_str],
            &env,
            &probe,
        );
        assert_eq!(code, 0, "{err}");
        assert!(out.contains("credentials_store: file"), "{out}");
        assert!(
            out.contains(&format!("credentials_path: {custom_str}")),
            "{out}"
        );
        assert!(
            out.contains(&format!("active: file ({custom_str})")),
            "{out}"
        );

        let (code, out, err) = run_cmd(&["credentials", "--default-path"], &env, &probe);
        assert_eq!(code, 0, "{err}");
        assert!(out.contains("credentials_store: file"), "{out}");
        assert!(out.contains("credentials_path: default"), "{out}");
    }

    #[test]
    fn from_env_stores_http_header_and_stdio_secrets_without_echoing() {
        let temp = tempfile::tempdir().unwrap();
        let env = FakeEnv::temp(temp.path())
            .with_var("PRIMARY_TOK", "secret-primary-99")
            .with_var("HDR_TOK", "secret-header-99")
            .with_var("STDIO_TOK", "secret-stdio-99")
            .with_var("ENV_HDR", "secret-env-hdr-99")
            .with_var("BLANK_TOK", "   ")
            .with_var("BAD_HDR", "bad\x07val");
        let probe = FakeProbe::default();

        assert_eq!(
            run_cmd(
                &[
                    "add",
                    "api",
                    "--url",
                    "https://api.example.org/mcp",
                    "--stored",
                    "--auth-header",
                    "X-API-Key",
                    "--header",
                    "X-Tenant=secret-literal-99",
                    "--header-env",
                    "X-Region=ENV_HDR",
                    "--header-stored",
                    "X-Extra",
                ],
                &env,
                &probe,
            )
            .0,
            0
        );
        assert_eq!(
            run_cmd(
                &["add", "local", "--env", "APP_KEY=@stored", "--", "/bin/x"],
                &env,
                &probe
            )
            .0,
            0
        );

        let (code, out, err) =
            run_cmd(&["login", "api", "--from-env", "PRIMARY_TOK"], &env, &probe);
        assert_eq!(code, 0, "{err}");
        assert!(!out.contains("secret-primary-99") && !err.contains("secret-primary-99"));

        // `test` stays blocked until the @stored HTTP header is stored.
        let (code, _, err) = run_cmd(&["test", "api"], &env, &probe);
        assert_eq!(code, 1);
        assert!(err.contains("X-Extra"), "{err}");

        let (code, out, err) = run_cmd(
            &[
                "login",
                "api",
                "--header",
                "x-extra",
                "--from-env",
                "HDR_TOK",
            ],
            &env,
            &probe,
        );
        assert_eq!(code, 0, "{err}");
        assert!(out.contains("X-Extra"), "{out}");
        assert!(!out.contains("secret-header-99") && !err.contains("secret-header-99"));

        let (code, out, err) =
            run_cmd(&["login", "local", "--from-env", "STDIO_TOK"], &env, &probe);
        assert_eq!(code, 0, "{err}");
        assert!(out.contains("APP_KEY"), "{out}");
        assert!(!out.contains("secret-stdio-99") && !err.contains("secret-stdio-99"));

        let (code, out, err) = run_cmd(&["show", "api"], &env, &probe);
        assert_eq!(code, 0, "{err}");
        assert!(out.contains("credentials_store: file ("), "{out}");
        assert!(out.contains("auth_header: X-API-Key"), "{out}");
        assert!(out.contains("auth_prefix: (none)"), "{out}");
        assert!(out.contains("X-Extra=(stored: present)"), "{out}");
        assert!(out.contains("X-Tenant=(set)"), "{out}");
        assert!(out.contains("header_env: X-Region=ENV_HDR"), "{out}");
        assert!(out.contains("health: signed in"), "{out}");
        for secret in [
            "secret-primary-99",
            "secret-header-99",
            "secret-literal-99",
            "secret-env-hdr-99",
        ] {
            assert!(!out.contains(secret), "leaked {secret}: {out}");
        }

        let (code, out, err) = run_cmd(&["show", "local"], &env, &probe);
        assert_eq!(code, 0, "{err}");
        assert!(out.contains("auth: stored"), "{out}");
        assert!(out.contains("env: APP_KEY=@stored (present)"), "{out}");
        assert!(!out.contains("secret-stdio-99"), "{out}");

        // Missing, blank, and invalid env values fail with exit 2 without echoing.
        let (code, _, err) = run_cmd(&["login", "api", "--from-env", "MISSING_TOK"], &env, &probe);
        assert_eq!(code, 2);
        assert!(err.contains("MISSING_TOK"), "{err}");

        let (code, _, err) = run_cmd(&["login", "api", "--from-env", "BLANK_TOK"], &env, &probe);
        assert_eq!(code, 2);
        assert!(err.contains("empty"), "{err}");

        let (code, _, err) = run_cmd(
            &[
                "login",
                "api",
                "--header",
                "X-Extra",
                "--from-env",
                "BAD_HDR",
            ],
            &env,
            &probe,
        );
        assert_eq!(code, 2);
        assert!(!err.contains("bad\x07val"), "{err}");

        // Single @stored header is inferred when auth is none.
        assert_eq!(
            run_cmd(
                &[
                    "add",
                    "hdr-only",
                    "--url",
                    "https://h.example.org/mcp",
                    "--header-stored",
                    "X-Only",
                ],
                &env,
                &probe,
            )
            .0,
            0
        );
        let (code, out, err) = run_cmd(
            &["login", "hdr-only", "--from-env", "HDR_TOK"],
            &env,
            &probe,
        );
        assert_eq!(code, 0, "{err}");
        assert!(out.contains("X-Only"), "{out}");
    }

    #[test]
    fn auth_preserves_headers_and_rejects_conflicts_without_purging() {
        let temp = tempfile::tempdir().unwrap();
        let env = FakeEnv::temp(temp.path())
            .with_var("TOK", "secret-tok")
            .with_var("REG", "us-east-1");
        let probe = FakeProbe::default();

        assert_eq!(
            run_cmd(
                &[
                    "add",
                    "api",
                    "--url",
                    "https://api.example.org/mcp",
                    "--stored",
                    "--header",
                    "X-Tenant=acme",
                    "--header-env",
                    "X-Region=REG",
                ],
                &env,
                &probe,
            )
            .0,
            0
        );
        assert_eq!(
            run_cmd(&["login", "api", "--from-env", "TOK"], &env, &probe).0,
            0
        );

        // Conflicting --auth-header must fail with exit 2 and keep the stored token.
        let (code, _, err) = run_cmd(
            &["auth", "api", "--stored", "--auth-header", "x-tenant"],
            &env,
            &probe,
        );
        assert_eq!(code, 2, "{err}");
        let (_, out, _) = run_cmd(&["show", "api"], &env, &probe);
        assert!(out.contains("health: signed in"), "{out}");

        // Changing header name purges the old token and keeps extra headers.
        let (code, _, err) = run_cmd(
            &[
                "auth",
                "api",
                "--stored",
                "--auth-header",
                "X-API-Key",
                "--auth-prefix",
                "Key ",
            ],
            &env,
            &probe,
        );
        assert_eq!(code, 0, "{err}");
        let (_, out, _) = run_cmd(&["show", "api"], &env, &probe);
        assert!(out.contains("auth_header: X-API-Key"), "{out}");
        assert!(out.contains("auth_prefix: Key "), "{out}");
        assert!(out.contains("X-Tenant=(set)"), "{out}");
        assert!(out.contains("header_env: X-Region=REG"), "{out}");
        assert!(out.contains("health: not signed in"), "{out}");
    }

    #[test]
    fn remove_force_removes_entries_when_store_is_unavailable() {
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
                    "--stored",
                ],
                &env,
                &probe,
            )
            .0,
            0
        );
        assert_eq!(
            run_cmd(
                &["add", "local", "--env", "APP_KEY=@stored", "--", "/bin/x"],
                &env,
                &probe
            )
            .0,
            0
        );
        seed_indexed_credential(&env, "docs", "mcp-auth/force-docs");
        let backend = crate::mcp::credentials::test_support::FakeBackend::unavailable(
            "session bus is not running",
        );
        let (http_res, stdio_res) =
            crate::mcp::credentials::test_support::with_fake_backend(backend, || {
                (
                    run_cmd(&["remove", "docs", "--force"], &env, &probe),
                    run_cmd(&["remove", "local", "--force"], &env, &probe),
                )
            });
        assert_eq!(http_res.0, 0, "{}", http_res.2);
        assert!(http_res.2.contains("warning:"), "{}", http_res.2);
        assert_eq!(stdio_res.0, 0, "{}", stdio_res.2);
        assert!(stdio_res.2.contains("warning:"), "{}", stdio_res.2);
        assert_eq!(run_cmd(&["list"], &env, &probe).1, "");
    }

    #[test]
    fn add_cwd_is_stdio_only_validated_and_shown() {
        let temp = tempfile::tempdir().unwrap();
        let env = FakeEnv::temp(temp.path());
        let probe = FakeProbe::default();

        let (code, _, err) = run_cmd(
            &["add", "local", "--cwd", "/tmp/work", "--", "/bin/x"],
            &env,
            &probe,
        );
        assert_eq!(code, 0, "{err}");
        let (code, out, err) = run_cmd(&["show", "local"], &env, &probe);
        assert_eq!(code, 0, "{err}");
        assert!(out.contains("cwd: /tmp/work"), "{out}");

        let (code, _, err) = run_cmd(
            &["add", "tilde", "--cwd=~/projects", "--", "/bin/x"],
            &env,
            &probe,
        );
        assert_eq!(code, 0, "{err}");
        let (_, out, _) = run_cmd(&["show", "tilde"], &env, &probe);
        assert!(out.contains("cwd: ~/projects"), "{out}");
        assert!(!out.contains("always_loaded:"), "{out}");

        let (code, _, err) = run_cmd(
            &["add", "eager", "--always-loaded", "--", "/bin/x"],
            &env,
            &probe,
        );
        assert_eq!(code, 0, "{err}");
        let (_, out, _) = run_cmd(&["show", "eager"], &env, &probe);
        assert!(out.contains("always_loaded: true"), "{out}");

        let (code, _, err) = run_cmd(
            &[
                "add",
                "eagerhttp",
                "--always-loaded",
                "--url",
                "https://eager.example.org/mcp",
            ],
            &env,
            &probe,
        );
        assert_eq!(code, 0, "{err}");
        let (_, out, _) = run_cmd(&["show", "eagerhttp"], &env, &probe);
        assert!(out.contains("always_loaded: true"), "{out}");

        for args in [
            vec![
                "add",
                "http",
                "--url",
                "https://docs.example.org/mcp",
                "--cwd",
                "/tmp/work",
            ],
            vec![
                "add", "dup", "--cwd", "/tmp/a", "--cwd", "/tmp/b", "--", "/bin/x",
            ],
            vec!["add", "rel", "--cwd", "relative/dir", "--", "/bin/x"],
            vec![
                "add",
                "dup-al",
                "--always-loaded",
                "--always-loaded",
                "--",
                "/bin/x",
            ],
        ] {
            let error = parse(&os(&args)).unwrap_err();
            assert!(
                matches!(error, CliError::Usage(_)),
                "{args:?}: {}",
                error.message()
            );
        }
    }
}
