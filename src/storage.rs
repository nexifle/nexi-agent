#[path = "storage/cli.rs"]
pub(crate) mod cli;
#[cfg(target_os = "macos")]
#[path = "storage/macos_clipboard.rs"]
mod macos_clipboard;
#[path = "storage/migrate.rs"]
pub(crate) mod migrate;
#[path = "storage/record.rs"]
pub mod record;
#[path = "storage/recovery.rs"]
pub(crate) mod recovery;
use crate::platform::NoFollow;
use crate::platform::PrivateMode;
use anyhow::{Context, Result, ensure};
#[cfg(not(target_os = "macos"))]
use arboard::Clipboard;
use arboard::ImageData;
use chrono::{Local, NaiveDate};

use std::{
    env,
    fs::{self, DirBuilder, OpenOptions},
    io::BufWriter,
    path::{Path, PathBuf},
};
use uuid::Uuid;

pub enum Paste {
    Text(String),
    Image { number: usize, path: PathBuf },
}

struct SessionLock(fs::File);

impl Drop for SessionLock {
    fn drop(&mut self) {
        // Closing alone can leave the lock held by a child between fork and exec.
        let _ = self.0.unlock();
    }
}

#[derive(Clone)]
pub struct SessionDir {
    lock: std::sync::Arc<std::sync::Mutex<Option<SessionLock>>>,
    project: PathBuf,
    cwd: PathBuf,
    path: PathBuf,
    images: usize,
}

/// Per-user state directory, relative to the home directory. Sessions and the
/// global prompt history live here.
pub const ROOT: &str = ".nexi-agent";

impl SessionDir {
    pub fn open() -> Result<Self> {
        let root = env::home_dir()
            .context("Could not determine the home directory")?
            .join(ROOT)
            .join("sessions");
        let today = Local::now().date_naive();
        migrate::run(&root);
        Ok(Self::pending_for(&root, &env::current_dir()?, today))
    }

    pub(crate) fn pending(root: &Path, today: NaiveDate) -> Self {
        let cwd = env::current_dir().unwrap_or_default();
        Self::pending_for(root, &cwd, today)
    }

    fn pending_for(root: &Path, cwd: &Path, today: NaiveDate) -> Self {
        cleanup(root, today);
        let project = root.join(project_key(cwd));
        Self {
            path: project
                .join(today.to_string())
                .join(Uuid::new_v4().to_string()),
            project,
            cwd: cwd.to_owned(),
            lock: Default::default(),
            images: 0,
        }
    }

    // Chat and team share the same lock, even when cloned before the first write.
    pub fn writable_path(&self) -> Result<&Path> {
        let mut lock = self.lock.lock().unwrap();
        if lock.is_none() {
            let parent = self.path.parent().unwrap();
            for dir in [self.project.as_path(), parent] {
                if let Ok(meta) = dir.symlink_metadata() {
                    ensure!(
                        meta.is_dir(),
                        "Invalid session directory: {}",
                        dir.display()
                    );
                }
            }
            // Sync the session entry, project and store on every attempt, plus
            // any store ancestor this creation has to make, but stop at the
            // first one that already exists.
            let mut syncs = vec![parent.to_owned(), self.project.clone()];
            let mut ancestor = self.project.parent();
            while let Some(dir) = ancestor {
                if !syncs.iter().any(|known| known == dir) {
                    syncs.push(dir.to_owned());
                }
                if dir.exists() {
                    break;
                }
                ancestor = dir.parent();
            }
            DirBuilder::new()
                .recursive(true)
                .private_mode(0o700)
                .create(parent)?;
            DirBuilder::new()
                .private_mode(0o700)
                .create(&self.path)
                .with_context(|| format!("Failed to create session at {}", self.path.display()))?;
            for dir in &syncs {
                if let Err(error) = sync_dir(dir) {
                    // Never keep a session folder whose entry could not be made
                    // durable, and never accept a preexisting one.
                    let _ = fs::remove_dir(&self.path);
                    return Err(error);
                }
            }
            *lock = Some(Self::acquire_lock(&self.path)?);
            migrate::write_project_file(&self.project, &self.cwd);
        }
        Ok(&self.path)
    }

    pub fn paste(&mut self) -> Result<Paste> {
        #[cfg(target_os = "macos")]
        {
            match macos_clipboard::read()? {
                macos_clipboard::ClipboardPayload::Png(bytes) => self
                    .save_png_bytes(&bytes)
                    .context("Failed to save clipboard image"),
                macos_clipboard::ClipboardPayload::Rgba(image) => self
                    .save_image(image)
                    .context("Failed to save clipboard image"),
                macos_clipboard::ClipboardPayload::Text(text) => Ok(Paste::Text(text)),
            }
        }
        #[cfg(not(target_os = "macos"))]
        {
            let mut clipboard = Clipboard::new().context("Desktop clipboard unavailable")?;
            match clipboard.get_image() {
                Ok(image) => self
                    .save_image(image)
                    .context("Failed to save clipboard image"),
                Err(_) => Ok(Paste::Text(
                    clipboard
                        .get_text()
                        .context("The clipboard contains no image or text")?,
                )),
            }
        }
    }

    fn save_image(&mut self, image: ImageData<'_>) -> Result<Paste> {
        self.write_image_file(|buffered| {
            let mut encoder =
                png::Encoder::new(buffered, image.width.try_into()?, image.height.try_into()?);
            encoder.set_color(png::ColorType::Rgba);
            encoder.set_depth(png::BitDepth::Eight);
            encoder.set_compression(png::Compression::Fast);
            let mut writer = encoder.write_header()?;
            writer.write_image_data(&image.bytes)?;
            writer.finish()?;
            Ok(())
        })
    }

    #[cfg(target_os = "macos")]
    fn save_png_bytes(&mut self, bytes: &[u8]) -> Result<Paste> {
        use std::io::Write;
        self.write_image_file(|buffered| Ok(buffered.write_all(bytes)?))
    }

    fn write_image_file(
        &mut self,
        write: impl FnOnce(&mut BufWriter<&fs::File>) -> Result<()>,
    ) -> Result<Paste> {
        use std::io::Write;
        let number = self
            .images
            .checked_add(1)
            .context("No free image numbers")?;
        let path = self.writable_path()?.join(format!("image-{number}.png"));
        let file = OpenOptions::new()
            .create_new(true)
            .write(true)
            .private_mode(0o600)
            .open(&path)?;
        let result = (|| -> Result<()> {
            let mut buffered = BufWriter::new(&file);
            write(&mut buffered)?;
            buffered.flush()?;
            note_sync()?;
            file.sync_all()?;
            sync_dir(path.parent().unwrap())?;
            Ok(())
        })();
        if let Err(error) = result {
            let _ = fs::remove_file(&path);
            return Err(error);
        }
        self.images = number;
        Ok(Paste::Image { number, path })
    }
}

// Never follow project/date/UUID symlinks. remove_dir checks emptiness
// atomically, so a concurrent writer cannot lose a file during startup
// cleanup. Folders written before the per-project layout are pruned too.
fn cleanup(root: &Path, today: NaiveDate) {
    let Ok(entries) = fs::read_dir(root) else {
        return;
    };
    for entry in entries.flatten() {
        if !entry.file_type().is_ok_and(|t| t.is_dir()) {
            continue;
        }
        let name = entry.file_name();
        if name.to_str().is_some_and(|s| parse_day(s).is_some()) {
            prune_day(&entry.path(), today);
            let _ = fs::remove_dir(entry.path());
            continue;
        }
        let Ok(days) = fs::read_dir(entry.path()) else {
            continue;
        };
        for day in days.flatten() {
            if !day.file_type().is_ok_and(|t| t.is_dir())
                || !day
                    .file_name()
                    .to_str()
                    .is_some_and(|s| parse_day(s).is_some())
            {
                continue;
            }
            prune_day(&day.path(), today);
            let _ = fs::remove_dir(day.path());
        }
        // Project folders stay: they carry the working directory marker.
    }
}

// A calendar date spelled the one way chrono writes it.
fn parse_day(name: &str) -> Option<NaiveDate> {
    let date = name.parse::<NaiveDate>().ok()?;
    (date.to_string() == name).then_some(date)
}

fn prune_day(day: &Path, today: NaiveDate) {
    let Some(date) = day.file_name().and_then(|n| n.to_str()).and_then(parse_day) else {
        return;
    };
    if (today - date).num_days() < 7 {
        return;
    }
    let Ok(entries) = fs::read_dir(day) else {
        return;
    };
    for dir in entries.flatten() {
        let name = dir.file_name();
        if dir.file_type().is_ok_and(|t| t.is_dir())
            && name.len() == 36
            && name.to_str().is_some_and(|s| Uuid::parse_str(s).is_ok())
        {
            let _ = fs::remove_dir(dir.path());
        }
    }
}

/// Folder name for the project a session was started in: a readable part of
/// the directory name plus a digest of the absolute path, so projects that
/// share a name never share a folder. Never decode it back into a path.
pub fn project_key(cwd: &Path) -> String {
    let path = fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
    let name = path
        .file_name()
        .map(|n| clean_component(&n.to_string_lossy()))
        .filter(|n| !n.is_empty())
        .unwrap_or_else(|| "project".to_owned());
    let digest = ring::digest::digest(&ring::digest::SHA256, path.as_os_str().as_encoded_bytes());
    let hash: String = digest
        .as_ref()
        .iter()
        .take(6)
        .map(|b| format!("{b:02x}"))
        .collect();
    format!("{name}-{hash}")
}

fn clean_component(raw: &str) -> String {
    let mut name = String::new();
    for ch in raw.chars().take(32) {
        if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-') {
            name.push(ch);
        } else if !name.ends_with('-') {
            name.push('-');
        }
    }
    name.trim_matches(&['-', '.'][..]).to_owned()
}

/// A session records the working directory it was started in. Treat paths that
/// reach the same directory through a symlink as the same project.
pub fn same_directory(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    fs::canonicalize(a).is_ok_and(|a| fs::canonicalize(b).is_ok_and(|b| a == b))
}

#[derive(serde::Serialize, serde::Deserialize)]
pub struct Summary {
    pub cwd: PathBuf,
    pub updated: i64,
    pub title: String,
    #[serde(default)]
    pub manual_title: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub forked: bool,
    #[serde(default)]
    pub opening: String,
    pub messages: usize,
    pub agents: usize,
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_memory: Option<bool>,
    #[serde(skip)]
    pub path: PathBuf,
}

impl Summary {
    pub fn id(&self) -> &str {
        self.path.file_name().unwrap().to_str().unwrap()
    }
}

/// The small atomic snapshot commits a byte offset. A failed save may leave
/// an uncommitted suffix, which readers ignore and the next writer removes.
pub fn append_journal(path: &Path, committed: u64, data: &[u8]) -> Result<u64> {
    use std::io::Write;
    if data.is_empty() {
        return Ok(committed);
    }
    let mut file = OpenOptions::new()
        .create(committed == 0)
        .append(cfg!(unix))
        .write(true)
        .private_mode(0o600)
        .no_follow()
        .open(path)?;
    let meta = file.metadata()?;
    ensure!(
        meta.is_file() && single!(meta, file),
        "Invalid journal file"
    );
    ensure!(meta.len() >= committed, "Incomplete journal");
    if meta.len() > committed {
        file.set_len(committed)?;
    }
    #[cfg(windows)]
    std::io::Seek::seek(&mut file, std::io::SeekFrom::Start(committed))?;
    file.write_all(data)?;
    note_sync()?;
    file.sync_data()?;
    if committed == 0 {
        sync_dir(path.parent().unwrap())?;
    }
    Ok(committed + data.len() as u64)
}

pub fn atomic_write(
    path: &Path,
    write: impl FnOnce(&mut BufWriter<&fs::File>) -> Result<()>,
) -> Result<()> {
    let temp = stage_write(path, write)?;
    temp.persist(path)?;
    Ok(())
}

/// Replace `path` with a freshly staged file for commit-critical snapshots:
/// the staged contents are synced before the rename and the parent directory
/// after it, so a crash leaves either the old file or the new one. An error
/// after the rename means the new file is already in place.
pub fn durable_write(
    path: &Path,
    write: impl FnOnce(&mut BufWriter<&fs::File>) -> Result<()>,
) -> Result<()> {
    synced_write(path, write)?;
    sync_dir(path.parent().unwrap())
}

/// Stage, sync and rename one file. The parent directory sync is left to the
/// caller, so a batch of files in one directory shares it.
pub(crate) fn synced_write(
    path: &Path,
    write: impl FnOnce(&mut BufWriter<&fs::File>) -> Result<()>,
) -> Result<()> {
    let temp = stage_write(path, write)?;
    note_sync()?;
    temp.as_file().sync_all()?;
    temp.persist(path)?;
    Ok(())
}

fn stage_write(
    path: &Path,
    write: impl FnOnce(&mut BufWriter<&fs::File>) -> Result<()>,
) -> Result<tempfile::NamedTempFile> {
    use std::io::Write;
    let temp = tempfile::NamedTempFile::new_in(path.parent().unwrap())?;
    let mut out = BufWriter::new(temp.as_file());
    write(&mut out)?;
    out.flush()?;
    drop(out);
    Ok(temp)
}

/// Make a directory entry durable: creations and renames below `dir` are lost
/// in a power loss until the directory itself is synced.
pub(crate) fn sync_dir(dir: &Path) -> Result<()> {
    note_sync()?;
    #[cfg(windows)]
    {
        dir.metadata()?;
    }
    #[cfg(unix)]
    fs::File::open(dir)?.sync_all()?;
    Ok(())
}

/// Every durability sync passes through here, so tests can count syncs and
/// fail a chosen one without a real disk fault.
fn note_sync() -> Result<()> {
    #[cfg(test)]
    faults::check()?;
    Ok(())
}

#[cfg(test)]
pub(crate) mod faults {
    use std::cell::Cell;

    thread_local! {
        static FAIL_AT: Cell<usize> = const { Cell::new(0) };
        static SYNCS: Cell<usize> = const { Cell::new(0) };
    }

    pub(crate) fn reset(fail_at: usize) {
        FAIL_AT.with(|fail| fail.set(fail_at));
        SYNCS.with(|syncs| syncs.set(0));
    }

    pub(crate) fn syncs() -> usize {
        SYNCS.with(|syncs| syncs.get())
    }

    pub(super) fn check() -> anyhow::Result<()> {
        let count = SYNCS.with(|syncs| {
            let count = syncs.get() + 1;
            syncs.set(count);
            count
        });
        if FAIL_AT.with(|fail| fail.get()) == count {
            anyhow::bail!("Injected storage sync failure");
        }
        Ok(())
    }
}

impl SessionDir {
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Create a new unmaterialized session directory in the same project.
    pub fn sibling(&self) -> Self {
        let today = Local::now().date_naive();
        Self {
            path: self
                .project
                .join(today.to_string())
                .join(Uuid::new_v4().to_string()),
            project: self.project.clone(),
            cwd: self.cwd.clone(),
            lock: Default::default(),
            images: 0,
        }
    }

    /// Record an existing copied image number so new pastes never overwrite it.
    pub(crate) fn note_image_number(&mut self, number: usize) {
        self.images = self.images.max(number);
    }

    pub fn memory(&self) -> crate::memory::Memory {
        crate::memory::Memory::new(self.project.clone(), self.cwd.clone())
    }

    fn saved_summary(&self) -> Option<Summary> {
        Self::read_summary(&self.path, false)
    }

    fn read_summary(dir: &Path, recover: bool) -> Option<Summary> {
        use std::io::{BufRead, BufReader};
        let read = |path: &Path| {
            let file = open_regular(path).ok()?;
            let line = BufReader::new(file).lines().next()?.ok()?;
            serde_json::from_str::<Summary>(&line).ok()
        };
        let journal = dir.join("chat.jsonl");
        if !journal.symlink_metadata().is_ok_and(|meta| meta.is_file()) {
            return None;
        }
        let metadata = dir.join("metadata.json");
        let mut summary = match metadata.symlink_metadata() {
            Ok(meta) if meta.is_file() => {
                read(&metadata).or_else(|| recover.then(|| read(&journal)).flatten())
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => read(&journal),
            _ => None,
        }?;
        summary.path = dir.to_owned();
        Some(summary)
    }

    pub fn saved_model(&self) -> Option<String> {
        self.saved_summary()?.session_model
    }

    pub fn saved_memory(&self) -> Option<bool> {
        self.saved_summary()?.session_memory
    }

    pub fn list(&self) -> Result<Vec<Summary>> {
        self.summaries(false)
    }

    fn summaries(&self, recover: bool) -> Result<Vec<Summary>> {
        if let Ok(meta) = self.project.symlink_metadata() {
            ensure!(meta.is_dir(), "Invalid session project directory");
        }
        let mut list = Vec::new();
        let days = match fs::read_dir(&self.project) {
            Ok(days) => days,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(list),
            Err(e) => return Err(e.into()),
        };
        for day in days.flatten() {
            if !day.file_type()?.is_dir()
                || !day
                    .file_name()
                    .to_str()
                    .is_some_and(|name| parse_day(name).is_some())
            {
                continue;
            }
            for dir in fs::read_dir(day.path())?.flatten() {
                if !dir.file_type()?.is_dir()
                    || !dir
                        .file_name()
                        .to_str()
                        .is_some_and(|s| s.len() == 36 && Uuid::parse_str(s).is_ok())
                {
                    continue;
                }
                if let Some(info) = Self::read_summary(&dir.path(), recover)
                    && same_directory(&info.cwd, &self.cwd)
                    && info.messages > 0
                {
                    list.push(info);
                }
            }
        }
        list.sort_by(|a, b| b.updated.cmp(&a.updated).then_with(|| a.path.cmp(&b.path)));
        Ok(list)
    }

    fn resolve(&self, selector: &str, recover: bool) -> Result<Summary> {
        let latest = matches!(selector, "" | "last");
        let folder = selector
            .contains(std::path::is_separator)
            .then(|| fs::canonicalize(selector).context("Cannot resolve session folder"))
            .transpose()?;
        let mut matches = self.summaries(recover)?.into_iter().filter(|info| {
            if let Some(path) = &folder {
                same_directory(path, &info.path)
            } else {
                latest || info.id().starts_with(selector)
            }
        });
        let info = matches
            .next()
            .context("No matching session in this working directory")?;
        anyhow::ensure!(latest || matches.next().is_none(), "Ambiguous session ID");
        Ok(info)
    }

    pub fn select(&self, selector: &str) -> Result<Self> {
        self.select_locked(selector, false)
    }

    fn select_locked(&self, selector: &str, recover: bool) -> Result<Self> {
        let info = self.resolve(selector, recover)?;
        let dir = Self::resume(info.path)?;
        ensure!(
            Self::read_summary(dir.path(), recover)
                .is_some_and(|s| { s.messages > 0 && same_directory(&s.cwd, &self.cwd) }),
            "Session changed during selection"
        );
        Ok(dir)
    }

    fn copy_snapshot(&self, recover: bool) -> Result<Self> {
        ensure!(
            self.lock.lock().unwrap().is_some(),
            "Session must be locked before copying"
        );
        let mut target = self.sibling();
        let summary =
            Self::read_summary(self.path(), recover).context("Missing session summary")?;
        let chat = crate::chat::Chat::snapshot(self.clone(), recover)?;
        if let Err(error) = chat.copy_snapshot(&mut target, &summary, !recover) {
            target.discard_created();
            return Err(error);
        }
        Ok(target)
    }

    fn acquire_lock(path: &Path) -> Result<SessionLock> {
        ensure!(
            path.symlink_metadata()?.is_dir(),
            "Invalid session directory"
        );
        #[cfg(unix)]
        use std::os::unix::fs::OpenOptionsExt;
        #[cfg(unix)]
        let lock = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_DIRECTORY)
            .open(path)?;
        #[cfg(windows)]
        let lock = crate::platform::directory_lock(path)?;
        lock.try_lock()
            .context("Session is already open or cannot be locked")?;
        Ok(SessionLock(lock))
    }

    pub fn resume(path: PathBuf) -> Result<Self> {
        let lock = Self::acquire_lock(&path)?;
        let images = fs::read_dir(&path)?
            .flatten()
            .filter_map(|e| {
                e.file_name()
                    .to_str()?
                    .strip_prefix("image-")?
                    .strip_suffix(".png")?
                    .parse::<usize>()
                    .ok()
            })
            .max()
            .unwrap_or_default();
        let project = path
            .parent()
            .and_then(Path::parent)
            .map_or_else(PathBuf::new, Path::to_path_buf);
        Ok(Self {
            path,
            project,
            cwd: env::current_dir().unwrap_or_default(),
            images,
            lock: std::sync::Mutex::new(Some(lock)).into(),
        })
    }

    /// Roll back only a sibling whose directory we actually created and locked.
    pub(crate) fn discard_created(&self) {
        if let Some(lock) = self.lock.lock().unwrap().as_ref()
            && lock.matches(&self.path).unwrap_or(false)
        {
            let _ = fs::remove_dir_all(&self.path);
        }
    }
}

impl SessionLock {
    fn matches(&self, path: &Path) -> std::io::Result<bool> {
        let current = path.symlink_metadata()?;
        if !current.is_dir() {
            return Ok(false);
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let owned = self.0.metadata()?;
            Ok((owned.dev(), owned.ino()) == (current.dev(), current.ino()))
        }
        #[cfg(windows)]
        {
            // Windows uses a separate lock file keyed by directory identity.
            let lock = crate::platform::directory_lock(path)?;
            Ok(crate::windows::identity(&self.0)? == crate::windows::identity(&lock)?)
        }
    }
}
pub(crate) fn read_regular(path: &Path) -> Result<Vec<u8>> {
    use std::io::Read;
    let mut data = Vec::new();
    open_regular(path)?.read_to_end(&mut data)?;
    Ok(data)
}

pub(crate) fn open_regular(path: &Path) -> Result<fs::File> {
    let file = OpenOptions::new().read(true).no_follow().open(path)?;
    ensure!(file.metadata()?.is_file(), "Invalid session file");
    Ok(file)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(windows)]
    use crate::windows::symlink;
    #[cfg(unix)]
    use std::os::unix::fs::{PermissionsExt, symlink};

    #[test]
    fn last_session_owner_releases_lock_even_with_an_inherited_descriptor() {
        let root = tempfile::tempdir().unwrap();
        let dir = SessionDir::pending(root.path(), Local::now().date_naive());
        let other = dir.clone();
        let path = dir.writable_path().unwrap().to_owned();
        // Simulate a child holding a duplicate between fork and exec.
        let inherited = {
            let lock = dir.lock.lock().unwrap();
            lock.as_ref().unwrap().0.try_clone().unwrap()
        };
        drop(dir);
        assert!(SessionDir::resume(path.clone()).is_err());
        drop(other);
        let _resumed = SessionDir::resume(path).unwrap();
        drop(inherited);
    }

    #[test]
    fn startup_prunes_only_empty_week_old_session_directories() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("sessions");
        let today = NaiveDate::from_ymd_opt(2026, 1, 5).unwrap();
        let create = |date| {
            let dir = SessionDir::pending(&root, date);
            dir.writable_path().unwrap();
            dir
        };
        let old = today - chrono::Days::new(7);
        let empty = create(old);
        let full = create(old);
        let saved = full.path.join("chat.jsonl");
        fs::write(&saved, "keep").unwrap();
        let recent = create(old.succ_opt().unwrap());
        let other = root.join(old.to_string()).join("unrelated");
        fs::create_dir_all(&other).unwrap();
        let outside = temp.path().join("other").join(Uuid::new_v4().to_string());
        fs::create_dir_all(&outside).unwrap();
        symlink(outside.parent().unwrap(), root.join("2020-01-01")).unwrap();
        let a = create(today);
        assert!(!empty.path.exists());
        assert!(recent.path.is_dir() && other.is_dir() && outside.is_dir());
        assert_eq!(fs::read_to_string(&saved).unwrap(), "keep");
        assert_eq!(a.path.parent().unwrap(), a.project.join("2026-01-05"));
        assert_eq!(a.project.parent().unwrap(), root);
        assert_eq!(a.project, root.join(project_key(&a.cwd)));
        assert!(a.project.join("project.json").is_file());
        assert_eq!(
            Uuid::parse_str(a.path.file_name().unwrap().to_str().unwrap())
                .unwrap()
                .get_version_num(),
            4
        );
        fs::remove_file(saved).unwrap();
        let b = create(today);
        assert!(!full.path.exists());
        assert_ne!(a.path, b.path);
        assert!(a.path.is_dir() && b.path.is_dir());
    }

    #[test]
    fn saved_pngs_are_private_unique_and_retained() {
        let temp = tempfile::tempdir().unwrap();
        let today = Local::now().date_naive();
        let mut session = SessionDir::pending(temp.path(), today);
        for i in 1..=2 {
            let image = ImageData {
                width: 1,
                height: 1,
                bytes: vec![i, 20, 30, 255].into(),
            };
            let Paste::Image { number, path } = session.save_image(image).unwrap() else {
                panic!()
            };
            assert_eq!(number, usize::from(i));
            assert_eq!(path, session.path.join(format!("image-{i}.png")));
            #[cfg(unix)]
            assert_eq!(fs::metadata(&path).unwrap().permissions().mode() & 0o077, 0);
            let data = fs::read(&path).unwrap();
            let mut reader = png::Decoder::new(std::io::Cursor::new(data))
                .read_info()
                .unwrap();
            let mut rgba = [0; 4];
            reader.next_frame(&mut rgba).unwrap();
            assert_eq!(rgba, [i, 20, 30, 255]);
        }
        cleanup(temp.path(), today + chrono::Days::new(8));
        assert_eq!(fs::read_dir(session.path).unwrap().count(), 2);
    }

    #[test]
    fn new_sessions_live_under_their_project_and_date() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("sessions");
        let project = temp.path().join("work").join("nexi-agent");
        fs::create_dir_all(&project).unwrap();
        let today = NaiveDate::from_ymd_opt(2026, 1, 5).unwrap();
        let dir = SessionDir::pending_for(&root, &project, today);
        let path = dir.writable_path().unwrap().to_owned();
        assert_eq!(
            path.parent().unwrap(),
            root.join(project_key(&project)).join("2026-01-05")
        );
        assert_eq!(dir.project, root.join(project_key(&project)));
        let marker = dir.project.join("project.json");
        let json: serde_json::Value = serde_json::from_slice(&fs::read(&marker).unwrap()).unwrap();
        assert_eq!(
            json["cwd"],
            serde_json::json!(fs::canonicalize(&project).unwrap())
        );
        #[cfg(unix)]
        assert_eq!(
            fs::metadata(&marker).unwrap().permissions().mode() & 0o077,
            0
        );
    }

    #[test]
    fn project_folders_stay_readable_unique_and_follow_symlinks() {
        let temp = tempfile::tempdir().unwrap();
        let one = temp.path().join("one").join("repo");
        let two = temp.path().join("two").join("repo");
        fs::create_dir_all(&one).unwrap();
        fs::create_dir_all(&two).unwrap();
        let link = temp.path().join("link");
        symlink(&one, &link).unwrap();
        let key = project_key(&one);
        assert!(key.starts_with("repo-"), "{key}");
        assert_eq!(key, project_key(&link));
        assert_ne!(key, project_key(&two));
        let missing = temp.path().join("gone");
        assert!(project_key(&missing).starts_with("gone-"));
        assert_eq!(clean_component(" my repo!! "), "my-repo");
        assert_eq!(clean_component("..."), "");
        assert_eq!(clean_component("日本語"), "");
    }

    #[test]
    fn project_lists_keep_sessions_apart_but_accept_symlinked_invocations() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("sessions");
        let one = temp.path().join("one");
        let two = temp.path().join("two");
        fs::create_dir_all(&one).unwrap();
        fs::create_dir_all(&two).unwrap();
        let link = temp.path().join("link");
        symlink(&one, &link).unwrap();
        let today = NaiveDate::from_ymd_opt(2026, 1, 5).unwrap();
        let first = SessionDir::pending_for(&root, &one, today);
        let first_path = first.writable_path().unwrap().to_owned();
        let summary = serde_json::json!({
            "cwd": &one,
            "updated": 1,
            "title": "one",
            "opening": "hi",
            "messages": 1,
            "agents": 0,
            "model": null,
        });
        fs::write(first_path.join("chat.jsonl"), format!("{summary}\n")).unwrap();
        let second = SessionDir::pending_for(&root, &two, today);
        let second_path = second.writable_path().unwrap().to_owned();
        let summary = serde_json::json!({
            "cwd": &two,
            "updated": 2,
            "title": "two",
            "opening": "hi",
            "messages": 1,
            "agents": 0,
            "model": null,
        });
        fs::write(second_path.join("chat.jsonl"), format!("{summary}\n")).unwrap();
        assert_eq!(first.list().unwrap().len(), 1);
        assert_eq!(first.list().unwrap()[0].path, first_path);
        assert_eq!(second.list().unwrap().len(), 1);
        assert_eq!(second.list().unwrap()[0].path, second_path);
        // A session started through a symlink reports its raw cwd.
        let via_link = SessionDir::pending_for(&root, &link, today);
        assert_eq!(via_link.project, first.project);
        assert!(
            SessionDir::pending_for(&root, &temp.path().join("other"), today)
                .list()
                .unwrap()
                .is_empty()
        );
        // A session is only selectable once no writer holds its lock.
        drop((first, second));
        assert_eq!(via_link.select("").unwrap().path(), first_path);
    }

    fn legacy_session(root: &Path, date: &str, cwd: &Path, metadata: bool) -> PathBuf {
        let dir = root.join(date).join(Uuid::new_v4().to_string());
        fs::create_dir_all(&dir).unwrap();
        let image = format!("{}/image-1.png", dir.display());
        let summary = serde_json::json!({
            "cwd": cwd,
            "updated": 1,
            "title": "legacy",
            "opening": "hi",
            "messages": 1,
            "agents": 0,
            "model": null,
        });
        let row = serde_json::json!([
            ["›", "see [#image 1]"],
            [{ "range": { "start": 4, "end": 15 }, "body": { "Image": image } }]
        ]);
        let transcript = format!("{summary}\nnull\n{row}\n");
        fs::write(dir.join("chat.jsonl"), &transcript).unwrap();
        if metadata {
            let mut meta = summary.clone();
            meta["usage"] = serde_json::json!(null);
            meta["bytes"] = serde_json::json!(transcript.len());
            fs::write(
                dir.join("metadata.json"),
                serde_json::to_vec(&meta).unwrap(),
            )
            .unwrap();
        }
        dir
    }

    #[test]
    fn migration_moves_legacy_sessions_and_rewrites_image_paths() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("sessions");
        let project_cwd = temp.path().join("work");
        fs::create_dir_all(&project_cwd).unwrap();
        let date = "2026-01-05";
        let indexed = legacy_session(&root, date, &project_cwd, true);
        let plain = legacy_session(&root, date, &project_cwd, false);
        migrate::run(&root);
        for (legacy, metadata) in [(&indexed, true), (&plain, false)] {
            let id = legacy.file_name().unwrap();
            assert!(!legacy.exists());
            let moved = root.join(project_key(&project_cwd)).join(date).join(id);
            assert!(moved.is_dir());
            let transcript = fs::read_to_string(moved.join("chat.jsonl")).unwrap();
            let row: serde_json::Value =
                serde_json::from_str(transcript.lines().nth(2).unwrap()).unwrap();
            assert_eq!(
                row[1][0]["body"]["Image"],
                format!("{}/image-1.png", moved.display())
            );
            assert!(!transcript.contains(
                &serde_json::to_string(&format!("{}/image-1.png", legacy.display())).unwrap()
            ));
            if metadata {
                let json: serde_json::Value =
                    serde_json::from_slice(&fs::read(moved.join("metadata.json")).unwrap())
                        .unwrap();
                assert_eq!(json["bytes"], serde_json::json!(transcript.len()));
                assert_eq!(json["cwd"], serde_json::json!(&project_cwd));
            }
        }
        assert!(!root.join(date).exists());
        assert_eq!(
            fs::read_to_string(root.join(".layout")).unwrap().trim(),
            "2"
        );
        let moved_marker =
            fs::read_to_string(root.join(project_key(&project_cwd)).join("project.json")).unwrap();
        let cwd = fs::canonicalize(&project_cwd).unwrap();
        let marker: serde_json::Value = serde_json::from_str(&moved_marker).unwrap();
        assert_eq!(marker["cwd"], serde_json::json!(cwd));
        let listed = SessionDir::pending_for(
            &root,
            &project_cwd,
            NaiveDate::from_ymd_opt(2026, 1, 5).unwrap(),
        )
        .list()
        .unwrap();
        assert_eq!(listed.len(), 2);
        // A second run changes nothing.
        let before = fs::read_to_string(listed[0].path.join("chat.jsonl")).unwrap();
        migrate::run(&root);
        assert_eq!(
            fs::read_to_string(listed[0].path.join("chat.jsonl")).unwrap(),
            before
        );
    }

    #[test]
    fn migration_retries_locked_sessions_and_skips_empty_folders() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("sessions");
        let project_cwd = temp.path().join("work");
        fs::create_dir_all(&project_cwd).unwrap();
        let date = "2026-01-05";
        let locked = legacy_session(&root, date, &project_cwd, true);
        let lock = SessionDir::acquire_lock(&locked).unwrap();
        let empty = root.join(date).join(Uuid::new_v4().to_string());
        fs::create_dir(&empty).unwrap();
        migrate::run(&root);
        assert!(locked.is_dir() && empty.is_dir());
        assert!(!root.join(".layout").exists());
        drop(lock);
        migrate::run(&root);
        let id = locked.file_name().unwrap().to_owned();
        assert!(!locked.exists());
        assert!(
            root.join(project_key(&project_cwd))
                .join(date)
                .join(id)
                .is_dir()
        );
        assert!(
            empty.is_dir(),
            "folders without a working directory stay for cleanup"
        );
        assert_eq!(
            fs::read_to_string(root.join(".layout")).unwrap().trim(),
            "2"
        );
    }

    #[test]
    fn sibling_creates_distinct_unmaterialized_dir_and_tracks_image_counter() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("sessions");
        let project = temp.path().join("repo");
        fs::create_dir_all(&project).unwrap();
        let today = NaiveDate::from_ymd_opt(2026, 1, 5).unwrap();
        let original = SessionDir::pending_for(&root, &project, today);
        let mut sibling = original.sibling();
        assert_eq!(sibling.project, original.project);
        assert_eq!(sibling.cwd, original.cwd);
        assert_ne!(sibling.path, original.path);
        assert!(!sibling.path.exists());
        assert_eq!(sibling.images, 0);

        sibling.note_image_number(3);
        sibling.note_image_number(1);
        assert_eq!(sibling.images, 3);
        let Paste::Image { number, path } = sibling
            .save_image(ImageData {
                width: 1,
                height: 1,
                bytes: vec![1, 2, 3, 255].into(),
            })
            .unwrap()
        else {
            panic!("expected image paste");
        };
        assert_eq!(number, 4);
        assert_eq!(path, sibling.path.join("image-4.png"));
    }

    #[test]
    fn durable_write_syncs_staged_file_before_rename_and_parent_after() {
        use std::io::Write;
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("state.json");
        faults::reset(0);
        atomic_write(&path, |out| Ok(out.write_all(b"old")?)).unwrap();
        assert_eq!(faults::syncs(), 0);
        assert_eq!(fs::read(&path).unwrap(), b"old");

        faults::reset(1);
        let error = durable_write(&path, |out| Ok(out.write_all(b"new")?)).unwrap_err();
        assert!(error.to_string().contains("Injected"), "{error}");
        assert_eq!(faults::syncs(), 1);
        assert_eq!(fs::read(&path).unwrap(), b"old");
        assert_eq!(fs::read_dir(temp.path()).unwrap().count(), 1);

        faults::reset(2);
        assert!(durable_write(&path, |out| Ok(out.write_all(b"new")?)).is_err());
        assert_eq!(faults::syncs(), 2);
        assert_eq!(fs::read(&path).unwrap(), b"new");

        faults::reset(0);
        durable_write(&path, |out| Ok(out.write_all(b"new")?)).unwrap();
        assert_eq!(faults::syncs(), 2);
        assert_eq!(fs::read(&path).unwrap(), b"new");
    }

    #[test]
    fn append_journal_syncs_once_and_publishes_new_names_before_metadata() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("journal.jsonl");
        faults::reset(0);
        assert_eq!(append_journal(&path, 0, b"").unwrap(), 0);
        assert_eq!(faults::syncs(), 0);
        assert!(!path.exists());

        // A new journal syncs its bytes, then its directory entry.
        faults::reset(2);
        assert!(append_journal(&path, 0, b"abc").is_err());
        assert_eq!(faults::syncs(), 2);
        assert_eq!(fs::read(&path).unwrap(), b"abc");

        // Retrying the same first batch syncs the data and the name again.
        faults::reset(0);
        assert_eq!(append_journal(&path, 0, b"abc").unwrap(), 3);
        assert_eq!(faults::syncs(), 2);
        assert_eq!(fs::read(&path).unwrap(), b"abc");

        // Later batches sync only their own bytes, not the directory.
        faults::reset(0);
        assert_eq!(append_journal(&path, 3, b"def").unwrap(), 6);
        assert_eq!(faults::syncs(), 1);
        assert_eq!(fs::read(&path).unwrap(), b"abcdef");

        // A failed sync leaves the written suffix for the next save to replace.
        faults::reset(1);
        assert!(append_journal(&path, 6, b"gh").is_err());
        assert_eq!(faults::syncs(), 1);
        assert_eq!(fs::read(&path).unwrap(), b"abcdefgh");
        faults::reset(0);
        assert_eq!(append_journal(&path, 6, b"xy").unwrap(), 8);
        assert_eq!(faults::syncs(), 1);
        assert_eq!(fs::read(&path).unwrap(), b"abcdefxy");

        // An uncommitted suffix is truncated before the next batch.
        fs::write(&path, b"abcdefxyZZ").unwrap();
        faults::reset(0);
        assert_eq!(append_journal(&path, 8, b"ij").unwrap(), 10);
        assert_eq!(faults::syncs(), 1);
        assert_eq!(fs::read(&path).unwrap(), b"abcdefxyij");
    }

    #[test]
    fn failed_session_creation_removes_its_folder_and_retry_syncs_ancestors() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("sessions");
        let project = temp.path().join("repo");
        fs::create_dir_all(&project).unwrap();
        let today = NaiveDate::from_ymd_opt(2026, 1, 5).unwrap();
        let session = SessionDir::pending_for(&root, &project, today);
        faults::reset(3);
        assert!(session.writable_path().is_err());
        assert_eq!(faults::syncs(), 3);
        assert!(!session.path.exists());
        faults::reset(0);
        let path = session.writable_path().unwrap().to_owned();
        assert_eq!(faults::syncs(), 3);
        assert!(path.is_dir());
        assert_eq!(path.parent().unwrap(), session.project.join("2026-01-05"));
    }

    #[test]
    fn writable_path_rejects_a_preexisting_session_directory() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("sessions");
        let project = temp.path().join("repo");
        fs::create_dir_all(&project).unwrap();
        let today = NaiveDate::from_ymd_opt(2026, 1, 5).unwrap();
        let session = SessionDir::pending_for(&root, &project, today);
        fs::create_dir_all(&session.path).unwrap();
        let marker = session.path.join("keep");
        fs::write(&marker, b"kept").unwrap();
        faults::reset(0);
        let error = session.writable_path().unwrap_err();
        assert!(
            error.to_string().contains("Failed to create session"),
            "{error}"
        );
        assert_eq!(faults::syncs(), 0);
        assert_eq!(fs::read(&marker).unwrap(), b"kept");
    }
}
