//! Crash recovery helpers for journal-backed session files.
//!
//! Chat transcripts and team logs append newline-delimited records to a
//! journal and commit the readable length in a small JSON snapshot. The journal
//! is synced before the snapshot is replaced, but a crash can still leave the
//! snapshot ahead of the journal. Callers scan complete lines, validate every
//! record against the session state, and only then repair the snapshot.

use anyhow::{Context, Result, ensure};
use serde_json::Value;
use std::{
    fs::File,
    io::{BufRead, BufReader, Read, Write},
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
};

/// Reader for a journal bounded to `min(committed, file length)` bytes.
pub(crate) struct Journal {
    reader: BufReader<std::io::Take<File>>,
    file_len: u64,
    committed: u64,
}

impl Journal {
    pub(crate) fn open(path: &Path, committed: u64) -> Result<Self> {
        let file = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(
                (rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK).bits() as i32,
            )
            .open(path)?;
        let meta = file.metadata()?;
        ensure!(meta.is_file(), "Invalid journal file");
        let file_len = meta.len();
        Ok(Self {
            reader: BufReader::new(file.take(committed.min(file_len))),
            file_len,
            committed,
        })
    }

    /// True when the snapshot commits more bytes than the journal contains.
    pub(crate) fn is_short(&self) -> bool {
        self.committed > self.file_len
    }

    /// Return the next complete line and advance `valid_end`. A trailing line
    /// without a newline is only accepted as a torn tail when the snapshot is
    /// ahead of the file; otherwise the committed journal is corrupt.
    pub(crate) fn next_committed(&mut self, valid_end: &mut u64) -> Result<Option<String>> {
        let mut buf = Vec::new();
        let limit = self.committed.min(self.file_len);
        let read = self.reader.read_until(b'\n', &mut buf)?;
        if read == 0 {
            ensure!(*valid_end >= limit, "Unexpected end of journal");
            return Ok(None);
        }
        let end = *valid_end + read as u64;
        if buf.last() != Some(&b'\n') {
            ensure!(self.is_short(), "Incomplete journal");
            ensure!(end == limit, "Unexpected end of journal");
            // Do not decode a torn final line: it can end inside a UTF-8 code point.
            return Ok(None);
        }
        buf.pop();
        if buf.last() == Some(&b'\r') {
            buf.pop();
        }
        let text = String::from_utf8(buf).context("Invalid journal text")?;
        *valid_end = end;
        Ok(Some(text))
    }
}

/// Name of the single diagnostic backup kept for a session snapshot
/// (`metadata.json` becomes `metadata.recovery.json`).
pub(crate) fn backup_path(dir: &Path, snapshot: &str) -> PathBuf {
    let stem = snapshot.strip_suffix(".json").unwrap_or(snapshot);
    dir.join(format!("{stem}.recovery.json"))
}

/// Atomically replace a snapshot after its journal was fully validated.
///
/// The original snapshot is first saved to `backup` with the recovery reason,
/// so a repair leaves a small user-visible record. The caller must preserve
/// unknown fields in `updated` and hold the session lock.
pub(crate) fn repair_snapshot(
    path: &Path,
    backup: &Path,
    original: &Value,
    updated: &Value,
    reason: &str,
) -> Result<()> {
    let record = serde_json::json!({
        "snapshot": path.file_name().and_then(|name| name.to_str()).unwrap_or_default(),
        "reason": reason,
        "recovered_at": chrono::Local::now().timestamp_millis(),
        "original": original,
    });
    let encoded = serde_json::to_vec(&record)?;
    super::durable_write(backup, |out| {
        out.write_all(&encoded)?;
        Ok(())
    })?;
    let encoded = serde_json::to_vec(updated)?;
    super::durable_write(path, |out| {
        out.write_all(&encoded)?;
        Ok(())
    })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn journal_yields_complete_lines_and_drops_a_torn_tail_when_short() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("journal");
        // The trailing fragment ends in the middle of a multi-byte code point.
        let mut content = b"one\ntwo\n".to_vec();
        content.extend_from_slice(&"partial \u{1f600}".as_bytes()[..9]);
        fs::write(&path, &content).unwrap();
        let mut journal = Journal::open(&path, 100).unwrap();
        assert!(journal.is_short());
        let mut end = 0;
        assert_eq!(journal.next_committed(&mut end).unwrap().unwrap(), "one");
        assert_eq!(end, 4);
        assert_eq!(journal.next_committed(&mut end).unwrap().unwrap(), "two");
        assert_eq!(end, 8);
        assert!(journal.next_committed(&mut end).unwrap().is_none());
        assert_eq!(end, 8);

        // A committed region without its newline is corruption, not a torn tail.
        let mut journal = Journal::open(&path, 12).unwrap();
        assert!(!journal.is_short());
        let mut end = 0;
        assert_eq!(journal.next_committed(&mut end).unwrap().unwrap(), "one");
        assert_eq!(journal.next_committed(&mut end).unwrap().unwrap(), "two");
        assert!(journal.next_committed(&mut end).is_err());

        // Bytes beyond the committed offset are never read.
        let mut journal = Journal::open(&path, 4).unwrap();
        assert!(!journal.is_short());
        let mut end = 0;
        assert_eq!(journal.next_committed(&mut end).unwrap().unwrap(), "one");
        assert!(journal.next_committed(&mut end).unwrap().is_none());
        assert_eq!(end, 4);
    }

    #[test]
    fn journal_rejects_an_unexpected_end_before_the_scan_limit() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("journal");
        fs::write(&path, b"one\ntwo\n").unwrap();
        let mut journal = Journal::open(&path, 8).unwrap();
        // Simulate the file shrinking after it was opened.
        fs::write(&path, b"").unwrap();
        let mut end = 0;
        assert!(journal.next_committed(&mut end).is_err());
    }

    #[test]
    fn repair_keeps_the_original_snapshot_and_updates_only_the_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("metadata.json");
        let backup = backup_path(dir.path(), "metadata.json");
        assert_eq!(backup, dir.path().join("metadata.recovery.json"));
        fs::write(&path, br#"{"bytes":90,"messages":3,"unknown":true}"#).unwrap();
        let original: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        let mut updated = original.clone();
        updated["bytes"] = serde_json::json!(40);
        updated["messages"] = serde_json::json!(2);
        repair_snapshot(&path, &backup, &original, &updated, "torn tail").unwrap();
        let saved: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(saved["bytes"], 40);
        assert_eq!(saved["messages"], 2);
        assert_eq!(saved["unknown"], true);
        let record: Value = serde_json::from_slice(&fs::read(&backup).unwrap()).unwrap();
        assert_eq!(record["snapshot"], "metadata.json");
        assert_eq!(record["reason"], "torn tail");
        assert_eq!(record["original"]["bytes"], 90);
        assert_eq!(record["original"]["messages"], 3);
        assert_eq!(record["original"]["unknown"], true);
    }
}
