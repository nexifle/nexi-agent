//! Global prompt history shared by every session.
//!
//! Submitted prompts are stored newest first in
//! `~/.nexi-agent/prompt-history.json` (`0600`), capped at [`LIMIT`]. Every
//! submit merges into that file under an exclusive lock on
//! `prompt-history.lock`, so Nexi processes running side by side add their
//! prompts to the same list instead of overwriting each other. The composer
//! browses the list with the arrow keys; [`crate::chat::Chat`] keeps the
//! position and the draft that was in the composer, so leaving the history
//! restores that draft.

use crate::platform::PrivateMode;
use crate::storage::{ROOT, atomic_write};
use serde::{Deserialize, Serialize};
use std::{
    env, fs, io,
    path::{Path, PathBuf},
};

/// Prompts kept across every session. Older prompts fall off the end.
pub const LIMIT: usize = 200;

/// File name inside the Nexi state directory.
const FILE: &str = "prompt-history.json";

/// Lock file guarding the read, merge and write of [`FILE`]. It is never
/// replaced, so every process locks the same inode.
const LOCK: &str = "prompt-history.lock";

/// On-disk shape. A missing field keeps older files readable.
#[derive(Deserialize)]
struct Stored {
    #[serde(default)]
    prompts: Vec<String>,
}

#[derive(Serialize)]
struct StoredRef<'a> {
    prompts: &'a [String],
}

/// Prompts submitted in any session of this user, newest first.
#[derive(Debug, Default)]
pub struct PromptHistory {
    prompts: Vec<String>,
    /// Persistence target. `None` keeps the history in memory, which is what a
    /// missing home directory and the unit tests use.
    path: Option<PathBuf>,
}

impl PromptHistory {
    /// History in the default location. A missing, unreadable or corrupt file
    /// starts an empty history: browsing prompts is never why a session fails.
    pub fn open() -> Self {
        Self::default_path().map_or_else(Self::default, Self::load)
    }

    /// `~/.nexi-agent/prompt-history.json`.
    pub fn default_path() -> Option<PathBuf> {
        env::home_dir().map(|home| home.join(ROOT).join(FILE))
    }

    /// Load `path`, keeping the newest [`LIMIT`] prompts.
    pub fn load(path: impl Into<PathBuf>) -> Self {
        let path = path.into();
        let prompts = read(&path);
        Self {
            prompts,
            path: Some(path),
        }
    }

    /// Remember a submitted prompt. A repeat moves the prompt to the front
    /// instead of appearing twice, and blank text is ignored.
    ///
    /// With a backing file the shared list is read under the lock first, so
    /// prompts another running Nexi wrote since this one started survive.
    pub fn record(&mut self, prompt: &str) {
        let Some(prompt) = Self::normalized(prompt.to_owned()) else {
            return;
        };
        let prompts = match self.path.as_deref() {
            Some(path) => match update(path, &self.prompts, &prompt) {
                Ok(prompts) => prompts,
                // A history write never fails a submitted prompt, and the
                // composer owns the terminal, so a full disk or a read-only
                // home only costs the entry, not the turn. The prompt still
                // joins the list this process browses.
                Err(_) => Self::merged(&[], &self.prompts, &prompt),
            },
            None => Self::merged(&[], &self.prompts, &prompt),
        };
        self.prompts = prompts;
    }

    /// Newest first. Only the tests read the whole list.
    #[cfg(test)]
    pub fn entries(&self) -> &[String] {
        &self.prompts
    }

    pub fn len(&self) -> usize {
        self.prompts.len()
    }

    pub fn is_empty(&self) -> bool {
        self.prompts.is_empty()
    }

    /// Prompt `index` counted from the newest.
    pub fn entry(&self, index: usize) -> Option<&str> {
        self.prompts.get(index).map(String::as_str)
    }

    fn normalized(prompt: String) -> Option<String> {
        let prompt = prompt.trim_end();
        (!prompt.trim().is_empty()).then(|| prompt.to_owned())
    }

    /// Merge `prompt` in front of the shared list, then whatever this process
    /// knows that the file does not: a prompt submitted here keeps its
    /// position even when the file lost it, and a repeated prompt lands on top
    /// once.
    fn merged(disk: &[String], local: &[String], prompt: &str) -> Vec<String> {
        let mut prompts = vec![prompt.to_owned()];
        for entry in disk.iter().chain(local) {
            if entry != prompt && !prompts.contains(entry) && prompts.len() < LIMIT {
                prompts.push(entry.clone());
            }
        }
        prompts
    }
}

/// Prompts stored in `path`, newest first. A missing, unreadable or corrupt
/// file reads as an empty history.
///
/// Readers need no lock: [`write`] replaces the file by rename, so a reader
/// sees either the previous list or the next one, never half of it.
fn read(path: &Path) -> Vec<String> {
    let prompts = fs::read_to_string(path)
        .ok()
        .and_then(|text| serde_json::from_str::<Stored>(&text).ok())
        .map(|stored| stored.prompts)
        .unwrap_or_default();
    let mut cleaned: Vec<String> = Vec::new();
    for prompt in prompts {
        let Some(prompt) = PromptHistory::normalized(prompt) else {
            continue;
        };
        // A hand-edited file may repeat entries or exceed the cap.
        if cleaned.len() < LIMIT && !cleaned.contains(&prompt) {
            cleaned.push(prompt);
        }
    }
    cleaned
}

/// Merge `prompt` into `path` under the exclusive lock and return the list
/// that was written.
fn update(path: &Path, local: &[String], prompt: &str) -> anyhow::Result<Vec<String>> {
    let parent = path
        .parent()
        .ok_or_else(|| anyhow::anyhow!("History path has no directory"))?;
    fs::DirBuilder::new()
        .recursive(true)
        .private_mode(0o700)
        .create(parent)?;
    // Held until this function returns, which also releases it on error.
    let lock = fs::OpenOptions::new()
        .create(true)
        .write(true)
        // Never truncate: every process must lock the same inode.
        .truncate(false)
        .private_mode(0o600)
        .open(path.with_file_name(LOCK))?;
    lock.lock()?;
    let prompts = PromptHistory::merged(&read(path), local, prompt);
    write(path, &prompts)?;
    Ok(prompts)
}

fn write(path: &Path, prompts: &[String]) -> anyhow::Result<()> {
    let mut data = serde_json::to_vec(&StoredRef { prompts })?;
    data.push(b'\n');
    atomic_write(path, |out| {
        io::Write::write_all(out, &data)?;
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn history_is_shared_capped_deduplicated_and_private() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join(ROOT).join(FILE);
        let mut history = PromptHistory::load(&path);
        assert!(history.is_empty() && history.entries().is_empty());
        for i in 0..LIMIT + 5 {
            history.record(&format!("prompt {i}"));
        }
        assert_eq!(history.len(), LIMIT);
        assert_eq!(history.entry(0), Some("prompt 204"));
        assert_eq!(history.entry(LIMIT - 1), Some("prompt 5"));
        assert_eq!(history.entry(LIMIT), None);

        // Blank input never reaches the list, and a repeat moves to the front.
        history.record("\n \t");
        assert_eq!(history.len(), LIMIT);
        history.record("prompt 42");
        assert_eq!(history.entry(0), Some("prompt 42"));
        assert_eq!(
            history
                .entries()
                .iter()
                .filter(|p| *p == "prompt 42")
                .count(),
            1
        );
        history.record("multi\nline\n");
        assert_eq!(history.entry(0), Some("multi\nline"));

        // Another session reads the same global list.
        let reopened = PromptHistory::load(&path);
        assert_eq!(reopened.entries(), history.entries());
        assert_eq!(reopened.len(), LIMIT);
        #[cfg(unix)]
        {
            let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "{mode:o}");
        }
    }

    #[test]
    fn unreadable_history_starts_empty_and_a_hand_edited_file_is_cleaned() {
        let temp = tempfile::tempdir().unwrap();
        let corrupt = temp.path().join("corrupt.json");
        fs::write(&corrupt, b"{ not json").unwrap();
        assert!(PromptHistory::load(&corrupt).is_empty());

        let edited = temp.path().join("edited.json");
        let prompts = vec!["newest".to_owned(), "  ".to_owned(), "newest".to_owned()]
            .into_iter()
            .chain((0..LIMIT).map(|i| format!("old {i}")))
            .collect::<Vec<_>>();
        fs::write(
            &edited,
            serde_json::to_vec(&StoredRef { prompts: &prompts }).unwrap(),
        )
        .unwrap();
        let history = PromptHistory::load(&edited);
        assert_eq!(history.len(), LIMIT);
        assert_eq!(history.entry(0), Some("newest"));
        assert_eq!(history.entry(1), Some("old 0"));
    }

    #[test]
    fn a_submit_merges_prompts_another_process_wrote_meanwhile() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join(ROOT).join(FILE);
        // Two Nexi processes that both loaded the same empty history.
        let mut first = PromptHistory::load(&path);
        let mut second = PromptHistory::load(&path);

        first.record("first one");
        second.record("second one");
        assert_eq!(second.entries(), ["second one", "first one"]);

        // `first` still only knows its own prompt: its next submit must not
        // drop what `second` wrote, and the merged order stays newest first.
        first.record("first two");
        assert_eq!(first.entries(), ["first two", "second one", "first one"]);
        assert_eq!(PromptHistory::load(&path).entries(), first.entries());

        // A prompt this process knows survives the file going missing, and a
        // repeat of the other process's prompt moves to the front once.
        fs::remove_file(&path).unwrap();
        first.record("second one");
        assert_eq!(
            first.entries(),
            ["second one", "first two", "first one"],
            "local prompts survive a missing file"
        );
        #[cfg(unix)]
        {
            let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "{mode:o}");
        }
    }

    #[test]
    fn concurrent_processes_never_overwrite_each_other() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join(ROOT).join(FILE);
        let threads = 4;
        let each = 25;
        std::thread::scope(|scope| {
            for thread in 0..threads {
                let path = path.clone();
                scope.spawn(move || {
                    let mut history = PromptHistory::load(&path);
                    for i in 0..each {
                        history.record(&format!("thread {thread} prompt {i}"));
                    }
                });
            }
        });
        let prompts = PromptHistory::load(&path);
        assert_eq!(prompts.len(), threads * each);
        for thread in 0..threads {
            for i in 0..each {
                let prompt = format!("thread {thread} prompt {i}");
                assert!(prompts.entries().contains(&prompt), "{prompt} was lost");
            }
        }
    }
}
