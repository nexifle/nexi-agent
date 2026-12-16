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
                    || s.opening.to_lowercase().contains(&q)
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

// Prefer the first request over greetings, Markdown decoration and pasted data.
// Keep identifiers, file names and the language of the original prompt intact.
fn topic(text: &str) -> Option<String> {
    for line in text.lines() {
        let mut line = line.trim();
        if let Some((marker, rest)) = line.split_once(' ')
            && (matches!(marker, "-" | "*" | ">") || marker.chars().all(|c| c == '#'))
        {
            line = rest.trim_start();
        }
        if line.starts_with("```") {
            continue;
        }
        const PREFIXES: &[&str] = &[
            "hello",
            "hey",
            "hi",
            "halo",
            "hai",
            "could you",
            "can you",
            "please",
            "tolong",
            "mohon",
        ];
        const SEPARATORS: &[char] = &[' ', ',', '!', '.', '?', ':'];
        while let Some(rest) = PREFIXES.iter().find_map(|prefix| {
            let (head, rest) = line.split_at_checked(prefix.len())?;
            (head.eq_ignore_ascii_case(prefix) && (rest.is_empty() || rest.starts_with(SEPARATORS)))
                .then_some(rest)
        }) {
            line = rest.trim_start_matches(SEPARATORS);
        }
        let mut title = String::new();
        for word in line.split_whitespace().take(10) {
            let word = word.trim_matches(['*', '`']);
            let end = word.ends_with(['.', '!', '?']);
            let word = word
                .trim_end_matches(['.', '!', '?'])
                .trim_matches(['*', '`']);
            if !word.is_empty() {
                if !title.is_empty() {
                    title.push(' ');
                }
                title.push_str(word);
            }
            if end {
                break;
            }
        }
        if title.chars().any(char::is_alphanumeric) {
            return Some(crate::wizard::fit(&title, 60));
        }
    }
    None
}

impl Chat {
    fn session_title(&self, opening: &str) -> String {
        let mut fallback = opening;
        for (id, (mark, text)) in self.messages.iter().enumerate() {
            if *mark != '›' {
                continue;
            }
            let mut prompt = String::new();
            let mut offset = 0;
            for item in self.message_attachments.get(&id).into_iter().flatten() {
                fallback = match item.body {
                    Body::Image(_) => "Image discussion",
                    Body::Text(_) => "Pasted text",
                };
                prompt.push_str(&text[offset..item.range.start]);
                prompt.push(' ');
                offset = item.range.end;
            }
            prompt.push_str(&text[offset..]);
            if let Some(title) = topic(&prompt) {
                return title;
            }
        }
        crate::wizard::fit(fallback, 60)
    }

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
            13 => {
                self.session_action = p
                    .entry(p.selected)
                    .map(|s| SessionAction::Resume(s.path.clone()))
            }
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
        let Some((_, first)) = self.messages.iter().find(|(mark, _)| *mark == '›') else {
            return Ok(());
        };
        let opening = first
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .chars()
            .take(180)
            .collect::<String>();
        let summary = Summary {
            cwd: std::env::current_dir()?,
            updated: chrono::Local::now().timestamp_millis(),
            title: self.session_title(&opening),
            opening,
            messages: self.messages.len(),
            agents: self.team.as_ref().map_or(0, |t| t.count()),
            model: self.status.clone(),
            path: Default::default(),
        };
        atomic_write(&dir.writable_path()?.join("chat.jsonl"), |out| {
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

    // Only replace the active conversation after the new one loads successfully.
    pub fn switch_chat(&mut self, dir: SessionDir) -> Result<()> {
        let mut next = Self::default();
        next.restore_chat(dir)?;
        next.workdir = std::mem::take(&mut self.workdir);
        next.config = std::mem::take(&mut self.config);
        next.config_path = std::mem::take(&mut self.config_path);
        next.commands = std::mem::take(&mut self.commands);
        next.backspace_is_bs = self.backspace_is_bs;
        next.background = self.background;
        *self = next;
        Ok(())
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
            directory: Some(SessionDir::pending(root, chrono::Local::now().date_naive())),
            ..Default::default()
        }
    }

    #[test]
    fn empty_sessions_and_resume_search_leave_no_directories() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("sessions");
        let mut chat = new_chat(&root);
        for _ in 0..2 {
            chat.messages.push(('!', "Local notification".into()));
            chat.input(b"unsent draft");
            chat.save_chat().unwrap();
            let dir = chat.directory.as_ref().unwrap();
            assert!(dir.list().unwrap().is_empty());
            assert!(dir.select("").is_err());
            chat.switch_chat(SessionDir::pending(
                &root,
                chrono::Local::now().date_naive(),
            ))
            .unwrap();
            assert!(!root.exists());
        }
        let shared = chat.directory.clone().unwrap();
        chat.input(b"first message\r");
        chat.save_chat().unwrap();
        assert!(shared.writable_path().unwrap().join("chat.jsonl").is_file());
        assert_eq!(shared.list().unwrap().len(), 1);
        drop(chat);
        assert!(shared.select("").is_err());
        drop(shared);
        assert!(new_chat(&root).directory.unwrap().select("").is_ok());
    }

    #[test]
    fn titles_keep_identifiers_and_respect_unicode_cell_width() {
        assert_eq!(
            topic("Hi!\n### Could you please fix `src/main.rs`? More details").unwrap(),
            "fix src/main.rs"
        );
        assert_eq!(
            topic("Halo, tolong perbaiki fitur resume. Terima kasih").unwrap(),
            "perbaiki fitur resume"
        );
        assert_eq!(topic("history of Rust").unwrap(), "history of Rust");
        assert_eq!(topic("Hello!"), None);
        assert!(topic(&"界".repeat(90)).unwrap().width() <= 60);
    }

    #[test]
    fn attachment_only_session_gets_a_provisional_name() {
        let mut chat = Chat::default();
        chat.attach_image(1, "image-1.png".into());
        chat.input(b"\r");
        assert_eq!(chat.session_title("[#image 1]"), "Image discussion");
        chat.input(b"Please explain this layout\r");
        assert_eq!(chat.session_title("[#image 1]"), "explain this layout");
    }

    #[test]
    fn name_survives_resume_and_the_original_opening_remains_searchable() {
        let root = tempfile::tempdir().unwrap();
        let mut chat = new_chat(root.path());
        chat.input(b"Hello!\r");
        chat.insert_paste("private log\n".repeat(40).into_bytes());
        chat.input(b" Please fix login. Additional context\r");
        chat.save_chat().unwrap();
        drop(chat);
        let mut chat = new_chat(root.path());
        chat.input(b"/resume hello\r");
        let selected = chat.picker.as_ref().unwrap().entry(0).unwrap();
        assert_eq!(selected.title, "fix login");
        let dir = SessionDir::resume(selected.path.clone()).unwrap();
        chat.input(b"\x1b[27u");
        chat.restore_chat(dir).unwrap();
        chat.input(b"Unrelated follow-up\r");
        chat.save_chat().unwrap();
        chat.input(b"/resume login\r");
        assert_eq!(
            chat.picker.as_ref().unwrap().entry(0).unwrap().title,
            "fix login"
        );
    }

    #[test]
    fn resume_round_trip_skips_empty_and_foreign_sessions_and_preserves_attachments() {
        let root = tempfile::tempdir().unwrap();
        let mut chat = new_chat(root.path());
        let dir = chat.directory.as_ref().unwrap();
        let path = dir.writable_path().unwrap().to_owned();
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
            .writable_path()
            .unwrap()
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
    fn fresh_session_resets_conversation_and_preserves_the_saved_chat() {
        let root = tempfile::tempdir().unwrap();
        let mut chat = new_chat(root.path());
        chat.workdir = "workspace".into();
        chat.backspace_is_bs = true;
        chat.input(b"old prompt\r");
        chat.usage.total = Some(120);
        chat.save_chat().unwrap();
        chat.waiting = true;
        chat.append_delta("partial");
        chat.input(b"/clear\r");
        chat.save_chat().unwrap();
        let next = SessionDir::pending(root.path(), chrono::Local::now().date_naive());
        chat.switch_chat(next).unwrap();
        assert!(chat.messages.is_empty() && chat.draft.is_empty());
        assert!(!chat.waiting && chat.streaming.is_none() && chat.usage.total.is_none());
        assert!(chat.backspace_is_bs);
        assert_eq!(chat.workdir, "workspace");
        chat.input(b"\x1a");
        assert!(chat.draft.is_empty());
        let old = chat.directory.as_ref().unwrap().select("").unwrap();
        chat.switch_chat(old).unwrap();
        assert_eq!(
            chat.messages,
            [('›', "old prompt".into()), ('●', "partial".into())]
        );
    }

    #[test]
    fn narrow_picker_keeps_selection_search_and_shortcuts_visible() {
        let root = tempfile::tempdir().unwrap();
        let mut chat = new_chat(root.path());
        chat.input(b"Please fix login forms on mobile devices\r");
        chat.save_chat().unwrap();
        let mut renderer = Renderer::default();
        chat.input(b"/resume\r");
        let frame = renderer.render(&mut chat, (20, 14));
        assert!(
            frame.contains("› fix login forms")
                && frame.contains("on mobile")
                && frame.contains("devices")
        );
        assert!(frame.contains("1 msg") && frame.contains("Current · "));
        assert!(frame.contains("↑↓  Enter  Esc"));
        assert!(!frame.contains('…'));
        chat.input("long search with a wide tail 界".as_bytes());
        for cols in [14, 16, 20, 30, 40, 60] {
            let frame = renderer.render(&mut chat, (cols, 10));
            assert!(frame.contains("界▏") && frame.contains("Esc"));
        }
        chat.input(b"\x03");
        assert!(renderer.render(&mut chat, (16, 6)).contains("› fix login"));
        assert!(
            renderer
                .render(&mut chat, (90, 20))
                .contains("fix login forms on mobile devices")
        );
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
        assert!(matches!(
            chat.session_action.take(),
            Some(SessionAction::Resume(_))
        ));
        chat.input(b"\x1b[27u");
        assert!(chat.picker.is_none());
        chat.input(b"/resume xyz\r");
        assert!(renderer.render(&mut chat, (80, 20)).contains("No matching"));
        chat.input(b"\x03\x1b");
        assert!(chat.expire_escape());
        assert!(chat.picker.is_none());
    }
}
