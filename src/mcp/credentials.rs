//! Persistent credential backend for MCP auth.
//!
//! Stored bearer tokens, native OAuth sessions, `@stored` stdio secrets and
//! `@stored` HTTP headers live either in the operating system keyring (Secret
//! Service through `/usr/bin/secret-tool` on Linux, login Keychain on macOS) or
//! in a private `0600` JSON file (`<config-dir>/mcp-auth/credentials.json` by
//! default, or a configured `credentials_path`). `auto` prefers the OS keyring
//! when available (unless `NEXI_DISABLE_KEYCHAIN` is `1`/`true`) and falls back
//! to the private file backend; `keyring` fails closed without a keyring;
//! `file` always uses the private file backend.
//!
//! Two advisory locks prevent deadlock and avoid blocking reads/writes during
//! slow network refreshes:
//! - `store.lock` serializes short metadata/read/write updates (never held
//!   across network calls).
//! - `refresh-<sha256>.lock` serializes per-key OAuth network refresh.

use crate::mcp::store::{CredentialsStore, Store, validate_credentials_path};
use crate::platform::PrivateMode;
#[cfg(windows)]
use crate::windows::fs_ops as platform_fs;
#[cfg(windows)]
use crate::windows::fs_ops::Errno;
#[cfg(windows)]
use crate::windows::fs_ops::{AtFlags, FlockOperation, Mode, OFlags};
#[cfg(unix)]
use rustix::fs as platform_fs;
#[cfg(unix)]
use rustix::fs::{AtFlags, FlockOperation, Mode, OFlags};
#[cfg(unix)]
use rustix::io::Errno;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::{ErrorKind, Read, Write};
#[cfg(unix)]
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
#[cfg(test)]
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering, compiler_fence};
use std::time::{Duration, Instant};

/// Keyring service name shared by every Nexi credential.
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) const SERVICE: &str = "nexi-agent";

/// Inclusive key length bound.
const MAX_KEY_BYTES: usize = 200;
/// Inclusive value length bound.
pub(crate) const MAX_VALUE_BYTES: usize = 64 * 1024;
/// Hard cap on the serialized JSON credential store file (1 MiB).
const MAX_STORE_FILE_BYTES: usize = 1_048_576;
/// Version tag stored inside the JSON credential file.
const STORE_FILE_VERSION: u32 = 1;
const AUTH_DIR_NAME: &str = "mcp-auth";
const DEFAULT_FILE_NAME: &str = "credentials.json";
const LOCKS_DIR_NAME: &str = "locks";
const STORE_LOCK_NAME: &str = "store.lock";
const DISABLE_KEYCHAIN_ENV: &str = "NEXI_DISABLE_KEYCHAIN";
/// Bounded wait for legacy per-key credential lock.
#[cfg(test)]
const LOCK_WAIT: Duration = Duration::from_secs(5);
/// Bounded wait for the shared store lock (short local I/O only).
const STORE_LOCK_WAIT: Duration = Duration::from_secs(10);
/// Bounded wait for a per-key OAuth network refresh lock.
const REFRESH_LOCK_WAIT: Duration = Duration::from_secs(20);
const LOCK_STEP: Duration = Duration::from_millis(10);
#[cfg(unix)]
const PRIVATE_DIR_MODE: u32 = 0o700;
#[cfg(unix)]
const PRIVATE_FILE_MODE: u32 = 0o600;
/// Bits that make an object writable by group or others.
#[cfg(unix)]
const SHARED_WRITE_BITS: u32 = 0o022;
/// Bits that make a credential file accessible to group or others.
#[cfg(unix)]
const GROUP_OTHER_BITS: u32 = 0o077;

static TEMP_SEQUENCE: AtomicU64 = AtomicU64::new(0);

/// Best-effort zeroing of temporary secret buffers without `unsafe`.
fn zeroize_bytes(bytes: &mut [u8]) {
    bytes.fill(0);
    compiler_fence(Ordering::SeqCst);
}

/// Configured credential backend selection and file/lock paths.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Location {
    pub mode: CredentialsStore,
    pub file_path: PathBuf,
    pub lock_dir: PathBuf,
}

/// Concrete backend chosen for a [`Location`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ActiveBackend {
    Keyring,
    File(PathBuf),
}

impl Location {
    /// Build a location from `mcp.toml`'s path plus optional mode and path override.
    pub(crate) fn from_config_path(
        config_path: &Path,
        mode: CredentialsStore,
        custom_path: Option<&str>,
    ) -> Result<Self, String> {
        let home = std::env::var_os("HOME")
            .filter(|value| !value.is_empty())
            .map(PathBuf::from);
        Self::from_config_path_with_home(config_path, mode, custom_path, home.as_deref())
    }

    fn from_config_path_with_home(
        config_path: &Path,
        mode: CredentialsStore,
        custom_path: Option<&str>,
        home: Option<&Path>,
    ) -> Result<Self, String> {
        let base_dir = config_path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let auth_dir = base_dir.join(AUTH_DIR_NAME);
        let lock_dir = auth_dir.join(LOCKS_DIR_NAME);
        let file_path = match custom_path {
            None => auth_dir.join(DEFAULT_FILE_NAME),
            Some(raw) => {
                validate_credentials_path(raw).map_err(|error| error.to_string())?;
                if let Some(rest) = raw.strip_prefix("~/") {
                    let home = home.ok_or_else(|| {
                        "could not determine the home directory for credentials_path".to_owned()
                    })?;
                    home.join(rest)
                } else {
                    PathBuf::from(raw)
                }
            }
        };
        Ok(Self {
            mode,
            file_path,
            lock_dir,
        })
    }

    /// Resolve a location by reading `credentials_store` / `credentials_path`
    /// from `store_path` (a missing file yields the default `auto` location).
    pub(crate) fn for_store(store_path: &Path) -> Result<Self, String> {
        let snapshot = Store::new(store_path.to_path_buf())
            .load()
            .map_err(|error| format!("could not read MCP configuration: {error}"))?;
        Self::from_config_path(
            store_path,
            snapshot.credentials_store(),
            snapshot.credentials_path(),
        )
    }

    /// Resolve the location for the default MCP configuration file.
    pub(crate) fn for_default() -> Result<Self, String> {
        #[cfg(test)]
        {
            test_support::default_location()
                .ok_or_else(|| "credential test backend is not installed".to_owned())
        }
        #[cfg(not(test))]
        {
            let path = crate::mcp::store::default_path().map_err(|error| error.to_string())?;
            Self::for_store(&path)
        }
    }

    /// Determine which backend is currently active for this location.
    pub(crate) fn active_backend(&self) -> Result<ActiveBackend, String> {
        match resolve_backend(self, true)? {
            #[cfg(not(test))]
            ResolvedBackend::Keyring => Ok(ActiveBackend::Keyring),
            #[cfg(test)]
            ResolvedBackend::Fake {
                unavailable_err: Some(err),
                ..
            } => Err(err),
            #[cfg(test)]
            ResolvedBackend::Fake {
                unavailable_err: None,
                ..
            } => Ok(ActiveBackend::Keyring),
            ResolvedBackend::File(path) => Ok(ActiveBackend::File(path)),
        }
    }

    /// Human-readable description of the active backend (safe for CLI/TUI).
    pub(crate) fn describe(&self) -> Result<String, String> {
        match self.active_backend()? {
            ActiveBackend::Keyring => Ok("OS keyring".to_owned()),
            ActiveBackend::File(path) => Ok(format!("file ({})", path.display())),
        }
    }
}

/// Token proving the caller currently holds `store.lock` for a [`Location`].
pub(crate) struct StoreGuard {
    lock_dir: PathBuf,
    _file: File,
}

impl StoreGuard {
    fn check(&self, loc: &Location) -> Result<(), String> {
        if self.lock_dir == loc.lock_dir {
            Ok(())
        } else {
            Err("credential store lock mismatch".to_owned())
        }
    }
}

/// Acquire the shared store lock (`store.lock`) for short local metadata/store
/// operations. Never hold this lock across network requests or user prompts.
pub(crate) fn with_store_lock<T>(
    loc: &Location,
    f: impl FnOnce(&StoreGuard) -> Result<T, String>,
) -> Result<T, String> {
    ensure_private_dir(&loc.lock_dir)?;
    let dirfd = open_dir(&loc.lock_dir)?;
    let file = open_lock_file(&dirfd, &loc.lock_dir, STORE_LOCK_NAME)?;
    acquire_lock(&file, STORE_LOCK_WAIT)?;
    let guard = StoreGuard {
        lock_dir: loc.lock_dir.clone(),
        _file: file,
    };
    f(&guard)
}

/// Acquire the per-key OAuth refresh lock (`refresh-<sha256>.lock`). Safe to
/// hold across a network refresh call; acquire `with_store_lock` only inside
/// short read/write steps before and after the network call.
pub(crate) fn with_refresh_lock<T>(
    loc: &Location,
    key: &str,
    f: impl FnOnce() -> Result<T, String>,
) -> Result<T, String> {
    validate_key(key)?;
    ensure_private_dir(&loc.lock_dir)?;
    let dirfd = open_dir(&loc.lock_dir)?;
    let name = format!(
        "refresh-{}.lock",
        sha256_hex(format!("nexi.credential.refresh.v1\n{key}").as_bytes())
    );
    let _lock = open_lock_file(&dirfd, &loc.lock_dir, &name)?;
    acquire_lock(&_lock, REFRESH_LOCK_WAIT)?;
    f()
}

/// Read a stored credential while already holding [`StoreGuard`].
pub(crate) fn get_locked(
    loc: &Location,
    guard: &StoreGuard,
    key: &str,
) -> Result<Option<String>, String> {
    guard.check(loc)?;
    validate_key(key)?;
    backend_get(&resolve_backend(loc, false)?, key)
}

/// Store or replace a credential while already holding [`StoreGuard`].
pub(crate) fn set_locked(
    loc: &Location,
    guard: &StoreGuard,
    key: &str,
    value: &str,
) -> Result<(), String> {
    guard.check(loc)?;
    validate_key(key)?;
    validate_value(value)?;
    backend_set(&resolve_backend(loc, false)?, key, value)
}

/// Delete a stored credential while already holding [`StoreGuard`].
pub(crate) fn delete_locked(loc: &Location, guard: &StoreGuard, key: &str) -> Result<(), String> {
    guard.check(loc)?;
    validate_key(key)?;
    backend_delete(&resolve_backend(loc, false)?, key)
}

/// Read a stored credential from `loc` without creating directories or lock
/// files when absent. The file backend writes atomically, so unlocked reads
/// always observe a complete snapshot.
pub(crate) fn get_at(loc: &Location, key: &str) -> Result<Option<String>, String> {
    validate_key(key)?;
    backend_get(&resolve_backend(loc, false)?, key)
}

/// Store or replace a credential at `loc`, acquiring `store.lock` when needed.
#[cfg(test)]
pub(crate) fn set_at(loc: &Location, key: &str, value: &str) -> Result<(), String> {
    validate_key(key)?;
    validate_value(value)?;
    with_store_lock(loc, |guard| set_locked(loc, guard, key, value))
}

/// Delete a credential at `loc`, acquiring `store.lock` when needed.
#[cfg(test)]
pub(crate) fn delete_at(loc: &Location, key: &str) -> Result<(), String> {
    validate_key(key)?;
    with_store_lock(loc, |guard| delete_locked(loc, guard, key))
}

/// Read a stored credential value. `Ok(None)` means no entry exists.
#[cfg(test)]
pub(crate) fn get(key: &str) -> Result<Option<String>, String> {
    validate_key(key)?;
    current_backend()?.get(key)
}

/// Store or replace a credential value.
#[cfg(test)]
pub(crate) fn set(key: &str, value: &str) -> Result<(), String> {
    validate_key(key)?;
    validate_value(value)?;
    current_backend()?.set(key, value)
}

/// Delete a stored credential value. Deleting an absent entry succeeds.
#[cfg(test)]
pub(crate) fn delete(key: &str) -> Result<(), String> {
    validate_key(key)?;
    current_backend()?.delete(key)
}

/// True when an error string returned by this module indicates an unavailable,
/// locked, or unsafe credential store (as opposed to an invalid stored value).
pub(crate) fn is_unavailable_error(message: &str) -> bool {
    !is_malformed_value_error(message)
        && (message.starts_with("OS credential store is unavailable:")
            || message.starts_with("credential test backend is not installed")
            || message.starts_with("credential file ")
            || message.starts_with("credential directory ")
            || message.starts_with("credential path ")
            || message.starts_with("could not ")
            || message.starts_with("another process is updating these credentials"))
}

/// True when an error string returned by this module indicates the retrieved
/// value itself was empty, oversized, non-UTF-8, or otherwise malformed.
pub(crate) fn is_malformed_value_error(message: &str) -> bool {
    message.contains("stored credential is ")
}

/// Run `f` while holding the private cross-process advisory lock for `key`.
///
/// The lock coordinates read-modify-write sequences between cooperating Nexi
/// processes. Keep `f` short: do not perform network requests, user
/// interaction or unrelated blocking work inside it. The lock is released when
/// `f` returns or panics, and waiting is bounded.
#[cfg(test)]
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
         gnome-keyring or KWallet) in your desktop session, or set \
         credentials_store to \"auto\" or \"file\""
    }
    #[cfg(target_os = "macos")]
    {
        "Unlock the login keychain in Keychain Access, or set credentials_store \
         to \"auto\" or \"file\""
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        "This platform has no supported OS keyring backend; set credentials_store \
         to \"auto\" or \"file\""
    }
}

fn keychain_disabled_value(value: Option<&OsStr>) -> bool {
    value.is_some_and(|raw| {
        raw == "1"
            || raw
                .to_str()
                .is_some_and(|text| text.eq_ignore_ascii_case("true"))
    })
}

fn keychain_disabled() -> bool {
    keychain_disabled_value(std::env::var_os(DISABLE_KEYCHAIN_ENV).as_deref())
}

#[cfg(test)]
fn select_backend(
    loc: &Location,
    disabled: bool,
    probe_keyring: impl FnOnce() -> Result<(), String>,
) -> Result<ActiveBackend, String> {
    match loc.mode {
        CredentialsStore::File => Ok(ActiveBackend::File(loc.file_path.clone())),
        CredentialsStore::Keyring => {
            probe_keyring()?;
            Ok(ActiveBackend::Keyring)
        }
        CredentialsStore::Auto => {
            if !disabled && probe_keyring().is_ok() {
                Ok(ActiveBackend::Keyring)
            } else {
                Ok(ActiveBackend::File(loc.file_path.clone()))
            }
        }
    }
}

enum ResolvedBackend {
    #[cfg(not(test))]
    Keyring,
    #[cfg(test)]
    Fake {
        backend: Arc<dyn Backend>,
        unavailable_err: Option<String>,
    },
    File(PathBuf),
}

fn resolve_backend(loc: &Location, verify_keyring: bool) -> Result<ResolvedBackend, String> {
    if loc.mode == CredentialsStore::File {
        return Ok(ResolvedBackend::File(loc.file_path.clone()));
    }
    #[cfg(test)]
    {
        if let Some(ctx) = test_support::current() {
            return match loc.mode {
                CredentialsStore::File => unreachable!(),
                CredentialsStore::Keyring => Ok(ResolvedBackend::Fake {
                    backend: ctx.backend,
                    unavailable_err: ctx.unavailable_err,
                }),
                CredentialsStore::Auto => {
                    if ctx.pin_auto || (!keychain_disabled() && ctx.unavailable_err.is_none()) {
                        Ok(ResolvedBackend::Fake {
                            backend: ctx.backend,
                            unavailable_err: ctx.unavailable_err,
                        })
                    } else {
                        Ok(ResolvedBackend::File(loc.file_path.clone()))
                    }
                }
            };
        }
        let _ = verify_keyring;
        match loc.mode {
            CredentialsStore::File => unreachable!(),
            CredentialsStore::Keyring => Err("credential test backend is not installed".to_owned()),
            CredentialsStore::Auto => Ok(ResolvedBackend::File(loc.file_path.clone())),
        }
    }
    #[cfg(not(test))]
    {
        match loc.mode {
            CredentialsStore::File => unreachable!(),
            CredentialsStore::Keyring => {
                if verify_keyring {
                    platform_keyring_available()?;
                }
                Ok(ResolvedBackend::Keyring)
            }
            CredentialsStore::Auto => {
                if !keychain_disabled() && platform_keyring_available().is_ok() {
                    Ok(ResolvedBackend::Keyring)
                } else {
                    Ok(ResolvedBackend::File(loc.file_path.clone()))
                }
            }
        }
    }
}

fn backend_get(backend: &ResolvedBackend, key: &str) -> Result<Option<String>, String> {
    match backend {
        #[cfg(not(test))]
        ResolvedBackend::Keyring => platform_get(key),
        #[cfg(test)]
        ResolvedBackend::Fake { backend, .. } => backend.get(key),
        ResolvedBackend::File(path) => file_backend::get(path, key),
    }
}

fn backend_set(backend: &ResolvedBackend, key: &str, value: &str) -> Result<(), String> {
    match backend {
        #[cfg(not(test))]
        ResolvedBackend::Keyring => platform_set(key, value),
        #[cfg(test)]
        ResolvedBackend::Fake { backend, .. } => backend.set(key, value),
        ResolvedBackend::File(path) => file_backend::set(path, key, value),
    }
}

fn backend_delete(backend: &ResolvedBackend, key: &str) -> Result<(), String> {
    match backend {
        #[cfg(not(test))]
        ResolvedBackend::Keyring => platform_delete(key),
        #[cfg(test)]
        ResolvedBackend::Fake { backend, .. } => backend.delete(key),
        ResolvedBackend::File(path) => file_backend::delete(path, key),
    }
}

#[cfg(test)]
trait Backend: Send + Sync {
    fn get(&self, key: &str) -> Result<Option<String>, String>;
    fn set(&self, key: &str, value: &str) -> Result<(), String>;
    fn delete(&self, key: &str) -> Result<(), String>;
}

#[cfg(test)]
fn current_backend() -> Result<Arc<dyn Backend>, String> {
    test_support::current()
        .map(|ctx| ctx.backend)
        .ok_or_else(|| "credential test backend is not installed".to_owned())
}

#[cfg(test)]
fn lock_root() -> Result<PathBuf, String> {
    test_support::current()
        .map(|ctx| ctx.lock_dir)
        .ok_or_else(|| "credential test backend is not installed".to_owned())
}

#[cfg(all(not(test), target_os = "linux"))]
use secret_tool::{
    delete as platform_delete, get as platform_get, probe as platform_keyring_available,
    set as platform_set,
};

#[cfg(all(not(test), target_os = "macos"))]
use keychain::{
    delete as platform_delete, get as platform_get, probe as platform_keyring_available,
    set as platform_set,
};

#[cfg(all(not(test), not(any(target_os = "linux", target_os = "macos"))))]
fn platform_keyring_available() -> Result<(), String> {
    Err(store_unavailable(
        "no OS keyring backend is available on this platform",
    ))
}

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

#[cfg(all(not(test), not(any(target_os = "linux", target_os = "macos"))))]
fn platform_delete(_key: &str) -> Result<(), String> {
    Err(store_unavailable(
        "no OS keyring backend is available on this platform",
    ))
}

/// Private `0600` JSON file backend (`{"version":1,"entries":{...}}`).
mod file_backend {
    use super::*;

    #[derive(Serialize, Deserialize)]
    #[serde(deny_unknown_fields)]
    struct FileStore {
        version: u32,
        entries: BTreeMap<String, String>,
    }

    pub(super) fn get(path: &Path, key: &str) -> Result<Option<String>, String> {
        let Some(entries) = read_map(path)? else {
            return Ok(None);
        };
        let Some(value) = entries.get(key).cloned() else {
            return Ok(None);
        };
        validate_value(&value).map_err(|_| "stored credential is malformed".to_owned())?;
        Ok(Some(value))
    }

    pub(super) fn set(path: &Path, key: &str, value: &str) -> Result<(), String> {
        let mut entries = read_map(path)?.unwrap_or_default();
        entries.insert(key.to_owned(), value.to_owned());
        write_map(path, &entries)
    }

    pub(super) fn delete(path: &Path, key: &str) -> Result<(), String> {
        let Some(mut entries) = read_map(path)? else {
            return Ok(());
        };
        if entries.remove(key).is_none() {
            return Ok(());
        }
        write_map(path, &entries)
    }

    fn parent_and_name(path: &Path) -> Result<(&Path, &OsStr), String> {
        let parent = path
            .parent()
            .filter(|dir| !dir.as_os_str().is_empty())
            .ok_or_else(|| format!("credential file {} has no parent directory", path.display()))?;
        let name = path
            .file_name()
            .ok_or_else(|| format!("credential file {} has no file name", path.display()))?;
        Ok((parent, name))
    }

    fn read_map(path: &Path) -> Result<Option<BTreeMap<String, String>>, String> {
        let (dir, name) = parent_and_name(path)?;
        match fs::symlink_metadata(dir) {
            Ok(meta) => validate_private_dir(dir, &meta)?,
            Err(err) if err.kind() == ErrorKind::NotFound => return Ok(None),
            Err(err) => {
                return Err(format!(
                    "could not inspect credential directory {}: {err}",
                    dir.display()
                ));
            }
        }
        let dirfd = open_dir(dir)?;
        let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
        let fd = match platform_fs::openat(&dirfd, name, flags, Mode::empty()) {
            Ok(fd) => fd,
            Err(Errno::NOENT) => return Ok(None),
            Err(Errno::LOOP) => {
                return Err(format!(
                    "credential file {} is a symbolic link",
                    path.display()
                ));
            }
            Err(err) => {
                return Err(format!(
                    "could not open credential file {}: {}",
                    path.display(),
                    std::io::Error::from(err)
                ));
            }
        };
        let mut file = File::from(fd);
        let meta = file.metadata().map_err(|err| {
            format!(
                "could not inspect credential file {}: {err}",
                path.display()
            )
        })?;
        #[cfg(windows)]
        if !crate::windows::single(&file) {
            return Err("credential file has multiple hard links".into());
        }
        #[cfg(windows)]
        crate::windows::check_private(&file).map_err(|e| e.to_string())?;
        validate_file(path, &meta)?;
        let mut bytes = Vec::with_capacity(meta.len().min(MAX_STORE_FILE_BYTES as u64) as usize);
        let read_result = (&mut file)
            .take((MAX_STORE_FILE_BYTES + 1) as u64)
            .read_to_end(&mut bytes);
        if let Err(err) = read_result {
            zeroize_bytes(&mut bytes);
            return Err(format!(
                "could not read credential file {}: {err}",
                path.display()
            ));
        }
        if bytes.len() > MAX_STORE_FILE_BYTES {
            zeroize_bytes(&mut bytes);
            return Err(format!(
                "credential file {} exceeds 1 MiB; refusing to read",
                path.display()
            ));
        }
        let parsed = serde_json::from_slice::<FileStore>(&bytes);
        zeroize_bytes(&mut bytes);
        let store = parsed.map_err(|_| {
            format!(
                "credential file {} is corrupt; refusing to overwrite",
                path.display()
            )
        })?;
        if store.version != STORE_FILE_VERSION {
            return Err(format!(
                "credential file {} has unsupported version; refusing to overwrite",
                path.display()
            ));
        }
        Ok(Some(store.entries))
    }

    fn validate_file(path: &Path, meta: &fs::Metadata) -> Result<(), String> {
        if !meta.is_file() {
            return Err(format!(
                "credential file {} is not a regular file",
                path.display()
            ));
        }
        #[cfg(unix)]
        if meta.nlink() != 1 {
            return Err(format!(
                "credential file {} has multiple hard links",
                path.display()
            ));
        }
        #[cfg(unix)]
        if meta.uid() != current_uid() {
            return Err(format!(
                "credential file {} is owned by another user",
                path.display()
            ));
        }
        #[cfg(unix)]
        let mode = meta.mode() & 0o777;
        #[cfg(unix)]
        if mode & GROUP_OTHER_BITS != 0 {
            return Err(format!(
                "credential file {} has insecure permissions ({mode:04o}); run chmod 600 {}",
                path.display(),
                path.display()
            ));
        }
        if meta.len() > MAX_STORE_FILE_BYTES as u64 {
            return Err(format!(
                "credential file {} exceeds 1 MiB; refusing to read",
                path.display()
            ));
        }
        Ok(())
    }

    fn write_map(path: &Path, entries: &BTreeMap<String, String>) -> Result<(), String> {
        let (dir, name) = parent_and_name(path)?;
        ensure_private_dir(dir)?;
        let dirfd = open_dir(dir)?;
        let payload = FileStore {
            version: STORE_FILE_VERSION,
            entries: entries.clone(),
        };
        let mut bytes = serde_json::to_vec(&payload)
            .map_err(|_| "could not encode credential file".to_owned())?;
        if bytes.len() > MAX_STORE_FILE_BYTES {
            zeroize_bytes(&mut bytes);
            return Err(format!("credential file {} exceeds 1 MiB", path.display()));
        }
        let seq = TEMP_SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let temp = format!(
            ".{}.{}.{seq}.tmp",
            name.to_string_lossy(),
            std::process::id()
        );
        let flags =
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        let fd = match platform_fs::openat(&dirfd, temp.as_str(), flags, Mode::RUSR | Mode::WUSR) {
            Ok(fd) => fd,
            Err(err) => {
                zeroize_bytes(&mut bytes);
                return Err(format!(
                    "could not create temporary credential file for {}: {}",
                    path.display(),
                    std::io::Error::from(err)
                ));
            }
        };
        let mut file = File::from(fd);
        let write_result = (|| -> std::io::Result<()> {
            #[cfg(unix)]
            file.set_permissions(fs::Permissions::from_mode(PRIVATE_FILE_MODE))?;
            file.write_all(&bytes)?;
            file.sync_all()
        })();
        zeroize_bytes(&mut bytes);
        if let Err(err) = write_result {
            drop(file);
            let _ = platform_fs::unlinkat(&dirfd, temp.as_str(), AtFlags::empty());
            return Err(format!(
                "could not write credential file {}: {err}",
                path.display()
            ));
        }
        drop(file);
        if let Err(err) = platform_fs::renameat(&dirfd, temp.as_str(), &dirfd, name) {
            let _ = platform_fs::unlinkat(&dirfd, temp.as_str(), AtFlags::empty());
            return Err(format!(
                "could not replace credential file {}: {}",
                path.display(),
                std::io::Error::from(err)
            ));
        }
        #[cfg(unix)]
        rustix::fs::fsync(&dirfd).map_err(|err| {
            format!(
                "could not sync credential directory {}: {}",
                dir.display(),
                std::io::Error::from(err)
            )
        })?;
        Ok(())
    }
}

/// Linux Secret Service backend through the trusted `secret-tool` program.
#[cfg(target_os = "linux")]
#[cfg_attr(test, allow(dead_code))]
mod secret_tool {
    use super::{MAX_VALUE_BYTES, SERVICE, SHARED_WRITE_BITS, store_unavailable, zeroize_bytes};
    use std::fs;
    use std::io::{Read, Write};
    #[cfg(unix)]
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
    const PROBE_TIMEOUT: Duration = Duration::from_secs(2);
    const PROBE_KEY: &str = "nexi-agent-keyring-probe";
    const STDERR_LIMIT: usize = 1024;
    const STDOUT_LIMIT: usize = MAX_VALUE_BYTES + 2;

    /// Check whether a trusted `secret-tool` binary can reach an unlocked
    /// Secret Service over `DBUS_SESSION_BUS_ADDRESS`.
    pub(super) fn probe() -> Result<(), String> {
        let tool = resolve_tool()?;
        let mut output = run_with_timeout(
            &tool,
            &[
                "lookup",
                ATTRIBUTE_SERVICE,
                SERVICE,
                ATTRIBUTE_USERNAME,
                PROBE_KEY,
            ],
            None,
            PROBE_TIMEOUT,
        )?;
        let result = interpret_probe(&output);
        zeroize_bytes(&mut output.stdout);
        result
    }

    fn interpret_probe(output: &ToolOutput) -> Result<(), String> {
        if output.status.success()
            || (exit_code(&output.status) == Some(1) && stderr_is_silent(&output.stderr))
        {
            Ok(())
        } else {
            Err(failed("probe", &output.status))
        }
    }

    pub(super) fn get(key: &str) -> Result<Option<String>, String> {
        let tool = resolve_tool()?;
        let mut output = run(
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
        let result = interpret_lookup(&output);
        zeroize_bytes(&mut output.stdout);
        result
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
        // Apply the same bus requirement to direct operations and probes.
        // Otherwise GLib can discover a desktop bus through XDG_RUNTIME_DIR.
        let has_bus =
            std::env::var_os("DBUS_SESSION_BUS_ADDRESS").is_some_and(|value| !value.is_empty());
        if !has_bus {
            return Err(store_unavailable("DBUS_SESSION_BUS_ADDRESS is not set"));
        }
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
                let mut bytes = bytes.to_vec();
                Some(thread::spawn(move || {
                    let _ = pipe.write_all(&bytes);
                    let _ = pipe.flush();
                    zeroize_bytes(&mut bytes);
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
        #[cfg(unix)]
        use std::os::unix::fs::PermissionsExt;
        #[cfg(unix)]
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
            #[cfg(unix)]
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
            #[cfg(unix)]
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
            #[cfg(unix)]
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
    const PROBE_KEY: &str = "nexi-agent-keyring-probe";

    pub(super) fn probe() -> Result<(), String> {
        let _no_prompt = no_prompt()?;
        match generic_password(PasswordOptions::new_generic_password(SERVICE, PROBE_KEY)) {
            Ok(_) => Ok(()),
            Err(error) if error.code() == ERR_SEC_ITEM_NOT_FOUND => Ok(()),
            Err(error) => Err(failed("probe", &error)),
        }
    }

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
#[cfg(test)]
fn lock_dir_for_home(home: &Path) -> PathBuf {
    home.join(crate::storage::ROOT).join("credential-locks")
}

#[cfg(test)]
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

#[cfg(unix)]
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
                match fs::DirBuilder::new().private_mode(0o700).create(level) {
                    Ok(()) => {
                        let fd = platform_fs::open(
                            level,
                            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                            Mode::empty(),
                        )
                        .map_err(|error| lock_io("protect", level, &std::io::Error::from(error)))?;
                        #[cfg(windows)]
                        crate::windows::check_private(&File::from(fd))
                            .map_err(|e| e.to_string())?;
                        #[cfg(unix)]
                        let file = File::from(fd);
                        #[cfg(unix)]
                        file.set_permissions(fs::Permissions::from_mode(PRIVATE_DIR_MODE))
                            .map_err(|error| lock_io("protect", level, &error))?;
                    }
                    Err(error) if error.kind() == ErrorKind::AlreadyExists => {
                        let metadata = fs::symlink_metadata(level)
                            .map_err(|error| lock_io("inspect", level, &error))?;
                        validate_private_dir(level, &metadata)?;
                    }
                    Err(error) => return Err(lock_io("create", level, &error)),
                }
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
            "credential path {} is not a private directory",
            dir.display()
        ));
    }
    #[cfg(unix)]
    if metadata.uid() != current_uid() {
        return Err(format!(
            "credential directory {} is owned by another user",
            dir.display()
        ));
    }
    #[cfg(unix)]
    if metadata.mode() & SHARED_WRITE_BITS != 0 {
        return Err(format!(
            "credential directory {} is writable by other users",
            dir.display()
        ));
    }
    Ok(())
}

fn open_dir(dir: &Path) -> Result<File, String> {
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let fd = platform_fs::open(dir, flags, Mode::empty())
        .map_err(|error| lock_io("open", dir, &std::io::Error::from(error)))?;
    let file = File::from(fd);
    #[cfg(windows)]
    crate::windows::check_private(&file).map_err(|e| e.to_string())?;
    let metadata = file
        .metadata()
        .map_err(|error| lock_io("inspect", dir, &error))?;
    validate_private_dir(dir, &metadata)?;
    Ok(file)
}

fn open_lock_file(dirfd: &File, dir: &Path, name: &str) -> Result<File, String> {
    let flags = OFlags::RDWR | OFlags::CREATE | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let mut attempt = 0;
    let fd = loop {
        match platform_fs::openat(dirfd, name, flags, Mode::RUSR | Mode::WUSR) {
            Ok(fd) => break fd,
            // macOS/APFS can spuriously return `ENOENT` when concurrent callers
            // race on `openat(..., O_CREAT | O_NOFOLLOW)` for the same file.
            Err(Errno::NOENT) if attempt < 8 => {
                attempt += 1;
                std::thread::yield_now();
            }
            Err(Errno::LOOP) => {
                return Err(format!(
                    "credential lock file {} is a symbolic link",
                    dir.join(name).display()
                ));
            }
            Err(error) => {
                return Err(lock_io(
                    "open",
                    &dir.join(name),
                    &std::io::Error::from(error),
                ));
            }
        }
    };
    let file = File::from(fd);
    let path = dir.join(name);
    let metadata = file
        .metadata()
        .map_err(|error| lock_io("inspect", &path, &error))?;
    if !metadata.is_file() || !private_file!(metadata, file, SHARED_WRITE_BITS) {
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
        match platform_fs::flock(file, FlockOperation::NonBlockingLockExclusive) {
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

    pub(super) struct TestContext {
        pub(super) backend: Arc<dyn Backend>,
        pub(super) unavailable_err: Option<String>,
        pub(super) pin_auto: bool,
        pub(super) lock_dir: PathBuf,
        pub(super) default_store_path: PathBuf,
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
    /// Overrides both `auto` and `keyring` modes directly so existing
    /// unavailable-store tests continue to observe `backend`.
    pub(crate) fn with_fake_backend<T>(backend: Arc<FakeBackend>, f: impl FnOnce() -> T) -> T {
        let dir = crate::mcp::private_temp::tempdir().expect("credential test directory");
        with_fake_backend_in(dir.path().join("credential-locks"), backend, f)
    }

    /// Install `backend` and an explicit lock directory for `f`.
    pub(crate) fn with_fake_backend_in<T>(
        lock_dir: impl AsRef<Path>,
        backend: Arc<FakeBackend>,
        f: impl FnOnce() -> T,
    ) -> T {
        install(lock_dir.as_ref(), backend, true, f)
    }

    /// Install `backend` as the simulated OS keyring probe: `auto` falls back
    /// to the file backend when `backend` is unavailable, while `keyring`
    /// fails closed.
    pub(crate) fn with_keyring_probe<T>(
        lock_dir: impl AsRef<Path>,
        backend: Arc<FakeBackend>,
        f: impl FnOnce() -> T,
    ) -> T {
        install(lock_dir.as_ref(), backend, false, f)
    }

    fn install<T>(
        lock_dir: &Path,
        backend: Arc<FakeBackend>,
        pin_auto: bool,
        f: impl FnOnce() -> T,
    ) -> T {
        let unavailable_err = backend.unavailable.as_deref().map(store_unavailable);
        let default_store_path = lock_dir
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or(lock_dir)
            .join("mcp.toml");
        let backend: Arc<dyn Backend> = backend;
        let context = TestContext {
            backend,
            unavailable_err,
            pin_auto,
            lock_dir: lock_dir.to_path_buf(),
            default_store_path,
        };
        CONTEXTS.with(|contexts| contexts.borrow_mut().push(context));
        let _guard = Guard;
        f()
    }

    pub(super) fn current() -> Option<TestContext> {
        CONTEXTS.with(|contexts| {
            contexts.borrow().last().map(|context| TestContext {
                backend: Arc::clone(&context.backend),
                unavailable_err: context.unavailable_err.clone(),
                pin_auto: context.pin_auto,
                lock_dir: context.lock_dir.clone(),
                default_store_path: context.default_store_path.clone(),
            })
        })
    }

    pub(crate) fn default_store_path() -> Option<PathBuf> {
        CONTEXTS.with(|contexts| {
            contexts
                .borrow()
                .last()
                .map(|context| context.default_store_path.clone())
        })
    }

    pub(super) fn default_location() -> Option<Location> {
        CONTEXTS.with(|contexts| {
            contexts.borrow().last().map(|context| Location {
                mode: CredentialsStore::Auto,
                file_path: context
                    .default_store_path
                    .parent()
                    .unwrap_or_else(|| Path::new("."))
                    .join(AUTH_DIR_NAME)
                    .join(DEFAULT_FILE_NAME),
                lock_dir: context.lock_dir.clone(),
            })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::{FakeBackend, with_fake_backend, with_fake_backend_in};
    use super::*;
    use crate::mcp::private_temp as tempfile;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, mpsc};
    use std::thread;

    #[cfg(unix)]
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
        #[cfg(unix)]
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
            #[cfg(unix)]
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
        #[cfg(unix)]
        let shared = dir.path().join("shared-locks");
        #[cfg(unix)]
        {
            fs::create_dir(&shared).unwrap();
            #[cfg(unix)]
            fs::set_permissions(&shared, fs::Permissions::from_mode(0o777)).unwrap();
            let error = with_lock_at(&shared, "mcp-auth-abc", Duration::from_millis(50), || {
                Ok::<_, String>(())
            })
            .unwrap_err();
            assert!(error.contains("writable by other users"), "{error}");
        }

        let real = dir.path().join("real-locks");
        fs::create_dir(&real).unwrap();
        #[cfg(unix)]
        fs::set_permissions(&real, fs::Permissions::from_mode(0o700)).unwrap();
        let link = dir.path().join("link-locks");
        crate::platform::symlink(&real, &link).unwrap();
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

    #[test]
    fn location_defaults_and_tilde_expansion() {
        let config = Path::new("/home/tester/.config/nexi-agent/mcp.toml");
        let home = Path::new("/home/tester");
        let loc =
            Location::from_config_path_with_home(config, CredentialsStore::Auto, None, Some(home))
                .unwrap();
        assert_eq!(
            loc.file_path,
            Path::new("/home/tester/.config/nexi-agent/mcp-auth/credentials.json")
        );
        assert_eq!(
            loc.lock_dir,
            Path::new("/home/tester/.config/nexi-agent/mcp-auth/locks")
        );

        let expanded = Location::from_config_path_with_home(
            config,
            CredentialsStore::File,
            Some("~/.nexi-agent/creds.json"),
            Some(home),
        )
        .unwrap();
        assert_eq!(
            expanded.file_path,
            Path::new("/home/tester/.nexi-agent/creds.json")
        );
        assert!(
            Location::from_config_path_with_home(
                config,
                CredentialsStore::File,
                Some("~/creds.json"),
                None,
            )
            .is_err()
        );
        let abs = Location::from_config_path_with_home(
            config,
            CredentialsStore::File,
            Some("/var/lib/nexi/creds.json"),
            None,
        )
        .unwrap();
        assert_eq!(abs.file_path, Path::new("/var/lib/nexi/creds.json"));
    }

    #[test]
    fn file_backend_roundtrip_and_hardening() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("cfg").join("mcp.toml");
        let loc = Location::from_config_path(&config, CredentialsStore::File, None).unwrap();

        // Missing file returns None without creating directories.
        assert_eq!(get_at(&loc, "mcp-auth-1").unwrap(), None);
        assert!(!dir.path().join("cfg").exists());

        // Write creates 0700 dirs and 0600 file, no temp left behind.
        set_at(&loc, "mcp-auth-1", "secret-val-1").unwrap();
        #[cfg(unix)]
        assert_eq!(mode(loc.file_path.parent().unwrap()), 0o700);
        #[cfg(unix)]
        assert_eq!(mode(&loc.file_path), 0o600);
        assert_eq!(
            get_at(&loc, "mcp-auth-1").unwrap().as_deref(),
            Some("secret-val-1")
        );
        assert!(
            loc.describe()
                .unwrap()
                .contains(loc.file_path.to_str().unwrap())
        );

        // Overly permissive mode is rejected with a chmod 600 hint.
        #[cfg(unix)]
        {
            fs::set_permissions(&loc.file_path, fs::Permissions::from_mode(0o640)).unwrap();
            let err = get_at(&loc, "mcp-auth-1").unwrap_err();
            assert!(err.contains("chmod 600"), "{err}");
            assert!(set_at(&loc, "mcp-auth-2", "v2").is_err());
            fs::set_permissions(&loc.file_path, fs::Permissions::from_mode(0o600)).unwrap();
        }

        // Hard link is rejected.
        let hard = loc.file_path.with_file_name("hard.json");
        fs::hard_link(&loc.file_path, &hard).unwrap();
        assert!(
            get_at(&loc, "mcp-auth-1")
                .unwrap_err()
                .contains("hard links")
        );
        fs::remove_file(&hard).unwrap();

        // Symlink is rejected.
        let real = loc.file_path.with_file_name("real.json");
        fs::rename(&loc.file_path, &real).unwrap();
        crate::platform::symlink(&real, &loc.file_path).unwrap();
        assert!(
            get_at(&loc, "mcp-auth-1")
                .unwrap_err()
                .contains("symbolic link")
        );
        fs::remove_file(&loc.file_path).unwrap();
        fs::rename(&real, &loc.file_path).unwrap();

        // Corrupt JSON is rejected and never overwritten.
        fs::write(&loc.file_path, b"not json { SECRET_CANARY").unwrap();
        let err = set_at(&loc, "mcp-auth-2", "v2").unwrap_err();
        assert!(err.contains("corrupt"), "{err}");
        assert!(!err.contains("SECRET_CANARY"), "{err}");
        assert_eq!(
            fs::read(&loc.file_path).unwrap(),
            b"not json { SECRET_CANARY"
        );

        // Unknown version is rejected and never overwritten.
        fs::write(&loc.file_path, br#"{"version":99,"entries":{}}"#).unwrap();
        let err = delete_at(&loc, "mcp-auth-1").unwrap_err();
        assert!(err.contains("unsupported version"), "{err}");
        assert_eq!(
            fs::read(&loc.file_path).unwrap(),
            br#"{"version":99,"entries":{}}"#
        );

        // Fresh valid file supports delete idempotently.
        fs::remove_file(&loc.file_path).unwrap();
        set_at(&loc, "mcp-auth-1", "v1").unwrap();
        delete_at(&loc, "mcp-auth-1").unwrap();
        assert_eq!(get_at(&loc, "mcp-auth-1").unwrap(), None);
        delete_at(&loc, "mcp-auth-1").unwrap();
    }

    #[test]
    fn auto_fallback_and_keyring_fail_closed() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("mcp.toml");
        let auto_loc = Location::from_config_path(&config, CredentialsStore::Auto, None).unwrap();
        let ring_loc =
            Location::from_config_path(&config, CredentialsStore::Keyring, None).unwrap();

        assert!(keychain_disabled_value(Some(OsStr::new("1"))));
        assert!(keychain_disabled_value(Some(OsStr::new("true"))));
        assert!(keychain_disabled_value(Some(OsStr::new("TRUE"))));
        assert!(!keychain_disabled_value(Some(OsStr::new("0"))));
        assert!(!keychain_disabled_value(None));

        assert_eq!(
            select_backend(&auto_loc, true, || Ok(())).unwrap(),
            ActiveBackend::File(auto_loc.file_path.clone())
        );
        assert_eq!(
            select_backend(&auto_loc, false, || Err("no bus".into())).unwrap(),
            ActiveBackend::File(auto_loc.file_path.clone())
        );
        assert_eq!(
            select_backend(&auto_loc, false, || Ok(())).unwrap(),
            ActiveBackend::Keyring
        );
        assert!(select_backend(&ring_loc, false, || Err("no bus".into())).is_err());

        // Via with_keyring_probe: unavailable keyring falls back to file for Auto,
        // fails closed for Keyring.
        let lock_dir = dir.path().join("probe-locks");
        let down = FakeBackend::unavailable("no session bus");
        test_support::with_keyring_probe(&lock_dir, down, || {
            assert_eq!(
                auto_loc.active_backend().unwrap(),
                ActiveBackend::File(auto_loc.file_path.clone())
            );
            set_at(&auto_loc, "mcp-auth-a", "file-secret").unwrap();
            assert_eq!(
                get_at(&auto_loc, "mcp-auth-a").unwrap().as_deref(),
                Some("file-secret")
            );
            assert!(ring_loc.active_backend().is_err());
            assert!(get_at(&ring_loc, "mcp-auth-a").is_err());
        });
    }

    #[test]
    fn store_and_refresh_locks_are_independent() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("mcp.toml");
        let loc = Location::from_config_path(&config, CredentialsStore::File, None).unwrap();

        with_refresh_lock(&loc, "mcp-auth-k1", || {
            // While refresh lock for k1 is held, store lock and refresh lock for k2 are free.
            with_store_lock(&loc, |guard| {
                set_locked(&loc, guard, "mcp-auth-k1", "val1")?;
                assert_eq!(
                    get_locked(&loc, guard, "mcp-auth-k1")?.as_deref(),
                    Some("val1")
                );
                Ok(())
            })?;
            with_refresh_lock(&loc, "mcp-auth-k2", || Ok(()))?;
            Ok(())
        })
        .unwrap();
    }
}
