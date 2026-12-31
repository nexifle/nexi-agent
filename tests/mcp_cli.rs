//! Black-box smoke tests for the `nexi mcp` command surface (C1) and the
//! configuration file contract (C2) in `docs/mcp/README.md`.
//!
//! Each test runs the real `nexi` binary with piped stdio in an isolated HOME
//! and no provider configuration. Program paths, URLs and credential
//! references are local canaries; nothing contacts a real service.

use std::ffi::OsString;
use std::fs;
use std::io::Write;
#[cfg(unix)]
use std::os::unix::ffi::OsStringExt;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
#[cfg(unix)]
use std::os::unix::fs::symlink as symlink_file;
#[cfg(windows)]
use std::os::windows::fs::symlink_file;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

#[path = "support/private_temp.rs"]
mod private_temp;
use private_temp::TempDir;

/// Canary token value that must never appear in CLI output.
const SECRET: &str = "canary-secret-5f2a9c";
/// Canary argv element that must survive literally and stay out of output.
const ARGV_CANARY: &str = "--api-key=canary-argv-7d1e";
/// Executable that the CLI under test never starts.
const DOCS_MCP: &str = "/opt/bin/docs-mcp";

struct Outcome {
    code: i32,
    stdout: String,
    stderr: String,
}

impl Outcome {
    fn expect(&self, code: i32, context: &str) -> &Self {
        assert_eq!(
            self.code, code,
            "{context}: exit code\nstdout: {}\nstderr: {}",
            self.stdout, self.stderr
        );
        self
    }

    fn expect_ok(&self, context: &str) -> &Self {
        self.expect(0, context)
    }

    fn expect_usage(&self, context: &str) -> &Self {
        self.expect(2, context);
        assert!(
            self.stdout.is_empty(),
            "{context}: usage errors write to stderr only"
        );
        assert!(
            self.stderr.starts_with("nexi mcp: "),
            "{context}: stderr was {:?}",
            self.stderr
        );
        assert!(
            !self.stderr.contains('\x1b'),
            "{context}: escape sequence in stderr"
        );
        self
    }
}

fn output_of(cmd: &mut Command) -> Outcome {
    let output = cmd.output().expect("failed to run nexi");
    Outcome {
        code: output.status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    }
}

struct Sandbox {
    _dir: TempDir,
    root: PathBuf,
    home: PathBuf,
}

impl Sandbox {
    fn new() -> Self {
        let dir = private_temp::tempdir().expect("tempdir");
        let root = dir.path().to_path_buf();
        let home = root.join("home");
        fs::create_dir_all(&home).expect("home");
        Self {
            _dir: dir,
            root,
            home,
        }
    }

    /// Process builder with an isolated HOME and no inherited overrides.
    fn cmd(&self) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_nexi"));
        #[cfg(windows)]
        cmd.env("USERPROFILE", &self.home);
        cmd.env_remove("XDG_CONFIG_HOME")
            .env_remove("DBUS_SESSION_BUS_ADDRESS")
            .env("NEXI_DISABLE_KEYCHAIN", "1")
            .env("HOME", &self.home)
            .env_remove("DOCS_TOKEN")
            .env_remove("LOCAL_MCP_KEY");
        cmd
    }

    /// Default config location for this sandbox: `~/.config/nexi-agent`.
    fn config_path(&self) -> PathBuf {
        self.home.join(".config/nexi-agent/mcp.toml")
    }

    /// Run `nexi mcp <args>`; every test passes the verb arguments only.
    fn run(&self, args: &[&str]) -> Outcome {
        let mut all = vec![OsString::from("mcp")];
        all.extend(args.iter().map(OsString::from));
        let mut cmd = self.cmd();
        cmd.args(&all);
        output_of(&mut cmd)
    }

    /// Run with an explicit stdin payload (pipes, never a terminal).
    fn run_with_stdin(&self, args: &[&str], input: &[u8]) -> Outcome {
        let mut all = vec![OsString::from("mcp")];
        all.extend(args.iter().map(OsString::from));
        let mut cmd = self.cmd();
        cmd.args(&all)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = cmd.spawn().expect("spawn nexi");
        {
            let mut stdin = child.stdin.take().expect("piped stdin");
            stdin.write_all(input).expect("write stdin");
        }
        let output = child.wait_with_output().expect("wait for nexi");
        Outcome {
            code: output.status.code().unwrap_or(-1),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        }
    }

    fn run_ok(&self, args: &[&str]) -> Outcome {
        let outcome = self.run(args);
        outcome.expect_ok(&format!("nexi mcp {}", args.join(" ")));
        outcome
    }
}

fn write_private(path: &Path, text: &str) {
    let dir = path.parent().expect("config parent");
    fs::create_dir_all(dir).expect("config dir");
    #[cfg(unix)]
    fs::set_permissions(dir, fs::Permissions::from_mode(0o700)).expect("dir mode");
    fs::write(path, text).expect("write config");
    #[cfg(unix)]
    fs::set_permissions(path, fs::Permissions::from_mode(0o600)).expect("file mode");
}

fn read_doc(path: &Path) -> toml::Value {
    let text = fs::read_to_string(path).expect("read config");
    toml::from_str::<toml::Value>(&text)
        .unwrap_or_else(|error| panic!("invalid TOML in {}: {error}\n{text}", path.display()))
}

fn entry<'a>(doc: &'a toml::Value, name: &str) -> &'a toml::Value {
    doc.get("servers")
        .and_then(|servers| servers.get(name))
        .unwrap_or_else(|| panic!("missing server {name}"))
}

#[cfg(windows)]
fn test_shell() -> PathBuf {
    std::env::split_paths(&std::env::var_os("PATH").unwrap())
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join("sh.exe"))
        .find(|path| path.is_file())
        .expect("Git for Windows sh.exe")
}

/// Minimal modern-profile stdio peer that records that it was started and
/// answers `server/discover` and `tools/list` with two valid tools.
fn write_mock(dir: &Path, marker: &Path) -> PathBuf {
    let script = r#"#!/bin/sh
printf 'started\n' >> '__MARKER__'
while IFS= read -r line; do
  case "$line" in
    *server/discover*)
      id=$(printf '%s' "$line" | sed -n 's/.*"id"[[:space:]]*:[[:space:]]*\([0-9][0-9]*\).*/\1/p')
      printf '{"jsonrpc":"2.0","id":%s,"result":{"supportedVersions":["2026-07-28"],"capabilities":{"tools":{}},"ttlMs":0}}\n' "$id"
      ;;
    *tools/list*)
      id=$(printf '%s' "$line" | sed -n 's/.*"id"[[:space:]]*:[[:space:]]*\([0-9][0-9]*\).*/\1/p')
      printf '{"jsonrpc":"2.0","id":%s,"result":{"tools":[{"name":"search","description":"Search the mock index.","inputSchema":{"type":"object","properties":{"query":{"type":"string"}},"required":["query"],"additionalProperties":false}},{"name":"fetch","inputSchema":{"type":"object"}}],"ttlMs":0}}\n' "$id"
      ;;
  esac
done
"#
    .replace("__MARKER__", &marker.display().to_string());
    #[cfg(windows)]
    let script = format!("export PATH=/usr/bin:/bin\n{script}");
    let path = dir.join("mock-mcp");
    fs::write(&path, script).expect("write mock");
    #[cfg(unix)]
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).expect("mock mode");
    path
}

fn assert_no_secret(outcome: &Outcome, context: &str) {
    for leaked in [SECRET, ARGV_CANARY, DOCS_MCP] {
        assert!(
            !outcome.stdout.contains(leaked) && !outcome.stderr.contains(leaked),
            "{context}: leaked {leaked}\nstdout: {}\nstderr: {}",
            outcome.stdout,
            outcome.stderr
        );
    }
}

#[test]
fn help_lists_every_verb_and_needs_no_provider_config() {
    let sandbox = Sandbox::new();
    let help = sandbox.run(&["--help"]);
    help.expect_ok("help");
    assert!(
        help.stderr.is_empty(),
        "help wrote to stderr: {}",
        help.stderr
    );
    for needle in [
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
        "--bearer-env",
        "--stored",
        "--oauth",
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
        "--force",
        "@stored",
        "--env CHILD=SOURCE",
        "--disabled",
        "mcp.toml",
    ] {
        assert!(help.stdout.contains(needle), "help is missing {needle}");
    }
    assert!(!help.stdout.contains('\x1b'), "help contains escapes");
    assert!(
        !sandbox.home.join(".config").exists(),
        "help must not create configuration"
    );
}

#[test]
fn usage_errors_exit_two_with_sanitized_diagnostics() {
    let sandbox = Sandbox::new();
    let cases: &[(&[&str], &str)] = &[
        (&[], "missing command"),
        (&["bogus"], "unknown command"),
        (&["list", "extra"], "list takes no arguments"),
        (&["show"], "show requires a server name"),
        (&["show", "a", "b"], "exactly one server name"),
        (&["add"], "add requires a server name"),
        (&["add", "local"], "one transport"),
        (&["add", "local", "--"], "PROGRAM"),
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
                "--",
                "/bin/x",
            ],
            "not both",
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
            "--url",
        ),
        (
            &["add", "local", "--env", "NO_EQUALS", "--", "/bin/x"],
            "CHILD=SOURCE",
        ),
        (
            &[
                "add", "local", "--env", "A=B", "--env", "A=C", "--", "/bin/x",
            ],
            "duplicate",
        ),
        (&["add", "local", "--url", "ftp://example.org/mcp"], "url"),
        (&["add", "Local", "--", "/bin/x"], "server name"),
        (
            &["auth", "docs"],
            "--bearer-env SOURCE, --stored, --oauth or --none",
        ),
        (&["auth", "docs", "--stored", "--oauth"], "only one of"),
        (&["auth", "docs", "--client-id", "abc"], "only to --oauth"),
        (
            &["auth", "docs", "--oauth", "--client-id", "has space"],
            "client_id",
        ),
        (
            &["add", "local", "--stored", "--", "/bin/x"],
            "HTTP servers",
        ),
        (&["add", "local", "--oauth", "--", "/bin/x"], "HTTP servers"),
        (&["login"], "login requires a server name"),
        (
            &["login", "docs", "--token", "inline-secret"],
            "unknown option",
        ),
        (&["login", "docs", "--child", "1BAD"], "environment"),
        (&["logout"], "logout requires a server name"),
        (&["logout", "a", "b"], "exactly one server name"),
        (&["auth", "docs", "--token", "inline"], "unknown option"),
        (&["--help", "extra"], "--help takes no arguments"),
    ];
    for (args, needle) in cases {
        let outcome = sandbox.run(args);
        outcome.expect_usage(&format!("nexi mcp {args:?}"));
        assert!(
            outcome.stderr.contains(needle),
            "{args:?}: expected {needle:?} in {:?}",
            outcome.stderr
        );
    }
}

#[test]
fn diagnostics_never_echo_escape_sequences_or_invalid_utf8() {
    let sandbox = Sandbox::new();
    let outcome = sandbox.run(&["add", "local", "--bad\x1b[31m--", "--", "/bin/x"]);
    outcome.expect_usage("escape option");
    assert!(
        outcome.stderr.contains("--bad?[31m--"),
        "{}",
        outcome.stderr
    );

    let mut cmd = sandbox.cmd();
    cmd.args(["mcp", "show"]);
    #[cfg(unix)]
    cmd.arg(OsString::from_vec(vec![100, 111, 99, 0xff, 115]));
    #[cfg(windows)]
    cmd.arg(<OsString as std::os::windows::ffi::OsStringExt>::from_wide(
        &[100, 111, 99, 0xd800, 115],
    ));
    let outcome = output_of(&mut cmd);
    outcome.expect_usage("invalid UTF-8");
    assert!(
        outcome.stderr.contains("not valid UTF-8"),
        "{}",
        outcome.stderr
    );
    assert!(
        !outcome.stderr.contains("doc"),
        "echoed input: {}",
        outcome.stderr
    );
}

#[test]
fn list_on_missing_file_is_empty_and_creates_nothing() {
    let sandbox = Sandbox::new();
    let list = sandbox.run_ok(&["list"]);
    assert!(list.stdout.is_empty(), "stdout: {:?}", list.stdout);
    assert!(list.stderr.is_empty(), "stderr: {:?}", list.stderr);
    assert!(
        !sandbox.home.join(".config").exists(),
        "list must not create the config directory"
    );

    // Read-only verbs create neither the directory nor the document.
    for verb in ["show", "test"] {
        let outcome = sandbox.run(&[verb, "ghost"]);
        outcome.expect(1, verb);
        assert!(outcome.stdout.is_empty(), "{verb} wrote to stdout");
        assert!(
            outcome.stderr.starts_with("nexi mcp: ") && outcome.stderr.contains("ghost"),
            "{verb}: {:?}",
            outcome.stderr
        );
    }
    assert!(
        !sandbox.home.join(".config").exists(),
        "read failures must not create configuration"
    );

    // Mutating verbs on a missing entry fail without creating the document.
    for verb in ["remove", "enable", "disable"] {
        let outcome = sandbox.run(&[verb, "ghost"]);
        outcome.expect(1, verb);
        assert!(outcome.stdout.is_empty(), "{verb} wrote to stdout");
        assert!(
            outcome.stderr.starts_with("nexi mcp: ") && outcome.stderr.contains("ghost"),
            "{verb}: {:?}",
            outcome.stderr
        );
        assert!(
            !sandbox.config_path().exists(),
            "{verb} must not create the document"
        );
    }
}

#[test]
fn add_writes_the_documented_file_contract_and_lists_sorted_rows() {
    let sandbox = Sandbox::new();
    sandbox.run_ok(&[
        "add",
        "docs",
        "--url",
        "https://docs.example.org/mcp",
        "--bearer-env",
        "DOCS_TOKEN",
    ]);
    sandbox.run_ok(&[
        "add",
        "local",
        "--disabled",
        "--env",
        "APP_KEY=LOCAL_MCP_KEY",
        "--",
        DOCS_MCP,
        "--read-only",
        "",
        ARGV_CANARY,
    ]);
    let path = sandbox.config_path();
    let doc = read_doc(&path);
    assert_eq!(
        doc.get("version").and_then(toml::Value::as_integer),
        Some(1)
    );

    let docs = entry(&doc, "docs");
    assert_eq!(docs["transport"].as_str(), Some("http"));
    assert_eq!(docs["url"].as_str(), Some("https://docs.example.org/mcp"));
    assert_eq!(docs["auth"]["kind"].as_str(), Some("bearer_env"));
    assert_eq!(docs["auth"]["source"].as_str(), Some("DOCS_TOKEN"));
    assert_eq!(docs["enabled"].as_bool(), Some(true));

    let local = entry(&doc, "local");
    assert_eq!(local["transport"].as_str(), Some("stdio"));
    assert_eq!(local["command"].as_str(), Some(DOCS_MCP));
    let args: Vec<&str> = local["args"]
        .as_array()
        .expect("args array")
        .iter()
        .map(|value| value.as_str().expect("string arg"))
        .collect();
    assert_eq!(args, ["--read-only", "", ARGV_CANARY]);
    assert_eq!(local["env"]["APP_KEY"].as_str(), Some("LOCAL_MCP_KEY"));
    assert_eq!(local["enabled"].as_bool(), Some(false));

    #[cfg(unix)]
    {
        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "config file must be private");
        let parent = path.parent().unwrap();
        let dir_mode = fs::metadata(parent).unwrap().permissions().mode() & 0o777;
        assert_eq!(dir_mode, 0o700, "config directory must be private");
    }

    let list = sandbox.run_ok(&["list"]);
    let lines: Vec<&str> = list.stdout.lines().collect();
    assert_eq!(lines.len(), 2, "list output: {}", list.stdout);
    assert!(lines[0].starts_with("docs"), "{}", lines[0]);
    assert!(lines[1].starts_with("local"), "{}", lines[1]);
    assert!(
        lines[0].contains("http") && lines[0].contains("enabled"),
        "{}",
        lines[0]
    );
    assert!(lines[0].contains("bearer_env:DOCS_TOKEN"), "{}", lines[0]);
    assert!(lines[0].contains("missing credential"), "{}", lines[0]);
    assert!(
        lines[1].contains("stdio") && lines[1].contains("disabled"),
        "{}",
        lines[1]
    );
    assert!(!list.stdout.contains('\x1b'), "list contains escapes");
    assert_no_secret(&list, "list");
}

#[test]
fn show_reports_safe_fields_and_add_never_overwrites() {
    let sandbox = Sandbox::new();
    sandbox.run_ok(&[
        "add",
        "local",
        "--disabled",
        "--env",
        "APP_KEY=LOCAL_MCP_KEY",
        "--",
        DOCS_MCP,
        ARGV_CANARY,
    ]);
    sandbox.run_ok(&[
        "add",
        "docs",
        "--url",
        "https://docs.example.org/mcp",
        "--bearer-env",
        "DOCS_TOKEN",
    ]);

    let show = sandbox.run_ok(&["show", "local"]);
    for needle in [
        "name: local",
        "transport: stdio",
        "state: disabled",
        "auth: none",
        "env: APP_KEY=LOCAL_MCP_KEY",
        "protocol: auto",
        "startup_timeout_ms: 15000",
        "call_timeout_ms: 60000",
        "allow_tools: all",
        "health: disabled",
    ] {
        assert!(
            show.stdout.contains(needle),
            "show local missing {needle:?}: {}",
            show.stdout
        );
    }
    assert!(show.stderr.is_empty(), "show wrote to stderr");
    assert_no_secret(&show, "show local");

    let show = sandbox.run_ok(&["show", "docs"]);
    assert!(
        show.stdout
            .contains("endpoint: https://docs.example.org/mcp")
    );
    assert!(show.stdout.contains("auth: bearer_env:DOCS_TOKEN"));
    assert!(show.stdout.contains("health: missing credential"));
    assert_no_secret(&show, "show docs");

    let before = fs::read(sandbox.config_path()).unwrap();
    let duplicate = sandbox.run(&["add", "docs", "--url", "https://other.example/mcp"]);
    duplicate.expect(1, "duplicate add");
    assert!(duplicate.stdout.is_empty(), "duplicate add wrote to stdout");
    assert!(
        duplicate.stderr.starts_with("nexi mcp: ") && duplicate.stderr.contains("docs"),
        "{:?}",
        duplicate.stderr
    );
    assert_eq!(
        fs::read(sandbox.config_path()).unwrap(),
        before,
        "a duplicate add must not rewrite the file"
    );
}

#[test]
fn enable_disable_are_idempotent_and_remove_is_explicit() {
    let sandbox = Sandbox::new();
    sandbox.run_ok(&["add", "local", "--", "/bin/x"]);

    sandbox.run_ok(&["disable", "local"]);
    sandbox.run_ok(&["disable", "local"]);
    let show = sandbox.run_ok(&["show", "local"]);
    assert!(show.stdout.contains("state: disabled"), "{}", show.stdout);

    sandbox.run_ok(&["enable", "local"]);
    sandbox.run_ok(&["enable", "local"]);
    let show = sandbox.run_ok(&["show", "local"]);
    assert!(show.stdout.contains("state: enabled"), "{}", show.stdout);

    sandbox.run_ok(&["remove", "local"]);
    let list = sandbox.run_ok(&["list"]);
    assert!(
        list.stdout.is_empty(),
        "list after remove: {:?}",
        list.stdout
    );
    for verb in ["remove", "enable", "disable", "show", "test"] {
        let outcome = sandbox.run(&[verb, "local"]);
        outcome.expect(1, verb);
        assert!(outcome.stdout.is_empty(), "{verb} wrote to stdout");
    }
}

#[test]
fn auth_is_http_only_and_never_prints_credential_values() {
    let sandbox = Sandbox::new();
    sandbox.run_ok(&["add", "docs", "--url", "https://docs.example.org/mcp"]);
    sandbox.run_ok(&["add", "local", "--", "/bin/x"]);

    sandbox.run_ok(&["auth", "docs", "--bearer-env", "DOCS_TOKEN"]);
    let show = sandbox.run_ok(&["show", "docs"]);
    assert!(
        show.stdout.contains("auth: bearer_env:DOCS_TOKEN"),
        "{}",
        show.stdout
    );
    assert!(
        show.stdout.contains("health: missing credential"),
        "{}",
        show.stdout
    );

    let stdio = sandbox.run(&["auth", "local", "--none"]);
    stdio.expect_usage("auth on a stdio entry");
    assert!(stdio.stderr.contains("HTTP"), "{}", stdio.stderr);

    sandbox.run_ok(&["auth", "docs", "--none"]);
    let show = sandbox.run_ok(&["show", "docs"]);
    assert!(show.stdout.contains("auth: none"), "{}", show.stdout);
    assert!(
        show.stdout.contains("health: configured, not connected"),
        "{}",
        show.stdout
    );

    let missing = sandbox.run(&["auth", "ghost", "--none"]);
    missing.expect(1, "auth on missing entry");

    sandbox.run_ok(&["auth", "docs", "--bearer-env", "DOCS_TOKEN"]);
    let mut cmd = sandbox.cmd();
    cmd.env("DOCS_TOKEN", SECRET).args(["mcp", "list"]);
    let list = output_of(&mut cmd);
    list.expect_ok("list with credential set");
    assert!(list.stdout.contains("docs"), "{}", list.stdout);
    assert!(
        list.stdout.contains("configured, not connected"),
        "{}",
        list.stdout
    );
    assert!(!list.stdout.contains(SECRET), "leaked credential value");
}

#[test]
fn config_path_follows_the_xdg_base_and_falls_back_to_home() {
    let sandbox = Sandbox::new();
    let xdg = sandbox.root.join("xdg");

    let mut cmd = sandbox.cmd();
    cmd.env("XDG_CONFIG_HOME", &xdg).args([
        "mcp",
        "add",
        "docs",
        "--url",
        "https://docs.example.org/mcp",
    ]);
    output_of(&mut cmd).expect_ok("add with absolute XDG_CONFIG_HOME");
    let xdg_config = xdg.join("nexi-agent/mcp.toml");
    assert!(xdg_config.is_file(), "expected {}", xdg_config.display());
    assert!(
        !sandbox.config_path().exists(),
        "an absolute XDG base must win over HOME"
    );

    for value in ["relative/config", ""] {
        let _ = fs::remove_file(sandbox.config_path());
        let mut cmd = sandbox.cmd();
        cmd.env("XDG_CONFIG_HOME", value).args([
            "mcp",
            "add",
            "docs",
            "--url",
            "https://docs.example.org/mcp",
        ]);
        output_of(&mut cmd).expect_ok("add with fallback XDG_CONFIG_HOME");
        assert!(
            sandbox.config_path().is_file(),
            "XDG_CONFIG_HOME {value:?} must fall back to HOME"
        );
    }
}

#[test]
fn comments_and_unrelated_entries_survive_cli_writes() {
    let sandbox = Sandbox::new();
    let path = sandbox.config_path();
    write_private(
        &path,
        "version = 1\n\n# keep this comment\n\n[servers.alpha]\ntransport = \"http\"\nurl = \"https://docs.example.org/mcp\"\n",
    );

    sandbox.run_ok(&["add", "beta", "--", "/bin/true"]);
    let text = fs::read_to_string(&path).unwrap();
    assert!(
        text.contains("# keep this comment"),
        "comment lost:\n{text}"
    );
    let doc = read_doc(&path);
    assert_eq!(
        entry(&doc, "alpha")["url"].as_str(),
        Some("https://docs.example.org/mcp")
    );
    assert_eq!(entry(&doc, "beta")["command"].as_str(), Some("/bin/true"));

    let list = sandbox.run_ok(&["list"]);
    let lines: Vec<&str> = list.stdout.lines().collect();
    assert_eq!(lines.len(), 2, "{}", list.stdout);
    assert!(lines[0].starts_with("alpha"), "{}", lines[0]);
    assert!(lines[1].starts_with("beta"), "{}", lines[1]);
}

#[test]
fn invalid_newer_or_unsafe_files_are_never_overwritten() {
    let sandbox = Sandbox::new();
    let path = sandbox.config_path();
    let cases = [
        (
            "version = 2\n\n[servers.x]\ntransport = \"stdio\"\ncommand = \"/bin/x\"\n",
            "newer version",
        ),
        (
            "version = 1\n\n[servers.x]\ntransport = \"stdio\"\ncommand = \"/bin/x\"\n",
            "valid baseline",
        ),
        ("not = [toml\n", "malformed document"),
        (
            "[servers.x]\ntransport = \"stdio\"\ncommand = \"/bin/x\"\n",
            "missing version",
        ),
    ];
    for (text, label) in cases {
        write_private(&path, text);
        if label != "valid baseline" {
            let list = sandbox.run(&["list"]);
            list.expect(1, label);
            assert!(list.stdout.is_empty(), "{label} wrote to stdout");
            assert!(
                list.stderr.starts_with("nexi mcp: "),
                "{label}: {:?}",
                list.stderr
            );
        }
        let add = sandbox.run(&["add", "gamma", "--", "/bin/true"]);
        if label == "valid baseline" {
            add.expect_ok(label);
        } else {
            add.expect(1, label);
            assert_eq!(
                fs::read_to_string(&path).unwrap(),
                text,
                "{label}: the invalid file must be left untouched"
            );
        }
    }
}

#[test]
fn symlinked_or_shared_configuration_is_refused() {
    let sandbox = Sandbox::new();
    let path = sandbox.config_path();
    let target = sandbox.root.join("target.toml");
    let original = "version = 1\n\n[servers.alpha]\ntransport = \"http\"\nurl = \"https://docs.example.org/mcp\"\n";
    write_private(&target, original);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    #[cfg(unix)]
    fs::set_permissions(path.parent().unwrap(), fs::Permissions::from_mode(0o700)).unwrap();
    symlink_file(&target, &path).unwrap();

    for args in [vec!["list"], vec!["add", "beta", "--", "/bin/true"]] {
        let outcome = sandbox.run(&args);
        outcome.expect(1, &format!("symlink refusal for {args:?}"));
        assert_eq!(
            fs::read_to_string(&target).unwrap(),
            original,
            "symlink target must stay untouched"
        );
    }

    fs::remove_file(&path).unwrap();
    write_private(&path, original);
    #[cfg(unix)]
    {
        fs::set_permissions(path.parent().unwrap(), fs::Permissions::from_mode(0o777)).unwrap();
        let shared = sandbox.run(&["add", "beta", "--", "/bin/true"]);
        shared.expect(1, "shared-writable config directory");
        assert_eq!(fs::read_to_string(&path).unwrap(), original);
    }
}

#[test]
fn test_refuses_ineligible_entries_without_starting_the_server() {
    let sandbox = Sandbox::new();
    let marker = sandbox.root.join("mock-started");
    let mock = write_mock(&sandbox.root, &marker);
    let mock_path = mock.to_str().unwrap();
    sandbox.run_ok(&["add", "idle", "--disabled", "--", mock_path]);
    sandbox.run_ok(&[
        "add",
        "gated",
        "--url",
        "https://docs.example.org/mcp",
        "--bearer-env",
        "DOCS_TOKEN",
    ]);

    let list = sandbox.run_ok(&["list"]);
    assert!(list.stdout.contains("idle"), "{}", list.stdout);
    let show = sandbox.run_ok(&["show", "idle"]);
    assert!(show.stdout.contains("health: disabled"), "{}", show.stdout);

    let refused = sandbox.run(&["test", "idle"]);
    refused.expect(1, "disabled entry");
    assert!(refused.stdout.is_empty(), "refused test wrote to stdout");
    assert!(
        refused.stderr.contains("disabled") && refused.stderr.contains("idle"),
        "{:?}",
        refused.stderr
    );

    let blocked = sandbox.run(&["test", "gated"]);
    blocked.expect(1, "missing credential");
    assert!(blocked.stdout.is_empty(), "blocked test wrote to stdout");
    assert!(
        blocked.stderr.contains("missing credential"),
        "{:?}",
        blocked.stderr
    );

    sandbox.run(&["test", "ghost"]).expect(1, "absent entry");
    assert!(
        !marker.exists(),
        "list, show and refused tests must never start a server"
    );
}

#[test]
fn test_probes_mock_stdio_server_with_modern_discovery() {
    let sandbox = Sandbox::new();
    let marker = sandbox.root.join("mock-started");
    let mock = write_mock(&sandbox.root, &marker);
    let mock_path = mock.to_str().unwrap();
    #[cfg(windows)]
    let shell = test_shell();
    sandbox.run_ok(&[
        "add",
        "mock",
        "--env",
        "MOCK_TOKEN=TEST_MCP_SECRET",
        "--",
        #[cfg(windows)]
        shell.to_str().unwrap(),
        mock_path,
        "--read-only",
        "",
        ARGV_CANARY,
    ]);
    assert!(!marker.exists(), "add must not start the server");
    let list = sandbox.run_ok(&["list"]);
    assert!(list.stdout.contains("mock"), "{}", list.stdout);
    assert!(!marker.exists(), "list must not start the server");

    let mut cmd = sandbox.cmd();
    cmd.env("TEST_MCP_SECRET", SECRET)
        .args(["mcp", "test", "mock"]);
    let probe = output_of(&mut cmd);
    probe.expect_ok("mock stdio probe");
    assert!(
        probe.stdout.contains("mock: ok (2 tools discovered)"),
        "stdout: {}",
        probe.stdout
    );
    assert!(
        probe.stderr.contains("Testing stdio server 'mock':"),
        "stderr: {}",
        probe.stderr
    );
    assert!(
        !probe.stdout.contains(SECRET) && !probe.stderr.contains(SECRET),
        "leaked secret"
    );
    assert!(
        !probe.stdout.contains(ARGV_CANARY) && !probe.stderr.contains(ARGV_CANARY),
        "leaked argv"
    );
    assert!(
        marker.exists(),
        "the probe must have started the mock server"
    );
}

/// Modern-profile stdio peer that answers `tools/list` with one valid tool,
/// one tool rejected for an invalid description and one whose name carries a
/// raw escape byte that must never reach the terminal.
fn write_exclusion_mock(dir: &Path, marker: &Path) -> PathBuf {
    let script = r#"#!/bin/sh
printf 'started\n' >> '__MARKER__'
while IFS= read -r line; do
  case "$line" in
    *server/discover*)
      id=$(printf '%s' "$line" | sed -n 's/.*"id"[[:space:]]*:[[:space:]]*\([0-9][0-9]*\).*/\1/p')
      printf '{"jsonrpc":"2.0","id":%s,"result":{"supportedVersions":["2026-07-28"],"capabilities":{"tools":{}},"ttlMs":0}}\n' "$id"
      ;;
    *tools/list*)
      id=$(printf '%s' "$line" | sed -n 's/.*"id"[[:space:]]*:[[:space:]]*\([0-9][0-9]*\).*/\1/p')
      printf '{"jsonrpc":"2.0","id":%s,"result":{"tools":[{"name":"search","inputSchema":{"type":"object"}},{"name":"broken","description":7,"inputSchema":{"type":"object"}},{"name":"esc\\u001b[31mweird","inputSchema":{"type":"object"}}],"ttlMs":0}}\n' "$id"
      ;;
  esac
done
"#
    .replace("__MARKER__", &marker.display().to_string());
    #[cfg(windows)]
    let script = format!("export PATH=/usr/bin:/bin\n{script}");
    let path = dir.join("mock-mcp-exclusions");
    fs::write(&path, script).expect("write mock");
    #[cfg(unix)]
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).expect("mock mode");
    path
}

#[test]
fn test_reports_excluded_tools_on_stderr_and_keeps_stdout() {
    let sandbox = Sandbox::new();
    let marker = sandbox.root.join("mock-started");
    let mock = write_exclusion_mock(&sandbox.root, &marker);
    let mock_path = mock.to_str().unwrap();
    sandbox.run_ok(&[
        "add",
        "excl",
        "--",
        #[cfg(windows)]
        test_shell().to_str().unwrap(),
        mock_path,
    ]);
    assert!(!marker.exists(), "add must not start the server");

    let mut cmd = sandbox.cmd();
    cmd.args(["mcp", "test", "excl"]);
    let probe = output_of(&mut cmd);
    probe.expect_ok("probe with exclusions");

    assert_eq!(
        probe.stdout, "excl: ok (1 tool discovered)\n",
        "stdout changed: {}",
        probe.stdout
    );
    assert!(
        probe.stderr.contains("excluded 2 tools during discovery:"),
        "stderr: {}",
        probe.stderr
    );
    assert!(
        probe
            .stderr
            .contains("  broken: tool description must be a string"),
        "stderr: {}",
        probe.stderr
    );
    assert!(
        probe.stderr.contains("weird"),
        "the excluded peer name must still be identifiable: {}",
        probe.stderr
    );
    // Only the line breaks themselves may be control characters.
    assert!(
        !probe.stderr.chars().any(|ch| ch.is_control() && ch != '\n'),
        "control characters reached stderr: {:?}",
        probe.stderr
    );
    assert!(
        !probe.stdout.contains("broken") && !probe.stdout.contains("excluded"),
        "stdout: {}",
        probe.stdout
    );
    assert!(
        marker.exists(),
        "the probe must have started the mock server"
    );
}

#[test]
fn stored_and_oauth_add_and_auth_write_the_documented_file_contract() {
    let sandbox = Sandbox::new();
    sandbox.run_ok(&[
        "add",
        "docs",
        "--url",
        "https://docs.example.org/mcp",
        "--stored",
    ]);
    sandbox.run_ok(&[
        "add",
        "oauthsrv",
        "--url",
        "https://oauth.example.org/mcp",
        "--oauth",
        "--client-id",
        "public-client",
    ]);
    sandbox.run_ok(&[
        "add",
        "local",
        "--disabled",
        "--env",
        "APP_KEY=@stored",
        "--",
        DOCS_MCP,
        ARGV_CANARY,
    ]);

    let path = sandbox.config_path();
    let doc = read_doc(&path);
    let docs = entry(&doc, "docs");
    assert_eq!(docs["transport"].as_str(), Some("http"));
    assert_eq!(docs["auth"]["kind"].as_str(), Some("stored"));
    assert!(docs["auth"].get("source").is_none());
    assert!(docs["auth"].get("client_id").is_none());

    let oauthsrv = entry(&doc, "oauthsrv");
    assert_eq!(oauthsrv["auth"]["kind"].as_str(), Some("oauth"));
    assert_eq!(
        oauthsrv["auth"]["client_id"].as_str(),
        Some("public-client")
    );

    let local = entry(&doc, "local");
    assert_eq!(local["env"]["APP_KEY"].as_str(), Some("@stored"));
    let text = fs::read_to_string(&path).unwrap();
    assert!(!text.contains(SECRET), "secret leaked into config");
    #[cfg(unix)]
    {
        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "config file must be private");
    }

    // Switching modes rewrites only the auth object and drops stale client_id.
    sandbox.run_ok(&["auth", "docs", "--oauth", "--client-id=switched"]);
    let doc = read_doc(&path);
    let docs = entry(&doc, "docs");
    assert_eq!(docs["auth"]["kind"].as_str(), Some("oauth"));
    assert_eq!(docs["auth"]["client_id"].as_str(), Some("switched"));

    sandbox.run_ok(&["auth", "docs", "--stored"]);
    let doc = read_doc(&path);
    let docs = entry(&doc, "docs");
    assert_eq!(docs["auth"]["kind"].as_str(), Some("stored"));
    assert!(docs["auth"].get("client_id").is_none());

    sandbox.run_ok(&["auth", "docs", "--none"]);
    let doc = read_doc(&path);
    assert_eq!(entry(&doc, "docs")["auth"]["kind"].as_str(), Some("none"));
}

#[test]
fn show_and_list_report_disabled_stored_oauth_without_touching_vault() {
    let sandbox = Sandbox::new();
    sandbox.run_ok(&[
        "add",
        "stored",
        "--disabled",
        "--url",
        "https://a.example/mcp",
        "--stored",
    ]);
    sandbox.run_ok(&[
        "add",
        "oauthsrv",
        "--disabled",
        "--url",
        "https://b.example/mcp",
        "--oauth",
        "--client-id",
        "public-client",
    ]);
    let list = sandbox.run_ok(&["list"]);
    let lines: Vec<&str> = list.stdout.lines().collect();
    assert_eq!(lines.len(), 2, "{}", list.stdout);
    assert!(lines[0].starts_with("oauthsrv"), "{}", lines[0]);
    assert!(lines[0].contains("oauth"), "{}", lines[0]);
    assert!(lines[0].contains("disabled"), "{}", lines[0]);
    assert!(lines[1].starts_with("stored"), "{}", lines[1]);
    assert!(lines[1].contains("stored"), "{}", lines[1]);

    let show = sandbox.run_ok(&["show", "stored"]);
    assert!(show.stdout.contains("auth: stored"), "{}", show.stdout);
    assert!(show.stdout.contains("health: disabled"), "{}", show.stdout);
    let show = sandbox.run_ok(&["show", "oauthsrv"]);
    assert!(show.stdout.contains("auth: oauth"), "{}", show.stdout);
    assert!(
        show.stdout.contains("client_id: public-client"),
        "{}",
        show.stdout
    );
    assert!(show.stdout.contains("health: disabled"), "{}", show.stdout);
}

#[test]
fn login_rejects_inapplicable_entries_and_bad_child_selection() {
    let sandbox = Sandbox::new();
    sandbox.run_ok(&["add", "anonymous", "--url", "https://a.example/mcp"]);
    sandbox.run_ok(&[
        "add",
        "gated",
        "--url",
        "https://b.example/mcp",
        "--bearer-env",
        "DOCS_TOKEN",
    ]);
    sandbox.run_ok(&[
        "add",
        "stored",
        "--url",
        "https://c.example/mcp",
        "--stored",
    ]);
    sandbox.run_ok(&[
        "add",
        "oauthsrv",
        "--url",
        "https://d.example/mcp",
        "--oauth",
    ]);
    sandbox.run_ok(&["add", "local", "--", "/bin/x"]);
    sandbox.run_ok(&["add", "one", "--env", "A=@stored", "--", "/bin/x"]);
    sandbox.run_ok(&[
        "add",
        "many",
        "--env",
        "A=@stored",
        "--env",
        "B=@stored",
        "--",
        "/bin/x",
    ]);
    sandbox.run_ok(&[
        "add",
        "mixed",
        "--env",
        "A=@stored",
        "--env",
        "B=HOST_VAR",
        "--",
        "/bin/x",
    ]);

    let outcome = sandbox.run(&["login", "ghost"]);
    outcome.expect(1, "login ghost");
    assert!(outcome.stdout.is_empty());
    assert!(outcome.stderr.contains("ghost"), "{}", outcome.stderr);

    let outcome = sandbox.run(&["logout", "ghost"]);
    outcome.expect(1, "logout ghost");
    assert!(outcome.stdout.is_empty());
    assert!(outcome.stderr.contains("ghost"), "{}", outcome.stderr);

    for (name, needle) in [("anonymous", "stored or oauth"), ("gated", "bearer-env")] {
        let outcome = sandbox.run(&["login", name]);
        outcome.expect_usage(&format!("login {name}"));
        assert!(
            outcome.stderr.contains(needle),
            "{name}: {}",
            outcome.stderr
        );
    }

    let outcome = sandbox.run(&["login", "stored", "--child", "APP_KEY"]);
    outcome.expect_usage("login --child on HTTP");
    assert!(outcome.stderr.contains("--child"), "{}", outcome.stderr);

    let outcome = sandbox.run(&["login", "oauthsrv", "--token-stdin"]);
    outcome.expect_usage("login --token-stdin on oauth");
    assert!(
        outcome.stderr.contains("--token-stdin"),
        "{}",
        outcome.stderr
    );

    let outcome = sandbox.run(&["login", "local"]);
    outcome.expect(1, "login on stdio without @stored");
    assert!(outcome.stderr.contains("@stored"), "{}", outcome.stderr);

    let outcome = sandbox.run(&["login", "many"]);
    outcome.expect_usage("login with multiple @stored children");
    assert!(
        outcome.stderr.contains("A") && outcome.stderr.contains("B"),
        "{}",
        outcome.stderr
    );

    let outcome = sandbox.run(&["login", "many", "--child", "C"]);
    outcome.expect_usage("login unknown child");
    assert!(outcome.stderr.contains("C"), "{}", outcome.stderr);

    let outcome = sandbox.run(&["login", "mixed", "--child", "B"]);
    outcome.expect_usage("login non-stored child");
    assert!(
        outcome.stderr.contains("B") && outcome.stderr.contains("@stored"),
        "{}",
        outcome.stderr
    );
}

#[test]
fn stored_login_prompts_only_on_a_terminal_and_never_reads_pipes_or_argv() {
    let sandbox = Sandbox::new();
    sandbox.run_ok(&[
        "add",
        "stored",
        "--url",
        "https://a.example/mcp",
        "--stored",
    ]);
    sandbox.run_ok(&["add", "one", "--env", "A=@stored", "--", "/bin/x"]);
    let before = fs::read(sandbox.config_path()).unwrap();

    // Without --token-stdin a pipe is never treated as secret input.
    let outcome = sandbox.run_with_stdin(&["login", "stored"], b"pipe-secret-91be\n");
    outcome.expect_usage("piped stored login");
    assert!(outcome.stdout.is_empty());
    assert!(
        outcome.stderr.contains("terminal") && outcome.stderr.contains("--token-stdin"),
        "{}",
        outcome.stderr
    );
    assert!(
        !outcome.stderr.contains("pipe-secret-91be"),
        "echoed piped secret: {}",
        outcome.stderr
    );

    let outcome = sandbox.run_with_stdin(&["login", "one"], b"pipe-secret-91be\n");
    outcome.expect_usage("piped stdio stored login");
    assert!(
        !outcome.stderr.contains("pipe-secret-91be"),
        "echoed piped secret: {}",
        outcome.stderr
    );

    // A token anywhere in argv is rejected as an unknown option/value.
    let outcome = sandbox.run(&["login", "stored", "--token", SECRET]);
    outcome.expect_usage("inline token option");
    assert_no_secret(&outcome, "login --token");
    let outcome = sandbox.run(&["login", "stored", SECRET]);
    outcome.expect_usage("positional token");
    assert_no_secret(&outcome, "login positional token");
    assert_eq!(fs::read(sandbox.config_path()).unwrap(), before);
}

#[test]
fn token_stdin_reads_one_line_and_rejects_bad_input_without_echo() {
    let sandbox = Sandbox::new();
    sandbox.run_ok(&[
        "add",
        "stored",
        "--url",
        "https://a.example/mcp",
        "--stored",
    ]);
    sandbox.run_ok(&["add", "one", "--env", "A=@stored", "--", "/bin/x"]);
    let before = fs::read(sandbox.config_path()).unwrap();

    for (args, input, needle) in [
        (
            vec!["login", "stored", "--token-stdin"],
            &b"first-line-8a1\nsecond-line-8a1\n"[..],
            "exactly one line",
        ),
        (
            vec!["login", "stored", "--token-stdin"],
            &b"tok-8a1\x00en\n"[..],
            "NUL",
        ),
        (
            vec!["login", "one", "--token-stdin"],
            &[0xff, b'\n'][..],
            "UTF-8",
        ),
    ] {
        let outcome = sandbox.run_with_stdin(&args, input);
        outcome.expect_usage(&format!("{args:?}"));
        assert!(outcome.stdout.is_empty());
        assert!(outcome.stderr.contains(needle), "{}", outcome.stderr);
        for leaked in ["first-line-8a1", "second-line-8a1", "tok-8a1"] {
            assert!(
                !outcome.stderr.contains(leaked),
                "echoed {leaked}: {}",
                outcome.stderr
            );
        }
        assert!(!outcome.stderr.contains('\u{fffd}'), "{}", outcome.stderr);
    }
    assert_eq!(fs::read(sandbox.config_path()).unwrap(), before);
}

#[test]
fn remove_http_entry_without_saved_credentials_needs_no_keyring() {
    let sandbox = Sandbox::new();
    sandbox.run_ok(&[
        "add",
        "docs",
        "--url",
        "https://docs.example.org/mcp",
        "--stored",
    ]);
    sandbox.run_ok(&["add", "anon", "--url", "https://anon.example.org/mcp"]);
    // Never signed in: remove must succeed in a sandbox with no secret service.
    sandbox.run_ok(&["remove", "docs"]);
    sandbox.run_ok(&["remove", "anon"]);
    let list = sandbox.run_ok(&["list"]);
    assert!(
        list.stdout.is_empty(),
        "list after remove: {:?}",
        list.stdout
    );
    let outcome = sandbox.run(&["remove", "docs"]);
    outcome.expect(1, "remove missing");
    assert!(outcome.stderr.contains("docs"), "{}", outcome.stderr);
}

#[test]
fn auto_store_falls_back_to_private_file_for_login_show_and_logout() {
    let sandbox = Sandbox::new();
    sandbox.run_ok(&[
        "add",
        "docs",
        "--url",
        "https://docs.example.org/mcp",
        "--stored",
    ]);

    let login = sandbox.run_with_stdin(
        &["login", "docs", "--token-stdin"],
        format!("{SECRET}\n").as_bytes(),
    );
    login.expect_ok("login --token-stdin");
    assert_no_secret(&login, "login");

    let creds_file = sandbox
        .config_path()
        .parent()
        .unwrap()
        .join("mcp-auth/credentials.json");
    assert!(creds_file.is_file(), "missing {}", creds_file.display());
    #[cfg(unix)]
    {
        let mode = fs::metadata(&creds_file).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "credentials.json must be mode 0600");
    }

    let show = sandbox.run_ok(&["show", "docs"]);
    assert!(show.stdout.contains("health: signed in"), "{}", show.stdout);
    assert!(
        show.stdout.contains("credentials_store: file ("),
        "{}",
        show.stdout
    );
    assert_no_secret(&show, "show signed in");

    let logout = sandbox.run_ok(&["logout", "docs"]);
    assert!(
        logout.stdout.contains("signed out of docs"),
        "{}",
        logout.stdout
    );
    let show = sandbox.run_ok(&["show", "docs"]);
    assert!(
        show.stdout.contains("health: not signed in"),
        "{}",
        show.stdout
    );
}

#[test]
fn credentials_verb_configures_custom_path_and_default_reset() {
    let sandbox = Sandbox::new();
    let initial = sandbox.run_ok(&["credentials"]);
    assert!(
        initial.stdout.contains("credentials_store: auto"),
        "{}",
        initial.stdout
    );
    assert!(
        initial.stdout.contains("credentials_path: default"),
        "{}",
        initial.stdout
    );
    assert!(
        !sandbox.config_path().exists(),
        "read-only credentials check must not create mcp.toml"
    );

    let custom = sandbox.run_ok(&[
        "credentials",
        "--store",
        "file",
        "--path",
        "~/vault/mcp-creds.json",
    ]);
    assert!(
        custom.stdout.contains("credentials_store: file"),
        "{}",
        custom.stdout
    );
    assert!(
        custom
            .stdout
            .contains("credentials_path: ~/vault/mcp-creds.json"),
        "{}",
        custom.stdout
    );

    sandbox.run_ok(&[
        "add",
        "docs",
        "--url",
        "https://docs.example.org/mcp",
        "--stored",
    ]);
    let mut cmd = sandbox.cmd();
    cmd.env("MY_TOK", SECRET)
        .args(["mcp", "login", "docs", "--from-env", "MY_TOK"]);
    let login = output_of(&mut cmd);
    login.expect_ok("login into custom credentials path");
    assert_no_secret(&login, "login --from-env");
    let custom_file = sandbox.home.join("vault/mcp-creds.json");
    assert!(custom_file.is_file(), "missing {}", custom_file.display());
    #[cfg(unix)]
    assert_eq!(
        fs::metadata(&custom_file).unwrap().permissions().mode() & 0o777,
        0o600
    );

    let reset = sandbox.run_ok(&["credentials", "--default-path"]);
    assert!(
        reset.stdout.contains("credentials_path: default"),
        "{}",
        reset.stdout
    );
    let doc = read_doc(&sandbox.config_path());
    assert_eq!(doc["credentials_store"].as_str(), Some("file"));
    assert!(doc.get("credentials_path").is_none());
}

#[cfg(target_os = "linux")]
#[test]
fn strict_keyring_mode_fails_closed_without_dbus_and_allows_force_remove() {
    let sandbox = Sandbox::new();
    sandbox.run_ok(&["credentials", "--store", "keyring"]);
    sandbox.run_ok(&[
        "add",
        "docs",
        "--url",
        "https://docs.example.org/mcp",
        "--stored",
    ]);

    let mut cmd = sandbox.cmd();
    cmd.env("MY_TOK", SECRET)
        .args(["mcp", "login", "docs", "--from-env", "MY_TOK"]);
    let login = output_of(&mut cmd);
    login.expect(1, "strict keyring login without D-Bus");
    assert!(
        login.stderr.contains("credential store is unavailable"),
        "{}",
        login.stderr
    );
    assert_no_secret(&login, "strict keyring login");

    let remove = sandbox.run(&["remove", "docs"]);
    remove.expect(1, "strict keyring remove without --force");
    assert!(
        fs::read_to_string(sandbox.config_path())
            .unwrap()
            .contains("docs")
    );

    let forced = sandbox.run_ok(&["remove", "docs", "--force"]);
    assert!(
        forced.stderr.contains("warning:"),
        "expected warning: {}",
        forced.stderr
    );
    assert!(sandbox.run_ok(&["list"]).stdout.is_empty());
}

#[test]
fn custom_auth_header_extra_headers_and_from_env_round_trip() {
    let sandbox = Sandbox::new();
    let lit_secret = "literal-header-canary-42";
    let hdr_secret = "stored-header-canary-42";
    sandbox.run_ok(&[
        "add",
        "open",
        "--url",
        "https://open.example.org/mcp",
        "--none",
    ]);
    sandbox.run_ok(&[
        "add",
        "api",
        "--url",
        "http://127.0.0.1:9443/mcp",
        "--stored",
        "--auth-header",
        "X-API-Key",
        "--auth-prefix",
        "Key ",
        "--header",
        &format!("X-Tenant={lit_secret}"),
        "--header-env",
        "X-Env=ENV_HDR_VAR",
        "--header-stored",
        "X-Secret-Hdr",
    ]);
    sandbox.run_ok(&["add", "local", "--env", "APP_KEY=@stored", "--", DOCS_MCP]);

    let mut cmd = sandbox.cmd();
    cmd.env("HDR_VAL", hdr_secret).args([
        "mcp",
        "login",
        "api",
        "--header",
        "X-Secret-Hdr",
        "--from-env",
        "HDR_VAL",
    ]);
    let hdr_login = output_of(&mut cmd);
    hdr_login.expect_ok("login --header --from-env");
    assert!(!hdr_login.stdout.contains(hdr_secret) && !hdr_login.stderr.contains(hdr_secret));

    let mut cmd = sandbox.cmd();
    cmd.env("STDIO_VAL", SECRET)
        .args(["mcp", "login", "local", "--from-env", "STDIO_VAL"]);
    let stdio_login = output_of(&mut cmd);
    stdio_login.expect_ok("stdio login --from-env");
    assert_no_secret(&stdio_login, "stdio login --from-env");

    let mut cmd = sandbox.cmd();
    cmd.env("ENV_HDR_VAR", "env-hdr-canary-42")
        .args(["mcp", "show", "api"]);
    let show = output_of(&mut cmd);
    show.expect_ok("show api");
    for needle in [
        "auth_header: X-API-Key",
        "auth_prefix: Key ",
        "X-Secret-Hdr=(stored: present)",
        "X-Tenant=(set)",
        "header_env: X-Env=ENV_HDR_VAR",
    ] {
        assert!(
            show.stdout.contains(needle),
            "missing {needle}: {}",
            show.stdout
        );
    }
    for leaked in [lit_secret, hdr_secret, "env-hdr-canary-42"] {
        assert!(!show.stdout.contains(leaked), "leaked {leaked}");
    }

    let list = sandbox.run_ok(&["list"]);
    let local_line = list
        .stdout
        .lines()
        .find(|line| line.starts_with("local"))
        .expect("local row");
    assert!(local_line.contains("stored"), "{local_line}");

    // Switching auth preserves headers and rejects conflicting header names.
    let conflict = sandbox.run(&["auth", "api", "--stored", "--auth-header", "x-tenant"]);
    conflict.expect_usage("conflicting auth header");
    sandbox.run_ok(&[
        "auth",
        "api",
        "--bearer-env",
        "DOCS_TOKEN",
        "--auth-header",
        "X-Auth-Token",
    ]);
    let doc = read_doc(&sandbox.config_path());
    let api = entry(&doc, "api");
    assert_eq!(api["auth"]["kind"].as_str(), Some("bearer_env"));
    assert_eq!(api["auth"]["header"].as_str(), Some("X-Auth-Token"));
    assert_eq!(api["headers"]["X-Tenant"].as_str(), Some(lit_secret));
    assert_eq!(api["header_env"]["X-Env"].as_str(), Some("ENV_HDR_VAR"));
}

#[test]
fn oauth_options_persist_and_no_browser_fails_fast_on_closed_loopback() {
    let sandbox = Sandbox::new();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
    let port = listener.local_addr().expect("local addr").port();
    drop(listener);
    let url = format!("http://127.0.0.1:{port}/mcp");

    sandbox.run_ok(&[
        "add",
        "oauthsrv",
        "--url",
        &url,
        "--oauth",
        "--client-id",
        "cid-app",
        "--client-secret-env",
        "OAUTH_CLIENT_SECRET",
        "--scope",
        "read",
        "--scope",
        "write",
        "--callback-port",
        "43123",
        "--login-timeout",
        "120",
    ]);

    let doc = read_doc(&sandbox.config_path());
    let auth = &entry(&doc, "oauthsrv")["auth"];
    assert_eq!(auth["kind"].as_str(), Some("oauth"));
    assert_eq!(auth["client_id"].as_str(), Some("cid-app"));
    assert_eq!(
        auth["client_secret_env"].as_str(),
        Some("OAUTH_CLIENT_SECRET")
    );
    assert_eq!(auth["callback_port"].as_integer(), Some(43123));
    assert_eq!(auth["login_timeout_secs"].as_integer(), Some(120));

    let mut cmd = sandbox.cmd();
    cmd.env("OAUTH_CLIENT_SECRET", SECRET)
        .args(["mcp", "show", "oauthsrv"]);
    let show = output_of(&mut cmd);
    show.expect_ok("show oauthsrv");
    for needle in [
        "client_id: cid-app",
        "client_secret_env: OAUTH_CLIENT_SECRET",
        "scopes: read write",
        "callback_port: 43123",
        "login_timeout_secs: 120",
    ] {
        assert!(
            show.stdout.contains(needle),
            "missing {needle}: {}",
            show.stdout
        );
    }
    assert_no_secret(&show, "show oauthsrv");

    let mut cmd = sandbox.cmd();
    cmd.env("OAUTH_CLIENT_SECRET", SECRET)
        .args(["mcp", "login", "oauthsrv", "--no-browser"]);
    let login = output_of(&mut cmd);
    login.expect(1, "oauth login --no-browser against closed loopback");
    assert_no_secret(&login, "oauth login --no-browser");
}

#[test]
fn test_resolves_bare_command_from_user_path() {
    let sandbox = Sandbox::new();
    let bin_dir = sandbox.root.join("bin");
    fs::create_dir_all(&bin_dir).expect("bin dir");
    let marker = sandbox.root.join("path-mock-started");
    let _mock = write_mock(&bin_dir, &marker);

    #[cfg(unix)]
    sandbox.run_ok(&["add", "mockpath", "--", "mock-mcp"]);
    #[cfg(windows)]
    sandbox.run_ok(&["add", "mockpath", "--", "sh.exe", _mock.to_str().unwrap()]);
    let missing = output_of(
        sandbox
            .cmd()
            .env("PATH", &sandbox.home)
            .args(["mcp", "test", "mockpath"]),
    );
    missing.expect(1, "bare command absent from PATH");
    assert!(
        missing.stderr.contains("was not found on PATH"),
        "{}",
        missing.stderr
    );

    #[cfg(windows)]
    let custom_path = test_shell().parent().unwrap().to_path_buf();
    #[cfg(unix)]
    let custom_path =
        std::env::join_paths([bin_dir.as_path(), Path::new("/usr/bin"), Path::new("/bin")])
            .expect("join PATH");
    let mut cmd = sandbox.cmd();
    cmd.env("PATH", &custom_path)
        .args(["mcp", "test", "mockpath"]);
    let probe = output_of(&mut cmd);
    probe.expect_ok("bare command resolved from PATH");
    assert!(
        probe.stdout.contains("mockpath: ok (2 tools discovered)"),
        "{}",
        probe.stdout
    );
    assert!(marker.exists(), "mock-mcp should have run from PATH");
}
