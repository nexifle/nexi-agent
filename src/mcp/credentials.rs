//! Secure persistent credential backend for MCP auth.
//!
//! Stored bearer tokens and native OAuth material live only in the operating
//! system keyring: Secret Service through `/usr/bin/secret-tool` on Linux and
//! the login Keychain through the Security Framework on macOS. There is no
//! environment, command line, configuration or plaintext-file fallback. When
//! the OS keyring is missing, locked or unreachable, calls fail closed with an
//! actionable message and Nexi stays usable.
//!
//! Values are opaque UTF-8 strings owned by the caller. Keys are opaque ASCII
//! identifiers that never contain secret bytes. A bounded, private advisory
//! lock serializes read-modify-write sequences across cooperating Nexi
//! processes.

use std::fs::{self, File};
use std::io::ErrorKind;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use rustix::fs::{FlockOperation, Mode, OFlags};
use rustix::io::Errno;

/// Keyring service name shared by every Nexi credential.
pub(crate) const SERVICE: &str = "nexi-agent";

/// Inclusive key length bound.
const MAX_KEY_BYTES: usize = 200;
/// Inclusive value length bound.
const MAX_VALUE_BYTES: usize = 64 * 1024;
/// Bounded wait for the cooperating credential lock.
const LOCK_WAIT: Duration = Duration::from_secs(5);
const LOCK_STEP: Duration = Duration::from_millis(10);
const PRIVATE_DIR_MODE: u32 = 0o700;
const PRIVATE_FILE_MODE: u32 = 0o600;
/// Bits that make an object writable by group or others.
const SHARED_WRITE_BITS: u32 = 0o022;

/// Read a stored credential value. `Ok(None)` means no entry exists.
pub(crate) fn get(key: &str) -> Result<Option<String>, String> {
    validate_key(key)?;
    current_backend()?.get(key)
}

/// Store or replace a credential value.
pub(crate) fn set(key: &str, value: &str) -> Result<(), String> {
    validate_key(key)?;
    validate_value(value)?;
    current_backend()?.set(key, value)
}

/// Delete a stored credential value. Deleting an absent entry succeeds.
pub(crate) fn delete(key: &str) -> Result<(), String> {
    validate_key(key)?;
    current_backend()?.delete(key)
}

/// Run `f` while holding the private cross-process advisory lock for `key`.
///
/// The lock coordinates read-modify-write sequences between cooperating Nexi
/// processes. Keep `f` short: do not perform network requests, user
/// interaction or unrelated blocking work inside it. The lock is released when
/// `f` returns or panics, and waiting is bounded.
pub(crate) fn with_lock<T>(key: &str, f: impl FnOnce() -> Result<T, String>) -> Result<T, String> {
    validate_key(key)?;
    let lock_dir = lock_root()?;
    with_lock_at(&lock_dir, key, LOCK_WAIT, f)
}

fn validate_key(key: &str) -> Result<(), String> {
    let valid = !key.is_empty()
        && key.len() <= MAX_KEY_BYTES
        && key
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphanumeric)
        && key.as_bytes().get(1..).is_some_and(|rest| {
            rest.iter().all(|byte| {
                byte.is_ascii_alphanumeric()
                    || matches!(byte, b'.' | b'_' | b'-' | b'/' | b':' | b'+')
            })
        });
    if valid {
        Ok(())
    } else {
        Err(
            "invalid credential key: expected 1 to 200 ASCII characters starting \
             with a letter or digit, followed by letters, digits or . _ - / : +"
                .to_owned(),
        )
    }
}

fn validate_value(value: &str) -> Result<(), String> {
    if value.is_empty() || value.len() > MAX_VALUE_BYTES || value.chars().any(char::is_control) {
        Err(
            "invalid credential value: expected 1 to 65536 bytes of UTF-8 without \
             control characters"
                .to_owned(),
        )
    } else {
        Ok(())
    }
}

/// Safe, actionable failure text. Never includes a credential value.
fn store_unavailable(detail: &str) -> String {
    format!(
        "OS credential store is unavailable: {detail}. {}.",
        unavailable_hint()
    )
}

fn unavailable_hint() -> &'static str {
    #[cfg(target_os = "linux")]
    {
        "Install libsecret-tools and unlock a Secret Service provider (for example \
         gnome-keyring or KWallet) in your desktop session, then retry; Nexi does \
         not use plaintext credential files"
    }
    #[cfg(target_os = "macos")]
    {
        "Unlock the login keychain in Keychain Access, then retry; Nexi does not \
         use plaintext credential files"
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        "This platform has no supported OS keyring backend; Nexi does not use \
         plaintext credential files"
    }
}

trait Backend: Send + Sync {
    fn get(&self, key: &str) -> Result<Option<String>, String>;
    fn set(&self, key: &str, value: &str) -> Result<(), String>;
    fn delete(&self, key: &str) -> Result<(), String>;
}

#[cfg(not(test))]
fn current_backend() -> Result<Arc<dyn Backend>, String> {
    Ok(Arc::new(SystemBackend))
}

#[cfg(test)]
fn current_backend() -> Result<Arc<dyn Backend>, String> {
    test_support::current()
        .map(|(backend, _)| backend)
        .ok_or_else(|| "credential test backend is not installed".to_owned())
}

#[cfg(not(test))]
fn lock_root() -> Result<PathBuf, String> {
    default_lock_dir()
}

#[cfg(test)]
fn lock_root() -> Result<PathBuf, String> {
    test_support::current()
        .map(|(_, lock_dir)| lock_dir)
        .ok_or_else(|| "credential test backend is not installed".to_owned())
}

#[cfg(not(test))]
struct SystemBackend;

#[cfg(not(test))]
impl Backend for SystemBackend {
    fn get(&self, key: &str) -> Result<Option<String>, String> {
        platform_get(key)
    }

    fn set(&self, key: &str, value: &str) -> Result<(), String> {
        platform_set(key, value)
    }

    fn delete(&self, key: &str) -> Result<(), String> {
        platform_delete(key)
    }
}

#[cfg(all(not(test), target_os = "linux"))]
use secret_tool::{delete as platform_delete, get as platform_get, set as platform_set};

#[cfg(all(not(test), target_os = "macos"))]
use keychain::{delete as platform_delete, get as platform_get, set as platform_set};

#[cfg(all(not(test), not(any(target_os = "linux", target_os = "macos"))))]
fn platform_get(_key: &str) -> Result<Option<String>, String> {
    Err(store_unavailable(
        "no OS keyring backend is available on this platform",
    ))
}

#[cfg(all(not(test), not(any(target_os = "linux", target_os = "macos"))))]
fn platform_set(_key: &str, _value: &str) -> Result<(), String> {
    Err(store_unavailable(
        "no OS keyring backend is available on this platform",
    ))
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn platform_delete(_key: &str) -> Result<(), String> {
    Err(store_unavailable(
        "no OS keyring backend is available on this platform",
    ))
}

/// Linux Secret Service backend through the trusted `secret-tool` program.
#[cfg(target_os = "linux")]
#[cfg_attr(test, allow(dead_code))]
mod secret_tool {
    use super::{MAX_VALUE_BYTES, SERVICE, SHARED_WRITE_BITS, store_unavailable};
    use std::fs;
    use std::io::{Read, Write};
    use std::os::unix::fs::MetadataExt;
    use std::path::{Path, PathBuf};
    use std::process::{Command, ExitStatus, Stdio};
    use std::thread;
    use std::time::{Duration, Instant};

    const ATTRIBUTE_SERVICE: &str = "service";
    const ATTRIBUTE_USERNAME: &str = "username";
    const LABEL: &str = "--label=Nexi Agent credential";
    /// Only root-owned system directories are trusted; `PATH` is never used.
    const TRUSTED_DIRS: [&str; 3] = ["/usr/bin", "/usr/local/bin", "/bin"];
    /// Minimal environment needed to reach the session bus. No arbitrary
    /// process environment reaches the helper.
    const CHILD_ENV: [&str; 6] = [
        "DBUS_SESSION_BUS_ADDRESS",
        "XDG_RUNTIME_DIR",
        "HOME",
        "USER",
        "LOGNAME",
        "DISPLAY",
    ];
    const COMMAND_TIMEOUT: Duration = Duration::from_secs(10);
    const STDERR_LIMIT: usize = 1024;
    const STDOUT_LIMIT: usize = MAX_VALUE_BYTES + 2;

    pub(super) fn get(key: &str) -> Result<Option<String>, String> {
        let tool = resolve_tool()?;
        let output = run(
            &tool,
            &[
                "lookup",
                ATTRIBUTE_SERVICE,
                SERVICE,
                ATTRIBUTE_USERNAME,
                key,
            ],
            None,
        )?;
        interpret_lookup(&output)
    }

    pub(super) fn set(key: &str, value: &str) -> Result<(), String> {
        let tool = resolve_tool()?;
        let output = run(
            &tool,
            &[
                "store",
                LABEL,
                ATTRIBUTE_SERVICE,
                SERVICE,
                ATTRIBUTE_USERNAME,
                key,
            ],
            Some(value.as_bytes()),
        )?;
        interpret_write("store", &output)
    }

    pub(super) fn delete(key: &str) -> Result<(), String> {
        let tool = resolve_tool()?;
        let output = run(
            &tool,
            &["clear", ATTRIBUTE_SERVICE, SERVICE, ATTRIBUTE_USERNAME, key],
            None,
        )?;
        interpret_delete(&output)
    }

    fn interpret_lookup(output: &ToolOutput) -> Result<Option<String>, String> {
        if output.status.success() {
            if output.stdout.len() > MAX_VALUE_BYTES + 1 {
                return Err(store_unavailable("stored credential is too large"));
            }
            let mut text = String::from_utf8(output.stdout.clone())
                .map_err(|_| store_unavailable("stored credential is not valid UTF-8"))?;
            // `secret-tool lookup` ends the printed secret with one newline.
            if text.ends_with('\n') {
                text.pop();
                if text.ends_with('\r') {
                    text.pop();
                }
            }
            if text.is_empty() {
                return Err(store_unavailable("stored credential is empty"));
            }
            super::validate_value(&text)
                .map_err(|_| store_unavailable("stored credential is malformed"))?;
            return Ok(Some(text));
        }
        // A missing secret is exit status 1 without diagnostics.
        if exit_code(&output.status) == Some(1) && stderr_is_silent(&output.stderr) {
            return Ok(None);
        }
        Err(failed("lookup", &output.status))
    }

    fn interpret_delete(output: &ToolOutput) -> Result<(), String> {
        if output.status.success() {
            return Ok(());
        }
        if exit_code(&output.status) == Some(1) && stderr_is_silent(&output.stderr) {
            return Ok(());
        }
        Err(failed("clear", &output.status))
    }

    fn interpret_write(verb: &str, output: &ToolOutput) -> Result<(), String> {
        if output.status.success() {
            return Ok(());
        }
        Err(failed(verb, &output.status))
    }

    /// Fixed, safe failure text: helper stderr may carry untrusted content, so
    /// it is never echoed, even sanitized.
    fn failed(verb: &str, status: &ExitStatus) -> String {
        let status = exit_code(status).map_or_else(|| "signal".to_owned(), |code| code.to_string());
        store_unavailable(&format!(
            "secret-tool {verb} failed with exit status {status}"
        ))
    }

    fn stderr_is_silent(stderr: &[u8]) -> bool {
        stderr.iter().all(|byte| byte.is_ascii_whitespace())
    }

    fn exit_code(status: &ExitStatus) -> Option<i32> {
        status.code()
    }

    fn resolve_tool() -> Result<PathBuf, String> {
        for dir in TRUSTED_DIRS {
            let candidate = Path::new(dir).join("secret-tool");
            if trusted_executable(&candidate) {
                return Ok(candidate);
            }
        }
        Err(store_unavailable(
            "secret-tool was not found in a trusted system path (/usr/bin, /usr/local/bin or /bin)",
        ))
    }

    fn trusted_executable(path: &Path) -> bool {
        let Ok(metadata) = fs::metadata(path) else {
            return false;
        };
        if !metadata.is_file()
            || metadata.uid() != 0
            || metadata.mode() & 0o111 == 0
            || metadata.mode() & SHARED_WRITE_BITS != 0
        {
            return false;
        }
        let Some(parent) = path.parent() else {
            return false;
        };
        let Ok(parent_metadata) = fs::metadata(parent) else {
            return false;
        };
        parent_metadata.is_dir()
            && parent_metadata.uid() == 0
            && parent_metadata.mode() & SHARED_WRITE_BITS == 0
    }

    #[derive(Debug)]
    struct ToolOutput {
        status: ExitStatus,
        stdout: Vec<u8>,
        stderr: Vec<u8>,
    }

    fn run(tool: &Path, args: &[&str], stdin: Option<&[u8]>) -> Result<ToolOutput, String> {
        run_with_timeout(tool, args, stdin, COMMAND_TIMEOUT)
    }

    fn run_with_timeout(
        tool: &Path,
        args: &[&str],
        stdin: Option<&[u8]>,
        timeout: Duration,
    ) -> Result<ToolOutput, String> {
        let mut command = Command::new(tool);
        command.env_clear();
        for name in CHILD_ENV {
            if let Some(value) = std::env::var_os(name) {
                command.env(name, value);
            }
        }
        command.env("LC_ALL", "C");
        command.args(args);
        command.stdout(Stdio::piped()).stderr(Stdio::piped());
        command.stdin(if stdin.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        });
        let mut child = command
            .spawn()
            .map_err(|error| store_unavailable(&format!("could not start secret-tool: {error}")))?;

        let writer = match (stdin, child.stdin.take()) {
            (Some(bytes), Some(mut pipe)) => {
                let bytes = bytes.to_vec();
                Some(thread::spawn(move || {
                    let _ = pipe.write_all(&bytes);
                    let _ = pipe.flush();
                }))
            }
            _ => None,
        };
        let stdout_reader = child
            .stdout
            .take()
            .map(|pipe| thread::spawn(move || read_bounded(pipe, STDOUT_LIMIT)));
        let stderr_reader = child
            .stderr
            .take()
            .map(|pipe| thread::spawn(move || read_bounded(pipe, STDERR_LIMIT)));

        let deadline = Instant::now() + timeout;
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) => {
                    if Instant::now() >= deadline {
                        let _ = child.kill();
                        let _ = child.wait();
                        if let Some(handle) = writer {
                            let _ = handle.join();
                        }
                        if let Some(handle) = stdout_reader {
                            let _ = handle.join();
                        }
                        if let Some(handle) = stderr_reader {
                            let _ = handle.join();
                        }
                        return Err(store_unavailable(&format!(
                            "secret-tool did not answer within {}",
                            duration_label(timeout)
                        )));
                    }
                    thread::sleep(Duration::from_millis(5));
                }
                Err(error) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(store_unavailable(&format!(
                        "secret-tool wait failed: {error}"
                    )));
                }
            }
        };
        if let Some(handle) = writer {
            let _ = handle.join();
        }
        let stdout = stdout_reader
            .and_then(|handle| handle.join().ok())
            .unwrap_or_default();
        let stderr = stderr_reader
            .and_then(|handle| handle.join().ok())
            .unwrap_or_default();
        Ok(ToolOutput {
            status,
            stdout,
            stderr,
        })
    }

    fn duration_label(timeout: Duration) -> String {
        if timeout.subsec_nanos() == 0 {
            format!("{} seconds", timeout.as_secs())
        } else {
            format!("{} ms", timeout.as_millis())
        }
    }

    fn read_bounded<R: Read>(mut reader: R, limit: usize) -> Vec<u8> {
        let mut data = Vec::new();
        let mut buffer = [0u8; 4096];
        loop {
            match reader.read(&mut buffer) {
                Ok(0) => break,
                Ok(count) => {
                    if data.len() < limit {
                        let remaining = limit - data.len();
                        let take = remaining.min(count);
                        data.extend_from_slice(&buffer[..take]);
                    }
                }
                Err(_) => break,
            }
        }
        data
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use std::os::unix::fs::PermissionsExt;
        use std::os::unix::process::ExitStatusExt;

        fn status(code: i32) -> ExitStatus {
            ExitStatus::from_raw(code << 8)
        }

        fn output(code: i32, stdout: &[u8], stderr: &str) -> ToolOutput {
            ToolOutput {
                status: status(code),
                stdout: stdout.to_vec(),
                stderr: stderr.as_bytes().to_vec(),
            }
        }

        #[test]
        fn lookup_maps_present_absent_and_failures() {
            let present = output(0, b"token-123\n", "");
            assert_eq!(
                interpret_lookup(&present).unwrap().as_deref(),
                Some("token-123")
            );
            let bare = output(0, b"token-456", "");
            assert_eq!(
                interpret_lookup(&bare).unwrap().as_deref(),
                Some("token-456")
            );
            let absent = output(1, b"", "");
            assert_eq!(interpret_lookup(&absent).unwrap(), None);

            let busy = output(1, b"", "secret-canary cannot autolaunch\n");
            let error = interpret_lookup(&busy).unwrap_err();
            assert!(
                error.starts_with("OS credential store is unavailable:"),
                "{error}"
            );
            assert!(
                error.contains("secret-tool lookup failed with exit status 1"),
                "{error}"
            );
            assert!(!error.contains("secret-canary"), "leaked stderr: {error}");
            assert!(!error.contains('\n'), "{error}");

            let control = output(1, b"", "secret-canary\x1b[31mthing");
            let error = interpret_lookup(&control).unwrap_err();
            assert!(!error.contains("secret-canary"), "{error}");
            assert!(!error.contains('\u{1b}'), "{error}");

            let empty = output(0, b"", "");
            assert!(interpret_lookup(&empty).is_err());
            let malformed = output(0, b"two\nlines\n", "");
            assert!(interpret_lookup(&malformed).is_err());
            let oversized = output(0, &vec![b'a'; MAX_VALUE_BYTES + 2], "");
            assert!(interpret_lookup(&oversized).is_err());
        }

        #[test]
        fn delete_and_write_map_status_without_leaking_details() {
            assert!(interpret_delete(&output(0, b"", "")).is_ok());
            assert!(interpret_delete(&output(1, b"", "")).is_ok());
            let error = interpret_delete(&output(1, b"", "secret-canary dbus")).unwrap_err();
            assert!(
                error.starts_with("OS credential store is unavailable:"),
                "{error}"
            );
            assert!(
                error.contains("secret-tool clear failed with exit status 1"),
                "{error}"
            );
            assert!(!error.contains("secret-canary"), "{error}");
            assert!(interpret_write("store", &output(0, b"", "")).is_ok());
            let error =
                interpret_write("store", &output(1, b"", "secret-canary locked")).unwrap_err();
            assert!(
                error.contains("secret-tool store failed with exit status 1"),
                "{error}"
            );
            assert!(!error.contains("secret-canary"), "{error}");
        }

        #[test]
        fn trusted_executable_rejects_untrusted_files() {
            let dir = tempfile::tempdir().unwrap();
            let script = dir.path().join("secret-tool");
            fs::write(&script, "#!/bin/sh\n").unwrap();
            fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
            assert!(!trusted_executable(&script));
            assert!(!trusted_executable(&dir.path().join("missing")));
        }

        #[test]
        fn secret_is_passed_on_stdin_only() {
            let dir = tempfile::tempdir().unwrap();
            let script = dir.path().join("fake-secret-tool");
            fs::write(
                &script,
                "#!/bin/sh\n\
                 printf 'ARGS'\n\
                 for arg in \"$@\"; do printf ' [%s]' \"$arg\"; done\n\
                 printf '\\nSTDIN:'\n\
                 /bin/cat\n",
            )
            .unwrap();
            fs::set_permissions(&script, fs::Permissions::from_mode(0o700)).unwrap();
            let output = run(
                &script,
                &[
                    "store",
                    LABEL,
                    ATTRIBUTE_SERVICE,
                    SERVICE,
                    ATTRIBUTE_USERNAME,
                    "mcp-auth-key",
                ],
                Some(b"top-secret-value"),
            )
            .unwrap();
            assert!(output.status.success());
            let text = String::from_utf8(output.stdout).unwrap();
            let (arguments, stdin) = text.split_once("\nSTDIN:").unwrap();
            assert!(
                arguments.contains("[username] [mcp-auth-key]"),
                "{arguments}"
            );
            assert!(!arguments.contains("top-secret-value"), "{arguments}");
            assert_eq!(stdin, "top-secret-value");
        }

        #[test]
        fn bounded_timeout_kills_the_helper() {
            let dir = tempfile::tempdir().unwrap();
            let script = dir.path().join("slow-secret-tool");
            fs::write(&script, "#!/bin/sh\nwhile :; do :; done\n").unwrap();
            fs::set_permissions(&script, fs::Permissions::from_mode(0o700)).unwrap();
            let started = Instant::now();
            let error = run_with_timeout(&script, &["lookup"], None, Duration::from_millis(80))
                .unwrap_err();
            assert!(
                error.starts_with("OS credential store is unavailable:"),
                "{error}"
            );
            assert!(error.contains("did not answer within"), "{error}");
            assert!(started.elapsed() < Duration::from_secs(2));
        }
    }
}

/// macOS Keychain backend through the Security Framework (never argv).
#[cfg(target_os = "macos")]
#[cfg_attr(test, allow(dead_code))]
mod keychain {
    use super::{SERVICE, store_unavailable, validate_value};
    use security_framework::os::macos::keychain::SecKeychain;
    use security_framework::passwords::{
        PasswordOptions, delete_generic_password, generic_password, set_generic_password,
    };

    /// `errSecItemNotFound` from the Security Framework.
    const ERR_SEC_ITEM_NOT_FOUND: i32 = -25300;

    pub(super) fn get(key: &str) -> Result<Option<String>, String> {
        let _no_prompt = no_prompt()?;
        match generic_password(PasswordOptions::new_generic_password(SERVICE, key)) {
            Ok(bytes) => {
                let text = String::from_utf8(bytes)
                    .map_err(|_| store_unavailable("stored credential is not valid UTF-8"))?;
                validate_value(&text)
                    .map_err(|_| store_unavailable("stored credential is malformed"))?;
                Ok(Some(text))
            }
            Err(error) if error.code() == ERR_SEC_ITEM_NOT_FOUND => Ok(None),
            Err(error) => Err(failed("read", &error)),
        }
    }

    pub(super) fn set(key: &str, value: &str) -> Result<(), String> {
        let _no_prompt = no_prompt()?;
        set_generic_password(SERVICE, key, value.as_bytes())
            .map_err(|error| failed("write", &error))
    }

    pub(super) fn delete(key: &str) -> Result<(), String> {
        let _no_prompt = no_prompt()?;
        match delete_generic_password(SERVICE, key) {
            Ok(()) => Ok(()),
            Err(error) if error.code() == ERR_SEC_ITEM_NOT_FOUND => Ok(()),
            Err(error) => Err(failed("delete", &error)),
        }
    }

    /// Fail fast instead of showing a keychain prompt in front of the TUI.
    fn no_prompt()
    -> Result<security_framework::os::macos::keychain::KeychainUserInteractionLock, String> {
        SecKeychain::disable_user_interaction()
            .map_err(|error| failed("user interaction lock", &error))
    }

    /// Fixed, safe failure text: platform messages are never echoed.
    fn failed(verb: &str, error: &security_framework::base::Error) -> String {
        store_unavailable(&format!(
            "macOS Keychain {verb} failed with error code {}",
            error.code()
        ))
    }
}

/// Lock directory derived only from the home directory, so processes with
/// different `XDG_CONFIG_HOME` or `XDG_STATE_HOME` roots still share locks.
fn lock_dir_for_home(home: &Path) -> PathBuf {
    home.join(crate::storage::ROOT).join("credential-locks")
}

#[cfg(not(test))]
fn default_lock_dir() -> Result<PathBuf, String> {
    let home = std::env::home_dir()
        .ok_or_else(|| "could not determine the home directory for credential locks".to_owned())?;
    Ok(lock_dir_for_home(&home))
}

fn with_lock_at<T>(
    lock_dir: &Path,
    key: &str,
    wait: Duration,
    f: impl FnOnce() -> Result<T, String>,
) -> Result<T, String> {
    ensure_private_dir(lock_dir)?;
    let dirfd = open_dir(lock_dir)?;
    let name = format!(
        "{}.lock",
        sha256_hex(format!("nexi.credential.lock.v1\n{key}").as_bytes())
    );
    let lock = open_lock_file(&dirfd, lock_dir, &name)?;
    acquire_lock(&lock, wait)?;
    f()
}

fn sha256_hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;

    let digest = ring::digest::digest(&ring::digest::SHA256, bytes);
    let mut hex = String::with_capacity(64);
    for byte in digest.as_ref() {
        let _ = write!(hex, "{byte:02x}");
    }
    hex
}

fn current_uid() -> u32 {
    rustix::process::geteuid().as_raw()
}

fn ensure_private_dir(dir: &Path) -> Result<(), String> {
    match fs::symlink_metadata(dir) {
        Ok(metadata) => validate_private_dir(dir, &metadata),
        Err(error) if error.kind() == ErrorKind::NotFound => {
            let mut missing = Vec::new();
            let mut cursor = dir;
            loop {
                match fs::symlink_metadata(cursor) {
                    Ok(_) => break,
                    Err(error) if error.kind() == ErrorKind::NotFound => {
                        missing.push(cursor.to_path_buf());
                    }
                    Err(error) => return Err(lock_io("inspect", cursor, &error)),
                }
                match cursor.parent() {
                    Some(parent) if !parent.as_os_str().is_empty() => cursor = parent,
                    _ => break,
                }
            }
            for level in missing.iter().rev() {
                match fs::DirBuilder::new().mode(PRIVATE_DIR_MODE).create(level) {
                    Ok(()) => {}
                    Err(error) if error.kind() == ErrorKind::AlreadyExists => {}
                    Err(error) => return Err(lock_io("create", level, &error)),
                }
                fs::set_permissions(level, fs::Permissions::from_mode(PRIVATE_DIR_MODE))
                    .map_err(|error| lock_io("protect", level, &error))?;
            }
            let metadata =
                fs::symlink_metadata(dir).map_err(|error| lock_io("inspect", dir, &error))?;
            validate_private_dir(dir, &metadata)
        }
        Err(error) => Err(lock_io("inspect", dir, &error)),
    }
}

fn validate_private_dir(dir: &Path, metadata: &fs::Metadata) -> Result<(), String> {
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err(format!(
            "credential lock path {} is not a private directory",
            dir.display()
        ));
    }
    if metadata.uid() != current_uid() {
        return Err(format!(
            "credential lock directory {} is owned by another user",
            dir.display()
        ));
    }
    if metadata.mode() & SHARED_WRITE_BITS != 0 {
        return Err(format!(
            "credential lock directory {} is writable by other users",
            dir.display()
        ));
    }
    Ok(())
}

fn open_dir(dir: &Path) -> Result<File, String> {
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let fd = rustix::fs::open(dir, flags, Mode::empty())
        .map_err(|error| lock_io("open", dir, &std::io::Error::from(error)))?;
    let file = File::from(fd);
    let metadata = file
        .metadata()
        .map_err(|error| lock_io("inspect", dir, &error))?;
    validate_private_dir(dir, &metadata)?;
    Ok(file)
}

fn open_lock_file(dirfd: &File, dir: &Path, name: &str) -> Result<File, String> {
    let flags = OFlags::RDWR | OFlags::CREATE | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let fd = rustix::fs::openat(dirfd, name, flags, Mode::from_raw_mode(PRIVATE_FILE_MODE))
        .map_err(|error| match error {
            Errno::LOOP => format!(
                "credential lock file {} is a symbolic link",
                dir.join(name).display()
            ),
            error => lock_io("open", &dir.join(name), &std::io::Error::from(error)),
        })?;
    let file = File::from(fd);
    let path = dir.join(name);
    let metadata = file
        .metadata()
        .map_err(|error| lock_io("inspect", &path, &error))?;
    if !metadata.is_file()
        || metadata.nlink() != 1
        || metadata.uid() != current_uid()
        || metadata.mode() & SHARED_WRITE_BITS != 0
    {
        return Err(format!(
            "credential lock file {} is not a private regular file",
            path.display()
        ));
    }
    Ok(file)
}

fn acquire_lock(file: &File, wait: Duration) -> Result<(), String> {
    let deadline = Instant::now() + wait;
    loop {
        match rustix::fs::flock(file, FlockOperation::NonBlockingLockExclusive) {
            Ok(()) => return Ok(()),
            Err(error) if error == Errno::WOULDBLOCK || error == Errno::AGAIN => {
                if Instant::now() >= deadline {
                    return Err(
                        "another process is updating these credentials; try again shortly"
                            .to_owned(),
                    );
                }
                std::thread::sleep(LOCK_STEP);
            }
            Err(error) => {
                return Err(format!(
                    "could not lock credential file: {}",
                    std::io::Error::from(error)
                ));
            }
        }
    }
}

fn lock_io(action: &str, path: &Path, error: &std::io::Error) -> String {
    format!(
        "could not {action} credential lock path {}: {error}",
        path.display()
    )
}

/// Scoped isolated backend and lock directory for unit tests in this crate.
#[cfg(test)]
pub(crate) mod test_support {
    use super::*;
    use std::cell::RefCell;
    use std::collections::BTreeMap;
    use std::sync::Mutex;

    /// In-memory backend for tests. Never touches an OS keyring.
    pub(crate) struct FakeBackend {
        entries: Mutex<BTreeMap<String, String>>,
        unavailable: Option<String>,
    }

    impl FakeBackend {
        pub(crate) fn new() -> Arc<Self> {
            Arc::new(Self {
                entries: Mutex::new(BTreeMap::new()),
                unavailable: None,
            })
        }

        /// A backend that always fails with the given reason.
        pub(crate) fn unavailable(reason: &str) -> Arc<Self> {
            Arc::new(Self {
                entries: Mutex::new(BTreeMap::new()),
                unavailable: Some(reason.to_owned()),
            })
        }

        /// Snapshot of stored entries for assertions.
        pub(crate) fn snapshot(&self) -> BTreeMap<String, String> {
            self.entries.lock().expect("fake credential store").clone()
        }

        fn ready(&self) -> Result<(), String> {
            match &self.unavailable {
                Some(reason) => Err(store_unavailable(reason)),
                None => Ok(()),
            }
        }
    }

    impl Backend for FakeBackend {
        fn get(&self, key: &str) -> Result<Option<String>, String> {
            self.ready()?;
            Ok(self
                .entries
                .lock()
                .expect("fake credential store")
                .get(key)
                .cloned())
        }

        fn set(&self, key: &str, value: &str) -> Result<(), String> {
            self.ready()?;
            self.entries
                .lock()
                .expect("fake credential store")
                .insert(key.to_owned(), value.to_owned());
            Ok(())
        }

        fn delete(&self, key: &str) -> Result<(), String> {
            self.ready()?;
            self.entries
                .lock()
                .expect("fake credential store")
                .remove(key);
            Ok(())
        }
    }

    struct TestContext {
        backend: Arc<dyn Backend>,
        lock_dir: PathBuf,
    }

    thread_local! {
        static CONTEXTS: RefCell<Vec<TestContext>> = const { RefCell::new(Vec::new()) };
    }

    struct Guard;

    impl Drop for Guard {
        fn drop(&mut self) {
            CONTEXTS.with(|contexts| {
                contexts.borrow_mut().pop();
            });
        }
    }

    /// Install `backend` and a private temporary lock directory for `f`.
    pub(crate) fn with_fake_backend<T>(backend: Arc<FakeBackend>, f: impl FnOnce() -> T) -> T {
        let dir = tempfile::tempdir().expect("credential test directory");
        with_fake_backend_in(dir.path().join("credential-locks"), backend, f)
    }

    /// Install `backend` and an explicit lock directory for `f`.
    pub(crate) fn with_fake_backend_in<T>(
        lock_dir: impl AsRef<Path>,
        backend: Arc<FakeBackend>,
        f: impl FnOnce() -> T,
    ) -> T {
        let backend: Arc<dyn Backend> = backend;
        let context = TestContext {
            backend,
            lock_dir: lock_dir.as_ref().to_path_buf(),
        };
        CONTEXTS.with(|contexts| contexts.borrow_mut().push(context));
        let _guard = Guard;
        f()
    }

    pub(super) fn current() -> Option<(Arc<dyn Backend>, PathBuf)> {
        CONTEXTS.with(|contexts| {
            contexts
                .borrow()
                .last()
                .map(|context| (Arc::clone(&context.backend), context.lock_dir.clone()))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::{FakeBackend, with_fake_backend, with_fake_backend_in};
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, mpsc};
    use std::thread;

    fn mode(path: &Path) -> u32 {
        fs::symlink_metadata(path).expect("metadata").mode() & 0o777
    }

    #[test]
    fn keys_and_values_are_bounded_and_safe() {
        assert!(validate_key("mcp-auth-0123").is_ok());
        assert!(validate_key("mcp-stdio/server/APP/0123abcd").is_ok());
        assert!(validate_key("mcp-auth:key+1").is_ok());
        for bad in [
            "",
            "-leading",
            "/leading",
            "_leading",
            "has space",
            "line\nbreak",
            "unicode-é",
        ] {
            assert!(validate_key(bad).is_err(), "{bad:?}");
        }
        assert!(validate_key(&"a".repeat(MAX_KEY_BYTES)).is_ok());
        assert!(validate_key(&"a".repeat(MAX_KEY_BYTES + 1)).is_err());

        assert!(validate_value("token-123").is_ok());
        assert!(validate_value(r#"{"v":1,"token":"abc"}"#).is_ok());
        for bad in [
            "",
            "line\nbreak",
            "carriage\rreturn",
            "nul\0byte",
            "tab\there",
        ] {
            assert!(validate_value(bad).is_err(), "{bad:?}");
        }
        assert!(validate_value(&"a".repeat(MAX_VALUE_BYTES)).is_ok());
        assert!(validate_value(&"a".repeat(MAX_VALUE_BYTES + 1)).is_err());
    }

    #[test]
    fn fake_backend_roundtrip_is_isolated_and_idempotent() {
        let fake = FakeBackend::new();
        with_fake_backend(fake.clone(), || {
            assert_eq!(get("mcp-auth-abc").unwrap(), None);
            set("mcp-auth-abc", r#"{"v":1}"#).unwrap();
            assert_eq!(get("mcp-auth-abc").unwrap().as_deref(), Some(r#"{"v":1}"#));
            set("mcp-auth-abc", "token-2").unwrap();
            assert_eq!(get("mcp-auth-abc").unwrap().as_deref(), Some("token-2"));
            delete("mcp-auth-abc").unwrap();
            assert_eq!(get("mcp-auth-abc").unwrap(), None);
            delete("mcp-auth-abc").unwrap();
        });
        assert!(fake.snapshot().is_empty());
    }

    #[test]
    fn unavailable_backend_fails_closed_without_leaking_values() {
        let fake = FakeBackend::unavailable("session bus is not running");
        with_fake_backend(fake.clone(), || {
            let error = set("mcp-auth-abc", "super-secret-token").unwrap_err();
            assert!(
                error.starts_with("OS credential store is unavailable:"),
                "{error}"
            );
            assert!(error.contains("session bus is not running"), "{error}");
            assert!(!error.contains("super-secret-token"), "{error}");
            assert!(get("mcp-auth-abc").is_err());
            assert!(delete("mcp-auth-abc").is_err());
        });
        assert!(fake.snapshot().is_empty());
    }

    #[test]
    fn unscoped_test_calls_fail_closed() {
        assert!(get("mcp-auth-abc").is_err());
        assert!(set("mcp-auth-abc", "value").is_err());
        assert!(delete("mcp-auth-abc").is_err());
        assert!(with_lock("mcp-auth-abc", || Ok::<_, String>(())).is_err());
    }

    #[test]
    fn with_lock_uses_private_files_and_releases_after_error() {
        let fake = FakeBackend::new();
        let dir = tempfile::tempdir().unwrap();
        let lock_dir = dir.path().join("credential-locks");
        with_fake_backend_in(&lock_dir, fake, || {
            let failed: Result<(), String> = with_lock("mcp-auth-abc", || Err("boom".into()));
            assert_eq!(failed.unwrap_err(), "boom");
            assert_eq!(with_lock("mcp-auth-abc", || Ok::<_, String>(7)).unwrap(), 7);
            with_lock("mcp-auth-def", || Ok::<_, String>(())).unwrap();
        });
        assert_eq!(mode(&lock_dir), 0o700);
        let names: Vec<String> = fs::read_dir(&lock_dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names.len(), 2, "{names:?}");
        for name in &names {
            assert!(name.ends_with(".lock"), "{name}");
            let hash = name.trim_end_matches(".lock");
            assert_eq!(hash.len(), 64, "{name}");
            assert!(
                hash.chars()
                    .all(|ch| ch.is_ascii_hexdigit() && !ch.is_ascii_uppercase()),
                "{name}"
            );
            assert_eq!(mode(&lock_dir.join(name)), 0o600);
        }
    }

    #[test]
    fn with_lock_serializes_handles_and_times_out() {
        let dir = tempfile::tempdir().unwrap();
        let lock_dir = dir.path().join("credential-locks");
        let counter = Arc::new(AtomicUsize::new(0));
        let handles: Vec<_> = (0..2)
            .map(|_| {
                let lock_dir = lock_dir.clone();
                let counter = Arc::clone(&counter);
                thread::spawn(move || {
                    with_lock_at(&lock_dir, "mcp-auth-serialized", LOCK_WAIT, || {
                        thread::sleep(Duration::from_millis(80));
                        counter.fetch_add(1, Ordering::SeqCst);
                        Ok(())
                    })
                    .unwrap();
                })
            })
            .collect();
        for handle in handles {
            handle.join().unwrap();
        }
        assert_eq!(counter.load(Ordering::SeqCst), 2);

        let (tx, rx) = mpsc::channel();
        let held_dir = lock_dir.clone();
        let holder = thread::spawn(move || {
            with_lock_at(&held_dir, "mcp-auth-held", LOCK_WAIT, || {
                tx.send(()).unwrap();
                thread::sleep(Duration::from_millis(250));
                Ok(())
            })
            .unwrap();
        });
        rx.recv().unwrap();
        let started = Instant::now();
        let error = with_lock_at(
            &lock_dir,
            "mcp-auth-held",
            Duration::from_millis(60),
            || Ok::<_, String>(()),
        )
        .unwrap_err();
        assert!(started.elapsed() >= Duration::from_millis(50));
        assert!(
            error.contains("another process is updating these credentials"),
            "{error}"
        );
        holder.join().unwrap();
    }

    #[test]
    fn lock_paths_must_stay_private() {
        let dir = tempfile::tempdir().unwrap();
        let shared = dir.path().join("shared-locks");
        fs::create_dir(&shared).unwrap();
        fs::set_permissions(&shared, fs::Permissions::from_mode(0o777)).unwrap();
        let error = with_lock_at(&shared, "mcp-auth-abc", Duration::from_millis(50), || {
            Ok::<_, String>(())
        })
        .unwrap_err();
        assert!(error.contains("writable by other users"), "{error}");

        let real = dir.path().join("real-locks");
        fs::create_dir(&real).unwrap();
        fs::set_permissions(&real, fs::Permissions::from_mode(0o700)).unwrap();
        let link = dir.path().join("link-locks");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let error = with_lock_at(&link, "mcp-auth-abc", Duration::from_millis(50), || {
            Ok::<_, String>(())
        })
        .unwrap_err();
        assert!(error.contains("not a private directory"), "{error}");
    }

    #[test]
    fn lock_directory_ignores_xdg_roots() {
        let home = Path::new("/home/tester");
        assert_eq!(
            lock_dir_for_home(home),
            Path::new("/home/tester/.nexi-agent/credential-locks")
        );
    }
}
