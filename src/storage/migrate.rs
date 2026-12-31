//! Move sessions written by the older `sessions/<date>/<uuid>` layout into
//! `sessions/<project>/<date>/<uuid>`. Every step is idempotent, so an
//! interrupted run can simply run again.
use super::{SessionDir, atomic_write, parse_day, project_key};
use crate::platform::NoFollow;
use crate::platform::PrivateMode;

use std::{
    fs::{self, DirBuilder, OpenOptions},
    io::{BufRead, BufReader, Write},
    path::{Path, PathBuf},
};
use uuid::Uuid;

/// Records the layout of this sessions root once migration has nothing left
/// that a later run could still move.
pub const LAYOUT: &str = ".layout";
pub const LAYOUT_VERSION: &str = "2";
/// Names the working directory a project folder belongs to.
pub const PROJECT_FILE: &str = "project.json";
const LOG: &str = "migrate.log";

/// The only marker of a project folder is a readable copy of its path. The
/// folder name is never decoded back into a path.
pub fn write_project_file(project: &Path, cwd: &Path) {
    let path = project.join(PROJECT_FILE);
    if path.symlink_metadata().is_ok() {
        return;
    }
    let cwd = fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
    let body = serde_json::json!({ "cwd": cwd });
    let _ = atomic_write(&path, |out| Ok(serde_json::to_writer(out, &body)?));
}

pub fn run(root: &Path) {
    if fs::read_to_string(root.join(LAYOUT)).is_ok_and(|version| version.trim() == LAYOUT_VERSION) {
        return;
    }
    let Ok(entries) = fs::read_dir(root) else {
        return;
    };
    // Locked sessions and name conflicts are retried on the next start; empty
    // or unreadable folders stay for startup cleanup and are not retried.
    let mut retry = 0;
    let mut log = String::new();
    for day in entries.flatten() {
        if !day.file_type().is_ok_and(|t| t.is_dir()) {
            continue;
        }
        let Some(date) = day.file_name().to_str().and_then(parse_day) else {
            continue;
        };
        let Ok(sessions) = fs::read_dir(day.path()) else {
            continue;
        };
        for dir in sessions.flatten() {
            if !dir.file_type().is_ok_and(|t| t.is_dir()) {
                continue;
            }
            let Some(id) = dir.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            if id.len() != 36 || Uuid::parse_str(&id).is_err() {
                continue;
            }
            let source = dir.path();
            let Some(cwd) = session_cwd(&source) else {
                continue;
            };
            let project = root.join(project_key(&cwd));
            let target = project.join(date.to_string()).join(&id);
            if target.symlink_metadata().is_ok() {
                retry += 1;
                continue;
            }
            // A session another process is writing stays where it is.
            let Ok(_lock) = SessionDir::acquire_lock(&source) else {
                retry += 1;
                continue;
            };
            let moved = DirBuilder::new()
                .recursive(true)
                .private_mode(0o700)
                .create(target.parent().unwrap())
                .and_then(|()| fs::rename(&source, &target));
            if moved.is_err() {
                retry += 1;
                continue;
            }
            write_project_file(&project, &cwd);
            // Attachments record the absolute path of their image, and resume
            // rejects an image outside the session folder.
            if rewrite_images(&target, &source, &target).is_err() {
                retry += 1;
            }
            log.push_str(&format!("{}\t{}\n", source.display(), target.display()));
        }
        let _ = fs::remove_dir(day.path());
    }
    append_log(root, &log);
    if retry == 0 {
        let _ = atomic_write(&root.join(LAYOUT), |out| Ok(out.write_all(b"2\n")?));
    }
}

/// The working directory a session recorded, from its metadata snapshot or,
/// before the first commit, from the transcript header. Both keep the summary
/// fields at the top level of the JSON object.
fn session_cwd(dir: &Path) -> Option<PathBuf> {
    let metadata = dir.join("metadata.json");
    if metadata.symlink_metadata().is_ok_and(|m| m.is_file())
        && let Ok(file) = fs::File::open(&metadata)
        && let Ok(value) = serde_json::from_reader::<_, serde_json::Value>(file)
    {
        return cwd_of(&value);
    }
    let journal = dir.join("chat.jsonl");
    if !journal.symlink_metadata().is_ok_and(|m| m.is_file()) {
        return None;
    }
    let file = fs::File::open(&journal).ok()?;
    let line = BufReader::new(file).lines().next()?.ok()?;
    let value: serde_json::Value = serde_json::from_str(&line).ok()?;
    cwd_of(&value)
}

fn cwd_of(value: &serde_json::Value) -> Option<PathBuf> {
    value.get("cwd")?.as_str().map(PathBuf::from)
}

/// Point recorded image attachments at the moved session folder. Only the
/// committed journal bytes are kept, exactly like a writer after a crash.
fn rewrite_images(session: &Path, old: &Path, new: &Path) -> anyhow::Result<()> {
    let journal = session.join("chat.jsonl");
    if !journal.symlink_metadata().is_ok_and(|m| m.is_file()) {
        return Ok(());
    }
    let meta_path = session.join("metadata.json");
    let meta = meta_path
        .symlink_metadata()
        .is_ok_and(|m| m.is_file())
        .then(|| {
            fs::read(&meta_path)
                .ok()
                .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
        })
        .flatten();
    let data = fs::read(&journal)?;
    let committed =
        meta.as_ref()
            .and_then(|m| m.get("bytes"))
            .and_then(|bytes| bytes.as_u64())
            .map_or(data.len() as u64, |bytes| bytes.min(data.len() as u64)) as usize;
    // Match the JSON-escaped prefix, including Windows backslashes.
    let image_prefix = |dir: &Path| -> anyhow::Result<String> {
        let mut prefix = serde_json::to_string(&format!("{}/image-", dir.display()))?;
        prefix.pop(); // exclude the closing quote before the image number
        Ok(prefix)
    };
    let old = image_prefix(old)?;
    let new = image_prefix(new)?;
    if !data[..committed]
        .windows(old.len())
        .any(|window| window == old.as_bytes())
    {
        return Ok(());
    }
    let body = replace_bytes(&data[..committed], old.as_bytes(), new.as_bytes());
    atomic_write(&journal, |out| Ok(out.write_all(&body)?))?;
    if let Some(mut value) = meta
        && value.get("bytes").is_some()
    {
        value["bytes"] = serde_json::json!(body.len());
        atomic_write(&meta_path, |out| Ok(serde_json::to_writer(out, &value)?))?;
    }
    Ok(())
}

fn replace_bytes(data: &[u8], from: &[u8], to: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len());
    let mut index = 0;
    while index < data.len() {
        if data[index..].starts_with(from) {
            out.extend_from_slice(to);
            index += from.len();
        } else {
            out.push(data[index]);
            index += 1;
        }
    }
    out
}

fn append_log(root: &Path, log: &str) {
    if log.is_empty() {
        return;
    }

    let Ok(mut file) = OpenOptions::new()
        .create(true)
        .append(true)
        .private_mode(0o600)
        .no_follow()
        .open(root.join(LOG))
    else {
        return;
    };
    let _ = file.write_all(log.as_bytes());
}
