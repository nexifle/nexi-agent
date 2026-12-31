//! Persistence for the MCP configuration file (contract C2).
//!
//! This module owns the file contract only: path resolution, the read-only
//! load path, the cooperating sibling lock, baseline conflict detection and
//! the atomic private write. Schema, validation, credentials and error shapes
//! live in the parent module.

use super::{Auth, Config, CredentialsStore, Error, Server, apply_operation};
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
use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::fs::{self, File};
use std::io::{ErrorKind, Read, Write};
#[cfg(unix)]
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// File name inside the Nexi configuration directory.
const FILE_NAME: &str = "mcp.toml";
/// Contract limit for the configuration document.
const MAX_FILE_BYTES: usize = 1 << 20;
/// Bounded wait for the cooperating writer lock.
const LOCK_WAIT: Duration = Duration::from_secs(2);
const LOCK_STEP: Duration = Duration::from_millis(10);
#[cfg(unix)]
const PRIVATE_FILE_MODE: u32 = 0o600;
#[cfg(unix)]
const PRIVATE_DIR_MODE: u32 = 0o700;
/// Bits that make an object writable by group or others.
#[cfg(unix)]
const SHARED_WRITE_BITS: u32 = 0o022;

/// Typed configuration operation. This module defines the shape; validation
/// and application (`validate`, `apply`) live in the parent module.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Operation {
    Add {
        name: String,
        server: Server,
    },
    Replace {
        name: String,
        server: Server,
    },
    SetAuth {
        name: String,
        auth: Auth,
    },
    Enable {
        name: String,
    },
    Disable {
        name: String,
    },
    Remove {
        name: String,
    },
    SetCredentialsStore {
        store: CredentialsStore,
        path: Option<String>,
    },
}

/// Resolve `mcp.toml` from the XDG config base and home directory (pure).
pub(crate) fn resolve_path(xdg_config_home: Option<&OsStr>, home: &Path) -> PathBuf {
    crate::config::resolve_config_path(xdg_config_home, home).with_file_name(FILE_NAME)
}

/// Resolve `mcp.toml` from the process environment without loading any
/// provider configuration.
pub(crate) fn default_path() -> Result<PathBuf, Error> {
    let home = match std::env::var_os("HOME") {
        Some(home) if !home.is_empty() => PathBuf::from(home),
        _ => {
            return Err(Error::Io {
                message: "could not determine the home directory".to_owned(),
            });
        }
    };
    let xdg: Option<OsString> = std::env::var_os("XDG_CONFIG_HOME");
    Ok(resolve_path(xdg.as_deref(), &home))
}

/// File identity observed when a snapshot was taken.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Identity {
    dev: u64,
    ino: u64,
}

/// What a snapshot was computed from: exact bytes plus identity, or absence.
#[derive(Clone, Debug, Default)]
struct Baseline {
    present: bool,
    bytes: Vec<u8>,
    identity: Option<Identity>,
}

impl PartialEq for Baseline {
    fn eq(&self, other: &Self) -> bool {
        self.present == other.present
            && self.identity == other.identity
            && self.bytes == other.bytes
    }
}

impl Eq for Baseline {}

/// Immutable, validated view of the configuration file.
#[derive(Clone, Debug)]
pub(crate) struct Snapshot {
    generation: u64,
    config: Config,
    baseline: Baseline,
}

impl PartialEq for Snapshot {
    fn eq(&self, other: &Self) -> bool {
        self.baseline == other.baseline
    }
}

impl Eq for Snapshot {}

impl Snapshot {
    /// Fresh, monotonic, never reused within the owning [`Store`].
    pub(crate) fn generation(&self) -> u64 {
        self.generation
    }

    pub(crate) fn credentials_store(&self) -> CredentialsStore {
        self.config.credentials_store
    }

    pub(crate) fn credentials_path(&self) -> Option<&str> {
        self.config.credentials_path.as_deref()
    }

    pub(crate) fn servers(&self) -> &BTreeMap<String, Server> {
        &self.config.servers
    }

    pub(crate) fn get(&self, name: &str) -> Option<&Server> {
        self.config.get(name)
    }

    /// Entries sorted by name (the configuration map is ordered).
    pub(crate) fn entries(&self) -> impl Iterator<Item = (&str, &Server)> {
        self.config
            .servers
            .iter()
            .map(|(name, server)| (name.as_str(), server))
    }

    /// True when the configuration file did not exist when observed.
    #[cfg(test)]
    pub(crate) fn missing(&self) -> bool {
        !self.baseline.present
    }

    /// Validate an operation against this snapshot without touching disk.
    #[cfg(test)]
    pub(crate) fn plan(&self, op: &Operation) -> Result<Config, Error> {
        op.apply(&self.config)
    }
}

/// Configuration file accessor bound to one path.
#[derive(Debug)]
pub(crate) struct Store {
    path: PathBuf,
    next_generation: AtomicU64,
}

impl Store {
    pub(crate) fn new(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            next_generation: AtomicU64::new(1),
        }
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    fn generation(&self) -> u64 {
        self.next_generation.fetch_add(1, Ordering::Relaxed)
    }

    /// Read-only load. A missing file is an empty configuration and nothing
    /// is created. An invalid or unsafe file rejects the whole snapshot.
    pub(crate) fn load(&self) -> Result<Snapshot, Error> {
        let baseline = read_observed(&self.path)?;
        self.snapshot_from(baseline)
    }

    /// Observe the file under the cooperating writer lock and run `f` on the
    /// fresh snapshot while the lock is still held, so no cooperating writer
    /// can commit between the observation and the decision `f` makes.
    ///
    /// Use this for admission checks. `f` must stay local and quick: never
    /// perform network or other blocking I/O inside it. The lock is released
    /// as soon as `f` returns. When the configuration directory does not
    /// exist there is nothing to serialize against and nothing is created;
    /// `f` then sees the empty snapshot.
    pub(crate) fn inspect_locked<T>(&self, f: impl FnOnce(&Snapshot) -> T) -> Result<T, Error> {
        let dir = parent_dir(&self.path);
        if !inspect_dir(dir)? {
            let snapshot = self.snapshot_from(Baseline::default())?;
            return Ok(f(&snapshot));
        }
        let dirfd = open_dir_fd(dir)?;
        let _lock = Lock::acquire(&dirfd, &self.path)?;
        let snapshot = self.snapshot_from(read_with(&dirfd, &self.path)?)?;
        Ok(f(&snapshot))
    }

    fn snapshot_from(&self, baseline: Baseline) -> Result<Snapshot, Error> {
        let config = if baseline.present {
            Config::from_bytes(&baseline.bytes)?
        } else {
            Config::empty()
        };
        Ok(Snapshot {
            generation: self.generation(),
            config,
            baseline,
        })
    }

    /// Read-modify-write under the cooperating sibling lock.
    ///
    /// With a `baseline` the observed file (presence, identity and exact
    /// bytes) must still match it before patching, otherwise the write is
    /// rejected as stale.
    pub(crate) fn commit(
        &self,
        baseline: Option<&Snapshot>,
        op: Operation,
    ) -> Result<Snapshot, Error> {
        ensure_private_dir(&self.path)?;
        let dirfd = open_dir_fd(parent_dir(&self.path))?;
        let _lock = Lock::acquire(&dirfd, &self.path)?;
        let observed = read_with(&dirfd, &self.path)?;
        if let Some(base) = baseline
            && base.baseline != observed
        {
            return Err(Error::Conflict {
                path: self.path.display().to_string(),
                message: "configuration changed on disk; reload and retry".to_owned(),
            });
        }
        let source = observed.present.then_some(observed.bytes.as_slice());
        let (bytes, config) = apply_operation(source, &op)?;
        if bytes.len() > MAX_FILE_BYTES {
            return Err(limit_error(&self.path));
        }
        let identity = write_replacement(&dirfd, &self.path, &bytes)?;
        Ok(Snapshot {
            generation: self.generation(),
            config,
            baseline: Baseline {
                present: true,
                bytes,
                identity: Some(identity),
            },
        })
    }

    /// Add a new entry; never overwrites an existing one.
    pub(crate) fn add(&self, name: &str, server: Server) -> Result<Snapshot, Error> {
        self.commit(
            None,
            Operation::Add {
                name: name.to_owned(),
                server,
            },
        )
    }

    /// Replace an entry only when `baseline` is still the observed file.
    #[cfg(test)]
    pub(crate) fn replace(
        &self,
        baseline: &Snapshot,
        name: &str,
        server: Server,
    ) -> Result<Snapshot, Error> {
        self.commit(
            Some(baseline),
            Operation::Replace {
                name: name.to_owned(),
                server,
            },
        )
    }

    pub(crate) fn remove(&self, name: &str) -> Result<Snapshot, Error> {
        self.commit(
            None,
            Operation::Remove {
                name: name.to_owned(),
            },
        )
    }

    /// Repeating the same state is a successful no-op.
    pub(crate) fn set_enabled(&self, name: &str, enabled: bool) -> Result<Snapshot, Error> {
        let op = if enabled {
            Operation::Enable {
                name: name.to_owned(),
            }
        } else {
            Operation::Disable {
                name: name.to_owned(),
            }
        };
        self.commit(None, op)
    }

    /// HTTP-only; a stdio entry is an operator usage error from `apply`.
    pub(crate) fn set_auth(&self, name: &str, auth: Auth) -> Result<Snapshot, Error> {
        self.commit(
            None,
            Operation::SetAuth {
                name: name.to_owned(),
                auth,
            },
        )
    }

    /// Update the configured credential store mode and optional file path.
    pub(crate) fn set_credentials_store(
        &self,
        store: CredentialsStore,
        path: Option<String>,
    ) -> Result<Snapshot, Error> {
        self.commit(None, Operation::SetCredentialsStore { store, path })
    }
}

// ---------------------------------------------------------------------------
// Safe file access
// ---------------------------------------------------------------------------

fn parent_dir(path: &Path) -> &Path {
    match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    }
}

fn file_name(path: &Path) -> Result<&OsStr, Error> {
    path.file_name().ok_or_else(|| Error::Unsafe {
        path: path.display().to_string(),
        message: "has no file name".to_owned(),
    })
}

fn io_at(path: &Path, err: std::io::Error) -> Error {
    Error::Io {
        message: format!("{}: {err}", path.display()),
    }
}

fn unsafe_at(path: &Path, message: &str) -> Error {
    Error::Unsafe {
        path: path.display().to_string(),
        message: message.to_owned(),
    }
}

fn limit_error(path: &Path) -> Error {
    Error::Limit {
        message: format!("{}: configuration exceeds 1 MiB", path.display()),
    }
}

#[cfg(unix)]
fn current_uid() -> u32 {
    rustix::process::geteuid().as_raw()
}

/// Directory safety: not a link, owned by us, not writable by others.
/// `Ok(false)` when the directory does not exist yet.
fn inspect_dir(dir: &Path) -> Result<bool, Error> {
    let meta = match fs::symlink_metadata(dir) {
        Ok(meta) => meta,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(false),
        Err(err) => return Err(io_at(dir, err)),
    };
    validate_dir(dir, &meta)?;
    Ok(true)
}

fn validate_dir(dir: &Path, meta: &fs::Metadata) -> Result<(), Error> {
    if meta.file_type().is_symlink() {
        return Err(unsafe_at(dir, "configuration directory is a symbolic link"));
    }
    if !meta.is_dir() {
        return Err(unsafe_at(dir, "configuration path is not a directory"));
    }
    #[cfg(unix)]
    if meta.uid() != current_uid() {
        return Err(unsafe_at(
            dir,
            "configuration directory is owned by another user",
        ));
    }
    #[cfg(unix)]
    if meta.mode() & SHARED_WRITE_BITS != 0 {
        return Err(unsafe_at(
            dir,
            "configuration directory is writable by other users",
        ));
    }
    Ok(())
}

/// Open the directory and check the object actually opened, not the name.
fn open_dir_fd(dir: &Path) -> Result<File, Error> {
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let fd = platform_fs::open(dir, flags, Mode::empty()).map_err(|err| {
        if err == Errno::LOOP {
            unsafe_at(dir, "configuration directory is a symbolic link")
        } else if err == Errno::NOTDIR {
            unsafe_at(dir, "configuration path is not a directory")
        } else {
            io_at(dir, std::io::Error::from(err))
        }
    })?;
    let file = File::from(fd);
    #[cfg(windows)]
    crate::windows::check_private(&file)
        .map_err(|_| unsafe_at(dir, "insecure directory permissions"))?;
    let meta = file.metadata().map_err(|err| io_at(dir, err))?;
    validate_dir(dir, &meta)?;
    Ok(file)
}

/// Read the configuration file relative to an open directory descriptor.
fn read_with(dirfd: &File, path: &Path) -> Result<Baseline, Error> {
    let name = file_name(path)?;
    // `NONBLOCK` keeps a pre-created FIFO from blocking the open; the file
    // type is rejected below.
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
    let fd = match platform_fs::openat(dirfd, name, flags, Mode::empty()) {
        Ok(fd) => fd,
        Err(Errno::NOENT) => return Ok(Baseline::default()),
        Err(Errno::LOOP) => return Err(unsafe_at(path, "is a symbolic link")),
        Err(err) => return Err(io_at(path, std::io::Error::from(err))),
    };
    let mut file = File::from(fd);
    let meta = file.metadata().map_err(|err| io_at(path, err))?;
    #[cfg(windows)]
    if !crate::windows::single(&file) || crate::windows::check_private(&file).is_err() {
        return Err(unsafe_at(path, "not a private regular file"));
    }
    validate_file(path, &meta)?;
    let mut bytes = Vec::with_capacity(meta.len().min(MAX_FILE_BYTES as u64) as usize);
    (&mut file)
        .take((MAX_FILE_BYTES + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(|err| io_at(path, err))?;
    if bytes.len() > MAX_FILE_BYTES {
        return Err(limit_error(path));
    }
    let identity = file_identity(&file).map_err(|e| io_at(path, e))?;
    Ok(Baseline {
        present: true,
        bytes,
        identity: Some(identity),
    })
}

fn validate_file(path: &Path, meta: &fs::Metadata) -> Result<(), Error> {
    if !meta.is_file() {
        return Err(unsafe_at(path, "is not a regular file"));
    }
    #[cfg(unix)]
    if meta.nlink() != 1 {
        return Err(unsafe_at(path, "has multiple hard links"));
    }
    #[cfg(unix)]
    if meta.uid() != current_uid() {
        return Err(unsafe_at(path, "is owned by another user"));
    }
    #[cfg(unix)]
    if meta.mode() & SHARED_WRITE_BITS != 0 {
        return Err(unsafe_at(path, "is writable by other users"));
    }
    if meta.len() > MAX_FILE_BYTES as u64 {
        return Err(limit_error(path));
    }
    Ok(())
}

/// Read-only observation; never creates the directory, file or lock.
fn read_observed(path: &Path) -> Result<Baseline, Error> {
    let dir = parent_dir(path);
    if !inspect_dir(dir)? {
        return Ok(Baseline::default());
    }
    let dirfd = open_dir_fd(dir)?;
    read_with(&dirfd, path)
}

/// Create the missing configuration directory chain with private modes and
/// refuse an existing directory that is unsafe.
fn ensure_private_dir(path: &Path) -> Result<(), Error> {
    let dir = parent_dir(path);
    if inspect_dir(dir)? {
        return Ok(());
    }
    let mut missing = Vec::new();
    let mut cursor = dir;
    loop {
        match fs::symlink_metadata(cursor) {
            Ok(_) => break,
            Err(err) if err.kind() == ErrorKind::NotFound => missing.push(cursor.to_path_buf()),
            Err(err) => return Err(io_at(cursor, err)),
        }
        match cursor.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => cursor = parent,
            _ => break,
        }
    }
    for level in missing.iter().rev() {
        match fs::DirBuilder::new().private_mode(0o700).create(level) {
            Ok(()) => {}
            Err(err) if err.kind() == ErrorKind::AlreadyExists => {}
            Err(err) => return Err(io_at(level, err)),
        }
        // Pin the exact bits: the mode is filtered through the umask.
        #[cfg(unix)]
        fs::set_permissions(level, fs::Permissions::from_mode(PRIVATE_DIR_MODE))
            .map_err(|err| io_at(level, err))?;
    }
    if inspect_dir(dir)? {
        Ok(())
    } else {
        Err(io_at(dir, ErrorKind::NotFound.into()))
    }
}

/// Held exclusive flock on a stable sibling lock file. Dropping releases it.
struct Lock {
    _file: File,
}

impl Lock {
    fn acquire(dirfd: &File, path: &Path) -> Result<Self, Error> {
        let lock_path = parent_dir(path).join(lock_name(path));
        let flags = OFlags::RDWR | OFlags::CREATE | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        let lock = lock_name(path);
        let mut attempt = 0;
        let fd = loop {
            match platform_fs::openat(dirfd, lock.as_str(), flags, Mode::RUSR | Mode::WUSR) {
                Ok(fd) => break fd,
                // macOS/APFS can spuriously return `ENOENT` when concurrent callers
                // race on `openat(..., O_CREAT | O_NOFOLLOW)` for the same file.
                Err(Errno::NOENT) if attempt < 8 => {
                    attempt += 1;
                    std::thread::yield_now();
                }
                Err(Errno::LOOP) => return Err(unsafe_at(&lock_path, "is a symbolic link")),
                Err(err) => return Err(io_at(&lock_path, std::io::Error::from(err))),
            }
        };
        let file = File::from(fd);
        let meta = file.metadata().map_err(|err| io_at(&lock_path, err))?;
        if !meta.is_file() || !private_file!(meta, file, SHARED_WRITE_BITS) {
            return Err(unsafe_at(&lock_path, "is not a private regular file"));
        }
        let deadline = Instant::now() + LOCK_WAIT;
        loop {
            match platform_fs::flock(&file, FlockOperation::NonBlockingLockExclusive) {
                Ok(()) => return Ok(Self { _file: file }),
                Err(err) if err == Errno::WOULDBLOCK || err == Errno::AGAIN => {
                    if Instant::now() >= deadline {
                        return Err(Error::Busy {
                            message: format!(
                                "{}: another process holds the configuration lock",
                                path.display()
                            ),
                        });
                    }
                    std::thread::sleep(LOCK_STEP);
                }
                Err(err) => return Err(io_at(&lock_path, std::io::Error::from(err))),
            }
        }
    }
}

fn lock_name(path: &Path) -> String {
    let base = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| FILE_NAME.to_owned());
    format!("{base}.lock")
}

static TEMP_SEQUENCE: AtomicU64 = AtomicU64::new(0);

fn temp_name(base: &OsStr) -> String {
    let sequence = TEMP_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    format!(
        ".{}.{}.{sequence}.tmp",
        base.to_string_lossy(),
        std::process::id()
    )
}

/// Sync a unique private temp file in the same directory, atomically rename
/// it over the target and sync the directory. Before the rename no partial
/// file is left behind; after the rename a sync failure is reported as
/// uncertain durability instead of retried blindly.
fn file_identity(file: &File) -> std::io::Result<Identity> {
    #[cfg(unix)]
    {
        let meta = file.metadata()?;
        Ok(Identity {
            dev: meta.dev(),
            ino: meta.ino(),
        })
    }
    #[cfg(windows)]
    {
        let (dev, ino) = crate::windows::identity(file)?;
        Ok(Identity { dev, ino })
    }
}
fn write_replacement(dirfd: &File, path: &Path, bytes: &[u8]) -> Result<Identity, Error> {
    let base = file_name(path)?;
    let temp = temp_name(base);
    let flags = OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let fd = match platform_fs::openat(dirfd, temp.as_str(), flags, Mode::RUSR | Mode::WUSR) {
        Ok(fd) => fd,
        Err(err) => return Err(io_at(path, std::io::Error::from(err))),
    };
    let mut file = File::from(fd);
    if let Err(err) = prepare_temp(&mut file, path, bytes) {
        unlink_quiet(dirfd, &temp);
        return Err(err);
    }
    let identity = match file_identity(&file) {
        Ok(identity) => identity,
        Err(err) => {
            unlink_quiet(dirfd, &temp);
            return Err(io_at(path, err));
        }
    };
    drop(file);
    if let Err(err) = platform_fs::renameat(dirfd, temp.as_str(), dirfd, base) {
        unlink_quiet(dirfd, &temp);
        return Err(io_at(path, std::io::Error::from(err)));
    }
    #[cfg(unix)]
    if let Err(err) = rustix::fs::fsync(dirfd) {
        return Err(Error::Durability {
            message: format!(
                "{}: renamed but the directory could not be synced: {}",
                path.display(),
                std::io::Error::from(err)
            ),
        });
    }
    Ok(identity)
}

fn prepare_temp(file: &mut File, path: &Path, bytes: &[u8]) -> Result<(), Error> {
    // The mode passed to `openat` is filtered through the umask.
    #[cfg(unix)]
    file.set_permissions(fs::Permissions::from_mode(PRIVATE_FILE_MODE))
        .map_err(|err| io_at(path, err))?;
    file.write_all(bytes).map_err(|err| io_at(path, err))?;
    file.sync_all().map_err(|err| io_at(path, err))?;
    Ok(())
}

fn unlink_quiet(dirfd: &File, name: &str) {
    let _ = platform_fs::unlinkat(dirfd, name, AtFlags::empty());
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mcp::private_temp as tempfile;
    use crate::mcp::store::{Endpoint, STORED_ENV_SOURCE};
    use tempfile::TempDir;

    fn layout(dir: &TempDir) -> (Store, PathBuf) {
        let path = dir.path().join("nexi-agent").join(FILE_NAME);
        (Store::new(path.clone()), path)
    }

    fn stdio(command: &str) -> Server {
        Server::new_stdio(command, Vec::new(), BTreeMap::new(), true)
    }

    fn http(url: &str) -> Server {
        let endpoint = Endpoint::parse(url).expect("valid url");
        Server::new_http(url, endpoint, Auth::None, true)
    }

    #[cfg(unix)]
    fn mode(path: &Path) -> u32 {
        fs::symlink_metadata(path).expect("metadata").mode() & 0o777
    }

    /// Install a file with private modes so tests exercise content, not perms.
    fn install(path: &Path, bytes: &[u8]) {
        let dir = path.parent().expect("parent");
        fs::create_dir_all(dir).expect("dir");
        #[cfg(unix)]
        fs::set_permissions(dir, fs::Permissions::from_mode(PRIVATE_DIR_MODE)).expect("dir mode");
        let mut file = fs::File::create(path).expect("create");
        file.write_all(bytes).expect("write");
        #[cfg(unix)]
        fs::set_permissions(path, fs::Permissions::from_mode(PRIVATE_FILE_MODE))
            .expect("file mode");
    }

    fn siblings(path: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(path.parent().unwrap())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn resolve_path_uses_the_xdg_rules() {
        let home = Path::new("/home/user");
        let xdg = std::env::temp_dir().join("xdg/config");
        let base = xdg.join("nexi-agent").join("mcp.toml");
        assert_eq!(resolve_path(Some(xdg.as_os_str()), home), base);
        assert_eq!(resolve_path(Some(xdg.join("").as_os_str()), home), base);
        let fallback = home.join(".config").join("nexi-agent").join("mcp.toml");
        // Relative and empty XDG bases are ignored.
        assert_eq!(resolve_path(Some(OsStr::new("relative")), home), fallback);
        assert_eq!(resolve_path(Some(OsStr::new("")), home), fallback);
        assert_eq!(resolve_path(None, home), fallback);
    }

    #[test]
    fn missing_file_loads_empty_without_creating_anything() {
        let dir = tempfile::tempdir().unwrap();
        let (store, path) = layout(&dir);
        let snapshot = store.load().expect("empty load");
        assert!(snapshot.missing());
        assert!(snapshot.servers().is_empty());
        assert_eq!(snapshot.config.version, 1);
        assert!(!path.parent().unwrap().exists());
        assert!(!path.exists());
        // A present private directory stays untouched too.
        let parent = path.parent().unwrap();
        fs::create_dir(parent).unwrap();
        #[cfg(unix)]
        fs::set_permissions(parent, fs::Permissions::from_mode(PRIVATE_DIR_MODE)).unwrap();
        assert!(store.load().expect("missing file").missing());
        assert!(siblings(&path).is_empty());
    }

    #[test]
    fn add_creates_a_private_file_with_sorted_entries() {
        let dir = tempfile::tempdir().unwrap();
        let (store, path) = layout(&dir);
        let first = store
            .add("zeta", stdio("/opt/bin/zeta-mcp"))
            .expect("add zeta");
        assert!(!first.missing());
        let second = store
            .add("alpha", http("https://docs.example.org/mcp"))
            .expect("add alpha");
        assert!(second.generation() > first.generation());
        let names: Vec<&str> = second.entries().map(|(name, _)| name).collect();
        assert_eq!(names, ["alpha", "zeta"]);
        #[cfg(unix)]
        assert_eq!(mode(&path), 0o600);
        #[cfg(unix)]
        assert_eq!(mode(path.parent().unwrap()), 0o700);
        assert_eq!(siblings(&path), ["mcp.toml", "mcp.toml.lock"]);
        #[cfg(unix)]
        assert_eq!(mode(&path.with_file_name("mcp.toml.lock")), 0o600);
        let reloaded = store.load().expect("reload");
        assert_eq!(reloaded, second);
        assert!(reloaded.generation() > second.generation());
        assert_eq!(reloaded.get("alpha").unwrap().transport_kind(), "http");
    }

    #[test]
    fn add_never_overwrites_and_missing_remove_is_not_found() {
        let dir = tempfile::tempdir().unwrap();
        let (store, path) = layout(&dir);
        store
            .add("docs", http("https://docs.example.org/mcp"))
            .unwrap();
        let before = fs::read(&path).unwrap();
        let error = store
            .add("docs", stdio("/opt/bin/other"))
            .expect_err("exists");
        assert_eq!(
            error,
            Error::AlreadyExists {
                name: "docs".to_owned()
            }
        );
        assert_eq!(fs::read(&path).unwrap(), before);
        let error = store.remove("nope").expect_err("missing");
        assert_eq!(
            error,
            Error::NotFound {
                name: "nope".to_owned()
            }
        );
        assert_eq!(fs::read(&path).unwrap(), before);
    }

    #[test]
    fn enable_disable_and_auth_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let (store, path) = layout(&dir);
        store.add("local", stdio("/opt/bin/docs-mcp")).unwrap();
        let disabled = store.set_enabled("local", false).expect("disable");
        assert!(!disabled.get("local").unwrap().enabled);
        let bytes = fs::read(&path).unwrap();
        let again = store.set_enabled("local", false).expect("disable again");
        assert!(!again.get("local").unwrap().enabled);
        assert_eq!(fs::read(&path).unwrap(), bytes, "a no-op keeps the bytes");
        let enabled = store.set_enabled("local", true).expect("enable");
        assert!(enabled.get("local").unwrap().enabled);

        // `auth` is HTTP-only: a stdio entry is an operator usage error.
        let settled = fs::read(&path).unwrap();
        let error = store.set_auth("local", Auth::None).expect_err("stdio auth");
        assert!(error.is_usage(), "{error:?}");
        assert_eq!(fs::read(&path).unwrap(), settled, "no write on usage error");

        let docs = store
            .add("docs", http("https://docs.example.org/mcp"))
            .unwrap();
        assert_eq!(docs.get("docs").unwrap().auth_kind(), "none");
        let bearer = Auth::new_bearer_env("DOCS_TOKEN").unwrap();
        let updated = store.set_auth("docs", bearer).expect("set auth");
        let entry = updated.get("docs").unwrap();
        assert_eq!(entry.auth_kind(), "bearer_env");
        assert_eq!(entry.http().unwrap().auth.source(), Some("DOCS_TOKEN"));
        let reloaded = store.load().unwrap();
        assert_eq!(
            reloaded.get("docs").unwrap().http().unwrap().auth.kind(),
            "bearer_env"
        );
    }

    #[test]
    fn stale_baselines_conflict_without_writing() {
        let dir = tempfile::tempdir().unwrap();
        let (store, path) = layout(&dir);
        store
            .add("docs", http("https://docs.example.org/mcp"))
            .unwrap();
        let baseline = store.load().unwrap();
        store.add("local", stdio("/opt/bin/docs-mcp")).unwrap();
        let after = fs::read(&path).unwrap();
        let edit = Server::new_stdio("/opt/bin/edited", Vec::new(), BTreeMap::new(), false);
        let error = store.replace(&baseline, "docs", edit).expect_err("stale");
        assert!(matches!(error, Error::Conflict { .. }), "{error:?}");
        assert_eq!(fs::read(&path).unwrap(), after);

        let fresh = store.load().unwrap();
        let edit = Server::new_stdio("/opt/bin/edited", Vec::new(), BTreeMap::new(), false);
        let updated = store.replace(&fresh, "docs", edit).expect("fresh baseline");
        assert_eq!(
            updated.get("docs").unwrap().stdio().unwrap().command,
            "/opt/bin/edited"
        );
    }

    #[test]
    fn missing_versus_present_and_manual_edits_break_the_baseline() {
        let dir = tempfile::tempdir().unwrap();
        let (store, path) = layout(&dir);
        let empty = store.load().unwrap();
        assert!(empty.missing());
        store
            .add("docs", http("https://docs.example.org/mcp"))
            .unwrap();
        let enable = || Operation::Enable {
            name: "docs".to_owned(),
        };
        let error = store
            .commit(Some(&empty), enable())
            .expect_err("missing vs present");
        assert!(matches!(error, Error::Conflict { .. }), "{error:?}");

        // Same inode, different bytes: an editor writing in place.
        let baseline = store.load().unwrap();
        let text = fs::read_to_string(&path).unwrap();
        let edited = text.replace("docs.example.org", "docs2.example.org");
        assert_ne!(edited, text);
        fs::write(&path, edited.as_bytes()).unwrap();
        #[cfg(unix)]
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        let error = store
            .commit(Some(&baseline), enable())
            .expect_err("byte change");
        assert!(matches!(error, Error::Conflict { .. }), "{error:?}");

        // New inode, identical bytes: an editor replacing the file.
        let baseline = store.load().unwrap();
        let bytes = fs::read(&path).unwrap();
        fs::remove_file(&path).unwrap();
        install(&path, &bytes);
        let error = store
            .commit(Some(&baseline), enable())
            .expect_err("identity change");
        assert!(matches!(error, Error::Conflict { .. }), "{error:?}");
    }

    #[test]
    fn unsafe_files_and_directories_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        let (store, path) = layout(&dir);
        store
            .add("docs", http("https://docs.example.org/mcp"))
            .unwrap();
        let bytes = fs::read(&path).unwrap();
        let parent = path.parent().unwrap().to_path_buf();

        // Symlinked document.
        let target = parent.join("elsewhere.toml");
        install(&target, &bytes);
        fs::remove_file(&path).unwrap();
        crate::platform::symlink(&target, &path).unwrap();
        assert!(matches!(store.load(), Err(Error::Unsafe { .. })));
        assert!(matches!(
            store.add("other", stdio("/opt/bin/x")),
            Err(Error::Unsafe { .. })
        ));

        // Directory in place of the document.
        fs::remove_file(&path).unwrap();
        fs::create_dir(&path).unwrap();
        #[cfg(unix)]
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
        assert!(matches!(store.load(), Err(Error::Unsafe { .. })));
        fs::remove_dir(&path).unwrap();

        // Hard-linked document.
        install(&path, &bytes);
        let link = parent.join("second-link.toml");
        fs::hard_link(&path, &link).unwrap();
        assert!(matches!(store.load(), Err(Error::Unsafe { .. })));
        fs::remove_file(&link).unwrap();

        #[cfg(unix)]
        {
            // Group-writable document (0o640 is only group-readable).
            #[cfg(unix)]
            fs::set_permissions(&path, fs::Permissions::from_mode(0o640)).unwrap();
            assert!(store.load().is_ok(), "a readable group mode stays private");
            #[cfg(unix)]
            fs::set_permissions(&path, fs::Permissions::from_mode(0o660)).unwrap();
            assert!(matches!(store.load(), Err(Error::Unsafe { .. })));

            // Shared-writable configuration directory.
            #[cfg(unix)]
            fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
            #[cfg(unix)]
            fs::set_permissions(&parent, fs::Permissions::from_mode(0o770)).unwrap();
            assert!(matches!(store.load(), Err(Error::Unsafe { .. })));
            assert!(matches!(
                store.add("other", stdio("/opt/bin/x")),
                Err(Error::Unsafe { .. })
            ));
            #[cfg(unix)]
            fs::set_permissions(&parent, fs::Permissions::from_mode(0o700)).unwrap();
            assert!(
                store.load().is_ok(),
                "safe again once permissions are private"
            );
        }

        // Symlinked configuration directory.
        let linked = dir.path().join("linked");
        crate::platform::symlink(&parent, &linked).unwrap();
        assert!(matches!(
            Store::new(linked.join(FILE_NAME)).load(),
            Err(Error::Unsafe { .. })
        ));
    }

    #[cfg(unix)]
    #[test]
    fn fifo_document_is_refused_without_blocking() {
        let dir = tempfile::tempdir().unwrap();
        let (store, path) = layout(&dir);
        let parent = path.parent().unwrap();
        fs::create_dir(parent).unwrap();
        #[cfg(unix)]
        fs::set_permissions(parent, fs::Permissions::from_mode(PRIVATE_DIR_MODE)).unwrap();
        let made = std::process::Command::new("mkfifo").arg(&path).status();
        if !made.is_ok_and(|status| status.success()) {
            return; // `mkfifo` unavailable: scenario unverified in this environment
        }
        // A blocking open would hang the read; the non-blocking open followed
        // by the regular-file check refuses it.
        assert!(matches!(store.load(), Err(Error::Unsafe { .. })));
        assert!(matches!(
            store.add("local", stdio("/opt/bin/docs-mcp")),
            Err(Error::Unsafe { .. })
        ));
    }

    #[test]
    fn file_size_limit_is_one_mib() {
        let dir = tempfile::tempdir().unwrap();
        let (store, path) = layout(&dir);
        let mut text = String::from("version = 1\n");
        let pad = MAX_FILE_BYTES - text.len() - 2;
        text.push('#');
        text.push_str(&"a".repeat(pad));
        text.push('\n');
        assert_eq!(text.len(), MAX_FILE_BYTES);
        install(&path, text.as_bytes());
        assert!(store.load().expect("exactly 1 MiB").servers().is_empty());

        let mut over = text.into_bytes();
        over.push(b' ');
        assert_eq!(over.len(), MAX_FILE_BYTES + 1);
        install(&path, &over);
        assert!(matches!(store.load(), Err(Error::Limit { .. })));
    }

    #[test]
    fn comments_and_existing_entries_survive_patches() {
        let dir = tempfile::tempdir().unwrap();
        let (store, path) = layout(&dir);
        let original = "# keep this comment\nversion = 1\n\n[servers.docs]\ntransport = \"http\"\nurl = \"https://docs.example.org/mcp\"\n";
        install(&path, original.as_bytes());
        store.add("local", stdio("/opt/bin/docs-mcp")).unwrap();
        store.set_enabled("docs", false).unwrap();
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.contains("# keep this comment"), "{text}");
        let snapshot = store.load().unwrap();
        assert_eq!(snapshot.entries().count(), 2);
        assert!(!snapshot.get("docs").unwrap().enabled);
        assert!(snapshot.get("local").unwrap().enabled);
    }

    #[cfg(unix)]
    #[test]
    fn pre_rename_failure_leaves_the_file_intact() {
        if current_uid() == 0 {
            return; // root ignores directory permissions
        }
        let dir = tempfile::tempdir().unwrap();
        let (store, path) = layout(&dir);
        store
            .add("docs", http("https://docs.example.org/mcp"))
            .unwrap();
        let before = fs::read(&path).unwrap();
        let parent = path.parent().unwrap();
        // The existing lock file still opens; creating the temp file fails.
        #[cfg(unix)]
        fs::set_permissions(parent, fs::Permissions::from_mode(0o500)).unwrap();
        let error = store
            .add("local", stdio("/opt/bin/docs-mcp"))
            .expect_err("read-only directory");
        #[cfg(unix)]
        fs::set_permissions(parent, fs::Permissions::from_mode(0o700)).unwrap();
        assert!(matches!(error, Error::Io { .. }), "{error:?}");
        assert_eq!(fs::read(&path).unwrap(), before);
        assert_eq!(
            siblings(&path),
            ["mcp.toml", "mcp.toml.lock"],
            "no temp left behind"
        );
        store
            .add("local", stdio("/opt/bin/docs-mcp"))
            .expect("write after the directory is writable again");
    }

    #[test]
    fn concurrent_writers_are_serialized() {
        let dir = tempfile::tempdir().unwrap();
        let (_, path) = layout(&dir);
        let names: Vec<String> = (0..12).map(|index| format!("srv{index}")).collect();
        std::thread::scope(|scope| {
            for chunk in names.chunks(4) {
                let path = path.clone();
                scope.spawn(move || {
                    let store = Store::new(path);
                    for name in chunk {
                        store.add(name, stdio("/opt/bin/docs-mcp")).expect("add");
                    }
                });
            }
        });
        let snapshot = Store::new(&path).load().unwrap();
        assert_eq!(snapshot.entries().count(), names.len());
        for name in &names {
            assert!(snapshot.get(name).is_some(), "{name} lost in a race");
        }
    }

    #[test]
    fn lock_wait_is_bounded_and_then_succeeds() {
        let dir = tempfile::tempdir().unwrap();
        let (store, path) = layout(&dir);
        store
            .add("docs", http("https://docs.example.org/mcp"))
            .unwrap();
        let lock_path = path.with_file_name("mcp.toml.lock");
        let held = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&lock_path)
            .unwrap();
        platform_fs::flock(&held, FlockOperation::LockExclusive).expect("hold lock");
        let started = Instant::now();
        let error = store
            .add("local", stdio("/opt/bin/docs-mcp"))
            .expect_err("busy");
        assert!(matches!(error, Error::Busy { .. }), "{error:?}");
        assert!(
            started.elapsed() >= LOCK_WAIT,
            "gave up before the bounded wait"
        );
        assert!(started.elapsed() < LOCK_WAIT + Duration::from_secs(3));
        drop(held);
        store
            .add("local", stdio("/opt/bin/docs-mcp"))
            .expect("write once the lock is free");
    }

    #[test]
    fn plan_validates_without_writing() {
        let dir = tempfile::tempdir().unwrap();
        let (store, path) = layout(&dir);
        store
            .add("docs", http("https://docs.example.org/mcp"))
            .unwrap();
        let snapshot = store.load().unwrap();
        let before = fs::read(&path).unwrap();
        let config = snapshot
            .plan(&Operation::Add {
                name: "local".to_owned(),
                server: stdio("/opt/bin/docs-mcp"),
            })
            .expect("plan");
        assert_eq!(config.servers.len(), 2);
        assert_eq!(fs::read(&path).unwrap(), before, "plan performs no I/O");
        let error = snapshot
            .plan(&Operation::Add {
                name: "docs".to_owned(),
                server: stdio("/opt/bin/docs-mcp"),
            })
            .expect_err("duplicate");
        assert_eq!(
            error,
            Error::AlreadyExists {
                name: "docs".to_owned()
            }
        );
    }

    #[test]
    fn inspect_locked_blocks_a_writer_until_the_callback_returns() {
        use std::sync::mpsc;

        let dir = tempfile::tempdir().unwrap();
        let (store, path) = layout(&dir);
        store
            .add("docs", http("https://docs.example.org/mcp"))
            .unwrap();

        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let admission = {
            let path = path.clone();
            std::thread::spawn(move || {
                Store::new(path)
                    .inspect_locked(|snapshot| {
                        entered_tx.send(()).unwrap();
                        release_rx.recv().unwrap();
                        let names: Vec<String> = snapshot
                            .entries()
                            .map(|(name, _)| name.to_owned())
                            .collect();
                        names
                    })
                    .expect("locked inspection")
            })
        };
        entered_rx.recv().unwrap();

        let (started_tx, started_rx) = mpsc::channel();
        let (done_tx, done_rx) = mpsc::channel();
        let writer = {
            let path = path.clone();
            std::thread::spawn(move || {
                let store = Store::new(path);
                started_tx.send(()).unwrap();
                let result = store.add(
                    "local",
                    Server::new_stdio("/opt/bin/docs-mcp", Vec::new(), BTreeMap::new(), true),
                );
                done_tx.send(result.map(|_| ())).unwrap();
            })
        };
        started_rx.recv().unwrap();
        // Let the writer reach its lock wait, then confirm it cannot commit.
        std::thread::sleep(Duration::from_millis(20));
        assert!(
            done_rx.recv_timeout(Duration::from_millis(300)).is_err(),
            "writer must stay blocked while the callback runs"
        );

        release_tx.send(()).unwrap();
        let seen = admission.join().expect("admission thread");
        assert_eq!(seen, ["docs"], "admission saw the pre-writer snapshot");
        done_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("writer completes after admission returns")
            .expect("write succeeds");
        writer.join().unwrap();

        let after = store.load().unwrap();
        assert_eq!(after.entries().count(), 2);
        assert!(after.get("local").is_some());
    }

    #[test]
    fn inspect_locked_on_missing_config_creates_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let (store, path) = layout(&dir);
        let seen = store
            .inspect_locked(|snapshot| (snapshot.missing(), snapshot.entries().count()))
            .expect("inspect");
        assert_eq!(seen, (true, 0));
        assert!(!path.parent().unwrap().exists(), "no directory is created");
        assert!(!path.exists(), "no file is created");

        // With an existing file the locked read equals an unlocked load.
        store
            .add("docs", http("https://docs.example.org/mcp"))
            .unwrap();
        let locked = store.inspect_locked(Snapshot::clone).unwrap();
        assert_eq!(locked, store.load().unwrap());
    }

    #[test]
    fn stored_and_oauth_auth_round_trip_and_transitions() {
        let dir = tempfile::tempdir().unwrap();
        let (store, path) = layout(&dir);
        store
            .add("docs", http("https://docs.example.org/mcp"))
            .unwrap();

        let stored = store.set_auth("docs", Auth::new_stored()).unwrap();
        assert_eq!(stored.get("docs").unwrap().auth_kind(), "stored");
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.contains("kind = \"stored\""), "{text}");
        assert_eq!(
            store.load().unwrap().get("docs").unwrap().auth_kind(),
            "stored"
        );

        let oauth = Auth::new_oauth(Some("public-client")).unwrap();
        let updated = store.set_auth("docs", oauth.clone()).unwrap();
        assert_eq!(updated.get("docs").unwrap().auth_kind(), "oauth");
        assert_eq!(updated.get("docs").unwrap().http().unwrap().auth, oauth);
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.contains("kind = \"oauth\""), "{text}");
        assert!(text.contains("client_id = \"public-client\""), "{text}");
        assert!(!text.contains("source ="), "{text}");
        assert_eq!(
            store
                .load()
                .unwrap()
                .get("docs")
                .unwrap()
                .http()
                .unwrap()
                .auth,
            oauth
        );

        let dynamic = Auth::new_oauth(None).unwrap();
        store.set_auth("docs", dynamic.clone()).unwrap();
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.contains("kind = \"oauth\""), "{text}");
        assert!(!text.contains("client_id"), "{text}");
        assert_eq!(
            store
                .load()
                .unwrap()
                .get("docs")
                .unwrap()
                .http()
                .unwrap()
                .auth,
            dynamic
        );

        // Switching kinds drops stale OAuth fields and never writes secrets.
        let back = store.set_auth("docs", Auth::new_stored()).unwrap();
        assert_eq!(back.get("docs").unwrap().auth_kind(), "stored");
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.contains("kind = \"stored\""), "{text}");
        assert!(!text.contains("client_id"), "{text}");
        assert!(!text.contains("oauth"), "{text}");

        let before = fs::read(&path).unwrap();
        let error = store
            .set_auth(
                "docs",
                Auth::OAuth {
                    client_id: Some("has space".into()),
                    client_secret_env: None,
                    scopes: Vec::new(),
                    callback_port: None,
                    login_timeout_secs: None,
                },
            )
            .expect_err("invalid client id");
        assert!(error.is_usage(), "{error:?}");
        assert_eq!(error.field(), Some("auth"));
        assert_eq!(fs::read(&path).unwrap(), before, "no write on usage error");

        // Stored child secrets persist as the literal marker, never a value.
        let mut env = BTreeMap::new();
        env.insert("APP_KEY".to_owned(), STORED_ENV_SOURCE.to_owned());
        store
            .add(
                "local",
                Server::new_stdio("/opt/bin/docs-mcp", Vec::new(), env, true),
            )
            .unwrap();
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.contains("APP_KEY = \"@stored\""), "{text}");
        let reloaded = store.load().unwrap();
        assert_eq!(
            reloaded.get("local").unwrap().stdio().unwrap().env["APP_KEY"],
            "@stored"
        );
        assert_eq!(reloaded.get("docs").unwrap().auth_kind(), "stored");
        assert_eq!(reloaded.get("local").unwrap().auth_kind(), "stored");
    }

    #[test]
    fn set_credentials_store_round_trips_and_omits_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let (store, path) = layout(&dir);
        let original = "# keep me\nversion = 1\n\n[servers.docs]\ntransport = \"http\"\nurl = \"https://docs.example.org/mcp\"\n";
        install(&path, original.as_bytes());

        let updated = store
            .set_credentials_store(CredentialsStore::File, Some("~/creds.json".to_owned()))
            .expect("set file store");
        assert_eq!(updated.credentials_store(), CredentialsStore::File);
        assert_eq!(updated.credentials_path(), Some("~/creds.json"));
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.contains("# keep me"), "{text}");
        assert!(text.contains("credentials_store = \"file\""), "{text}");
        assert!(
            text.contains("credentials_path = \"~/creds.json\""),
            "{text}"
        );

        let before = fs::read(&path).unwrap();
        let err = store
            .set_credentials_store(CredentialsStore::File, Some("relative.json".to_owned()))
            .expect_err("relative path rejected");
        assert!(err.is_usage());
        assert_eq!(fs::read(&path).unwrap(), before);

        let reset = store
            .set_credentials_store(CredentialsStore::Auto, None)
            .expect("reset");
        assert_eq!(reset.credentials_store(), CredentialsStore::Auto);
        assert_eq!(reset.credentials_path(), None);
        let text = fs::read_to_string(&path).unwrap();
        assert!(!text.contains("credentials_store"), "{text}");
        assert!(!text.contains("credentials_path"), "{text}");
    }
}
