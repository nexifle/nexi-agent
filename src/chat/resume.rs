use super::*;
use crate::storage::{Summary, atomic_write};
use anyhow::{Context, Result, ensure};
use std::io::{BufRead, BufReader, Write};

#[derive(Default)]
pub struct Picker {
    entries: Vec<Summary>,
    pub matches: Vec<usize>,
    pub query: String,
    pub selected: usize,
    pub page: usize,
    pub error: String,
}

impl Picker {
    pub fn entry(&self, index: usize) -> Option<&Summary> {
        self.entries.get(*self.matches.get(index)?)
    }
    fn filter(&mut self) {
        let q = self.query.to_lowercase();
        self.matches = self
            .entries
            .iter()
            .enumerate()
            .filter(|(_, s)| {
                s.title.to_lowercase().contains(&q)
                    || s.id().contains(&q)
                    || s.model
                        .as_ref()
                        .is_some_and(|m| m.to_lowercase().contains(&q))
            })
            .map(|(i, _)| i)
            .collect();
        self.selected = 0;
        self.error.clear();
    }
    pub(super) fn insert(&mut self, text: &str) {
        self.query.push_str(&text.replace('\n', " "));
        self.filter();
    }
    pub(super) fn navigate(&mut self, key: Command) {
        let last = self.matches.len().saturating_sub(1);
        self.selected = match key {
            Command::Vertical(n) => self.selected.saturating_add_signed(n),
            Command::Page(n) | Command::HistoryPage(n) => self
                .selected
                .saturating_add_signed(n * self.page.max(1) as isize),
            Command::Home | Command::DraftStart => 0,
            Command::End | Command::DraftEnd => last,
            _ => self.selected,
        }
        .min(last);
    }
}

impl Chat {
    pub(super) fn open_resume(&mut self) {
        let query = self
            .draft
            .trim_start()
            .strip_prefix("/resume")
            .unwrap_or_default()
            .trim()
            .to_owned();
        self.draft.clear();
        self.cursor = 0;
        self.attachments.clear();
        let mut picker = Picker {
            query,
            ..Default::default()
        };
        match self
            .directory
            .as_ref()
            .context("Session storage unavailable")
            .and_then(SessionDir::list)
        {
            Ok(entries) => {
                picker.entries = entries;
                picker.filter();
            }
            Err(e) => picker.error = e.to_string(),
        }
        self.picker = Some(picker);
    }
    pub(super) fn resume_key(&mut self, key: u8) -> bool {
        let p = self.picker.as_mut().unwrap();
        match key {
            4 => return false,
            3 if p.query.is_empty() => return false,
            3 | 23 => {
                p.query.clear();
                p.filter();
            }
            8 | 127 => {
                p.query.truncate(
                    p.query
                        .grapheme_indices(true)
                        .next_back()
                        .map_or(0, |(i, _)| i),
                );
                p.filter();
            }
            13 => self.resume_path = p.entry(p.selected).map(|s| s.path.clone()),
            32.. => {
                self.pending.push(key);
                match std::str::from_utf8(&self.pending) {
                    Ok(t) => p.insert(&clean(t)),
                    Err(e) if e.error_len().is_none() => return true,
                    _ => {}
                }
                self.pending.clear();
            }
            _ => {}
        }
        true
    }

    pub fn save_chat(&self) -> Result<()> {
        let Some(dir) = &self.directory else {
            return Ok(());
        };
        let Some((_, title)) = self.messages.iter().find(|(mark, _)| *mark == '›') else {
            return Ok(());
        };
        let summary = Summary {
            cwd: std::env::current_dir()?,
            updated: chrono::Local::now().timestamp_millis(),
            title: title
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
                .chars()
                .take(180)
                .collect(),
            messages: self.messages.len(),
            agents: self.team.as_ref().map_or(0, |t| t.count()),
            model: self.status.clone(),
            path: Default::default(),
        };
        atomic_write(&dir.path().join("chat.jsonl"), |out| {
            serde_json::to_writer(&mut *out, &summary)?;
            writeln!(out)?;
            serde_json::to_writer(&mut *out, &(self.usage, self.estimate))?;
            writeln!(out)?;
            for (i, message) in self.messages.iter().enumerate() {
                serde_json::to_writer(
                    &mut *out,
                    &(
                        message,
                        self.message_attachments.get(&i),
                        self.activities.get(&i),
                    ),
                )?;
                writeln!(out)?;
            }
            Ok(())
        })
    }

    pub fn restore_chat(&mut self, dir: SessionDir) -> Result<()> {
        let path = dir.path().join("chat.jsonl");
        if path.try_exists()? {
            let mut lines = BufReader::new(std::fs::File::open(path)?).lines();
            let summary: Summary =
                serde_json::from_str(&lines.next().context("Missing session header")??)?;
            ensure!(
                summary.cwd == std::env::current_dir()?,
                "Session belongs to another working directory"
            );
            let (usage, estimate) = serde_json::from_str(&lines.next().context("Missing usage")??)?;
            let mut messages = Vec::new();
            let mut attachments = BTreeMap::new();
            let mut activities = BTreeMap::new();
            for line in lines {
                let ((mark, text), items, group): (
                    (char, String),
                    Option<Vec<Attachment>>,
                    Option<Activity>,
                ) = serde_json::from_str(&line?)?;
                ensure!(
                    clean(&text) == text && !mark.is_control(),
                    "Invalid session text"
                );
                if let Some(items) = items {
                    let mut end = 0;
                    for item in &items {
                        ensure!(
                            item.range.start >= end && text.get(item.range.clone()).is_some(),
                            "Invalid attachment range"
                        );
                        if let Body::Image(path) = &item.body {
                            ensure!(
                                path.parent() == Some(dir.path())
                                    && path.extension().is_some_and(|s| s == "png"),
                                "Invalid session image"
                            );
                        }
                        end = item.range.end;
                    }
                    attachments.insert(messages.len(), items);
                }
                if let Some(mut group) = group {
                    ensure!(!group.actions.is_empty(), "Empty activity");
                    group.failures = 0;
                    for action in &mut group.actions {
                        action.name = clean(&action.name).replace('\n', " ");
                        action.target = clean(&action.target).replace('\n', " ");
                        if action.state == ActionState::Running {
                            action.state = ActionState::Failed("Interrupted".into());
                        }
                        if let ActionState::Failed(reason) = &mut action.state {
                            *reason = clean(reason).replace('\n', " ");
                            group.failures += 1;
                        }
                    }
                    activities.insert(messages.len(), group);
                }
                messages.push((mark, text));
            }
            ensure!(messages.len() == summary.messages, "Incomplete session");
            self.messages = messages;
            self.activities = activities;
            self.message_attachments = attachments;
            self.usage = usage;
            self.estimate = estimate;
            self.scroll = vec![Scroll::Bottom];
            self.retry = None;
            self.streaming = None;
            self.running_agents = 0;
        }
        self.directory = Some(dir);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::view::Renderer;

    fn new_chat(root: &Path) -> Chat {
        Chat {
            directory: Some(SessionDir::create(root, chrono::Local::now().date_naive()).unwrap()),
            ..Default::default()
        }
    }

    #[test]
    fn resume_round_trip_skips_empty_and_foreign_sessions_and_preserves_attachments() {
        let root = tempfile::tempdir().unwrap();
        let mut chat = new_chat(root.path());
        let dir = chat.directory.as_ref().unwrap();
        let path = dir.path().to_owned();
        let image = path.join("image-5.png");
        std::fs::write(&image, b"fixture").unwrap();
        chat.input(b"First ");
        chat.insert_paste("long text\n".repeat(40).into_bytes());
        chat.attach_image(5, image.clone());
        chat.input(b"\r");
        chat.messages.push(('●', "answer".into()));
        chat.save_chat().unwrap();
        let expected = chat.copy_text(0);
        let mut other = new_chat(root.path());
        assert!(other.directory.as_ref().unwrap().select("").is_err());
        drop(chat);
        let foreign = new_chat(root.path());
        let foreign_path = foreign
            .directory
            .as_ref()
            .unwrap()
            .path()
            .join("chat.jsonl");
        let original = std::fs::read_to_string(path.join("chat.jsonl")).unwrap();
        let mut summary: Summary = serde_json::from_str(original.lines().next().unwrap()).unwrap();
        summary.cwd = root.path().join("other");
        std::fs::write(foreign_path, serde_json::to_string(&summary).unwrap()).unwrap();
        let dir = other.directory.as_ref().unwrap();
        assert_eq!(dir.list().unwrap().len(), 1);
        assert!(dir.select("unknown").is_err());
        let selected = dir.select("").unwrap();
        assert_eq!(selected.path(), path);
        other.restore_chat(selected).unwrap();
        assert_eq!(other.messages[1].1, "answer");
        assert_eq!(other.copy_text(0), expected);
        assert_eq!(other.images(Some(0)).next().unwrap().1, image);
    }

    #[test]
    fn picker_filters_pages_resizes_and_decodes_terminal_variants() {
        let root = tempfile::tempdir().unwrap();
        for n in 0..12 {
            let mut chat = new_chat(root.path());
            chat.input(format!("Project {n} 界\r").as_bytes());
            chat.save_chat().unwrap();
        }
        let mut chat = new_chat(root.path());
        let mut renderer = Renderer::default();
        chat.input(b"/resume\r");
        for size in [(8, 3), (32, 8), (90, 12)] {
            assert!(renderer.render(&mut chat, size).contains("Resume"));
        }
        for seq in [b"\x1b[B".as_slice(), b"\x1bOB", b"\x1b[57353u"] {
            chat.input(seq);
        }
        assert_eq!(chat.picker.as_ref().unwrap().selected, 3);
        chat.input(b"\x1b[6~\x1b[<65;2;3M");
        assert_eq!(chat.picker.as_ref().unwrap().selected, 10);
        chat.input(b"\x1b[H\x1b[200~PROJECT 7 \x1b[201~");
        for b in "界".bytes() {
            chat.input(&[b]);
        }
        assert_eq!(chat.picker.as_ref().unwrap().matches.len(), 1);
        chat.input(b"\x1b[27;1;13~");
        assert!(chat.resume_path.is_some());
        chat.input(b"\x1b[27u");
        assert!(chat.picker.is_none());
        chat.input(b"/resume xyz\r");
        assert!(renderer.render(&mut chat, (80, 20)).contains("No matching"));
        chat.input(b"\x03\x1b");
        assert!(chat.expire_escape());
        assert!(chat.picker.is_none());
    }
}
