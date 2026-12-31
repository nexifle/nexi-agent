use super::*;
use crate::storage::{
    Summary, append_journal, atomic_write, durable_write, same_directory, sync_dir, synced_write,
};
use anyhow::{Context, Result, ensure};
use std::io::Write;

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(untagged)]
enum SavedUsage {
    Current(Usage, Estimate, SessionUsage, Option<CacheTarget>),
    V2(Usage, Estimate, SessionUsage),
    Legacy(Usage, Estimate),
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

#[derive(serde::Serialize, serde::Deserialize)]
struct Metadata {
    #[serde(flatten)]
    summary: Summary,
    usage: SavedUsage,
    bytes: u64,
}

// Accept the optional submission time from the earlier prompt layout. Indexed
// rows replace mutable messages (streaming replies and tool groups) or extend the transcript.
#[derive(serde::Deserialize)]
struct Row(
    (char, String),
    Option<Vec<Attachment>>,
    Option<Activity>,
    #[serde(default)] Option<i64>,
);

#[derive(Default)]
pub(super) struct Transcript {
    bytes: u64,
    unchanged: usize,
    metadata: Vec<u8>,
}

/// Prepared sibling session produced by [`Chat::prepare_fork`] before the host
/// switches the live worker to it via [`Chat::apply_fork`].
pub struct ForkedSession {
    pub dir: SessionDir,
    pub empty_history: bool,
    pub model_override: Option<String>,
    pub memory_override: Option<bool>,
    notice: String,
    draft: String,
    attachments: Vec<Attachment>,
}

fn copy_supporting_files(src: &Path, dst: &Path, cut: Option<(&[String], usize)>) -> Result<()> {
    crate::llm::context::copy_journal(src, dst, "context-0.jsonl", cut)?;
    for file in ["workspace-guide.json", "project-memory.json"] {
        copy_regular_file(&src.join(file), &dst.join(file))?;
    }
    copy_tool_results(src, dst)?;
    if cut.is_none() {
        crate::team::copy_team_state(src, dst)?;
    }
    Ok(())
}

fn copy_regular_file(src: &Path, dst: &Path) -> Result<()> {
    if !src
        .symlink_metadata()
        .is_ok_and(|meta| meta.file_type().is_file())
    {
        return Ok(());
    }
    let data = crate::storage::read_regular(src)?;
    atomic_write(dst, |out| Ok(out.write_all(&data)?))
}

fn copy_tool_results(src_dir: &Path, dst_dir: &Path) -> Result<()> {
    let src_root = src_dir.join("tool-results");
    if !src_root
        .symlink_metadata()
        .is_ok_and(|meta| meta.file_type().is_dir())
    {
        return Ok(());
    }
    let dst_root = dst_dir.join("tool-results");
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(&dst_root)?;
    for entry in std::fs::read_dir(&src_root)? {
        let entry = entry?;
        if !entry.file_type()?.is_file() {
            continue;
        }
        let data = crate::storage::read_regular(&entry.path())?;
        atomic_write(&dst_root.join(entry.file_name()), |out| {
            Ok(out.write_all(&data)?)
        })?;
    }
    Ok(())
}

fn copy_image_into(target_dir: &mut SessionDir, old_path: &Path) -> Result<PathBuf> {
    let file_name = old_path
        .file_name()
        .context("Image attachment has no file name")?;
    let dst_root = target_dir.writable_path()?.to_owned();
    let dst_path = dst_root.join(file_name);
    if !dst_path.try_exists()? {
        let data = crate::storage::read_regular(old_path)?;
        durable_write(&dst_path, |out| Ok(out.write_all(&data)?))?;
    }
    if let Some(number) = file_name
        .to_str()
        .and_then(|name| name.strip_prefix("image-"))
        .and_then(|name| name.strip_suffix(".png"))
        .and_then(|num| num.parse::<usize>().ok())
    {
        target_dir.note_image_number(number);
    }
    Ok(dst_path)
}

fn copy_attachments_into(
    target_dir: &mut SessionDir,
    attachments: &[Attachment],
) -> Result<Vec<Attachment>> {
    let mut copied = Vec::with_capacity(attachments.len());
    for item in attachments {
        let body = match &item.body {
            Body::Text(text) => Body::Text(text.clone()),
            Body::Image(path) => Body::Image(copy_image_into(target_dir, path)?),
        };
        copied.push(Attachment {
            range: item.range.clone(),
            body,
        });
    }
    Ok(copied)
}

fn with_fork_suffix(title: &str) -> String {
    if title.ends_with(" (fork)") {
        title.to_owned()
    } else {
        format!("{title} (fork)")
    }
}

impl Transcript {
    pub(super) fn changed(&mut self, index: usize) {
        self.unchanged = self.unchanged.min(index);
    }
}

impl Chat {
    pub(crate) fn workspace_title(&self) -> String {
        const TITLE_BYTES: usize = 1024;
        if let Some(title) = &self.manual_title {
            return normalized_prefix(
                &clean(&title[..title.floor_char_boundary(TITLE_BYTES)]),
                180,
            );
        }
        let messages = &self.messages[..self.messages.len().min(64)];
        let opening = Self::opening(messages, TITLE_BYTES);
        let title = self.title_from(
            messages,
            opening.as_deref().unwrap_or("New session"),
            TITLE_BYTES,
        );
        normalized_prefix(&clean(&title), 180)
    }

    fn session_opening(&self) -> Option<String> {
        Self::opening(&self.messages, usize::MAX)
    }

    fn opening(messages: &[(char, String)], bytes: usize) -> Option<String> {
        let (_, first) = messages.iter().find(|(mark, _)| *mark == '›')?;
        Some(normalized_prefix(
            &first[..first.floor_char_boundary(bytes)],
            180,
        ))
    }

    fn session_title(&self, opening: &str) -> String {
        self.title_from(&self.messages, opening, usize::MAX)
    }

    fn title_from(&self, messages: &[(char, String)], opening: &str, bytes: usize) -> String {
        if let Some(title) = &self.manual_title {
            return title[..title.floor_char_boundary(bytes)].to_owned();
        }
        let mut fallback = opening;
        for (id, (mark, text)) in messages.iter().enumerate() {
            if *mark != '›' {
                continue;
            }
            let end = text.floor_char_boundary(bytes);
            let mut prompt = String::new();
            let mut offset = 0;
            for item in self.message_attachments.get(&id).into_iter().flatten() {
                if item.range.start >= end {
                    break;
                }
                fallback = match item.body {
                    Body::Image(_) => "Image discussion",
                    Body::Text(_) => "Pasted text",
                };
                prompt.push_str(&text[offset..item.range.start]);
                prompt.push(' ');
                offset = item.range.end.min(end);
            }
            prompt.push_str(&text[offset..end]);
            if let Some(title) = topic(&prompt) {
                return if self.forked {
                    with_fork_suffix(&crate::wizard::fit(&title, 53))
                } else {
                    title
                };
            }
        }
        let base = crate::wizard::fit(fallback, if self.forked { 53 } else { 60 });
        if self.forked {
            with_fork_suffix(&base)
        } else {
            base
        }
    }

    pub fn save_chat(&mut self) -> Result<()> {
        self.save_transcript(self.team.as_ref().map_or(0, |t| t.count()))
    }

    fn save_transcript(&mut self, agents: usize) -> Result<()> {
        let Some(dir) = &self.directory else {
            return Ok(());
        };
        let Some(opening) = self.session_opening() else {
            return Ok(());
        };
        let mut summary = Summary {
            cwd: std::env::current_dir()?,
            updated: 0,
            title: self.session_title(&opening),
            manual_title: self.manual_title.is_some(),
            forked: self.forked,
            opening,
            messages: self.messages.len(),
            agents,
            model: self.status.clone(),
            session_model: self
                .model_override
                .clone()
                .or_else(|| self.active_model_id()),
            session_memory: self.memory_override,
            path: Default::default(),
        };
        let usage = SavedUsage::Current(
            self.usage,
            self.estimate,
            self.totals,
            self.cache_target.as_ref().map(CacheTarget::sanitized),
        );
        let metadata = serde_json::to_vec(&(&summary, &usage))?;
        let start = self.journal.unchanged.min(self.messages.len());
        if start == self.messages.len() && self.journal.metadata == metadata {
            return Ok(());
        }
        summary.updated = chrono::Local::now().timestamp_millis();
        let root = dir.writable_path()?;
        let path = root.join("chat.jsonl");
        let mut data = Vec::new();
        let initial = self.journal.bytes == 0;
        if initial {
            serde_json::to_writer(&mut data, &summary)?;
            data.push(b'\n');
            serde_json::to_writer(&mut data, &usage)?;
            data.push(b'\n');
        }
        for i in start..self.messages.len() {
            let row = (
                &self.messages[i],
                self.message_attachments.get(&i),
                self.activities.get(&i),
            );
            if initial {
                data.extend(crate::storage::record::encode(root, &row)?);
            } else {
                data.extend(crate::storage::record::encode(root, &(i, row))?);
            }
            data.push(b'\n');
        }
        let bytes = if initial {
            synced_write(&path, |out| Ok(out.write_all(&data)?))?;
            data.len() as u64
        } else {
            let end = append_journal(&path, self.journal.bytes, &data)?;
            synced_write(&root.join("metadata.json"), |out| {
                serde_json::to_writer(
                    out,
                    &Metadata {
                        summary,
                        usage,
                        bytes: end,
                    },
                )?;
                Ok(())
            })?;
            end
        };
        self.journal = Transcript {
            bytes,
            unchanged: self.messages.len(),
            metadata,
        };
        // Publish state before the directory sync so a failed sync never makes
        // a retry rewrite bytes that were already renamed into place.
        sync_dir(root)?;
        Ok(())
    }

    // Only replace the active conversation after the new one loads successfully.
    pub fn switch_chat(&mut self, dir: SessionDir) -> Result<()> {
        let mut next = Self::default();
        next.restore_chat(dir)?;
        next.root = std::mem::take(&mut self.root);
        next.inline_images_supported = self.inline_images_supported;
        next.workdir = std::mem::take(&mut self.workdir);
        next.config = std::mem::take(&mut self.config);
        next.config_path = std::mem::take(&mut self.config_path);
        next.commands = std::mem::take(&mut self.commands);
        // Prompt history is global: it outlives the conversation, so `/new`
        // and `/resume` keep the prompts of every session and stay persistent.
        next.history = std::mem::take(&mut self.history);
        next.shell.set_cwd(self.shell.cwd().cloned());
        next.backspace_is_bs = self.backspace_is_bs;
        next.background = self.background;
        next.unfocused = self.unfocused;
        next.workspace = self.workspace.take();
        next.mention = std::mem::take(&mut self.mention);
        next.mention.reset_editor();
        if let Some(pane) = &mut next.workspace {
            pane.reset_session();
        }
        *self = next;
        Ok(())
    }

    pub fn restore_chat(&mut self, dir: SessionDir) -> Result<()> {
        self.load_transcript(dir, true, false)
    }

    /// Offline readers validate the same rows as resume, but never repair the source.
    pub(crate) fn snapshot(dir: SessionDir, recover: bool) -> Result<Self> {
        let mut chat = Self::default();
        chat.load_transcript(dir, false, recover)?;
        ensure!(!chat.messages.is_empty(), "No complete session messages");
        Ok(chat)
    }

    fn load_transcript(&mut self, dir: SessionDir, repair: bool, recover: bool) -> Result<()> {
        let path = dir.path().join("chat.jsonl");
        let meta_path = dir.path().join("metadata.json");
        let meta_raw = if meta_path.try_exists()? {
            ensure!(
                meta_path.symlink_metadata().is_ok_and(|m| m.is_file()),
                "Invalid session metadata"
            );
            Some(crate::storage::read_regular(&meta_path)?)
        } else {
            None
        };
        if path.try_exists()? || meta_raw.is_some() {
            ensure!(
                path.symlink_metadata().is_ok_and(|m| m.is_file()),
                "Missing session journal"
            );
            let meta = match &meta_raw {
                Some(raw) => match serde_json::from_slice::<Metadata>(raw) {
                    Ok(value) => Some(value),
                    // Without a usable commit offset only the initial snapshot is safe.
                    Err(_) if recover => None,
                    Err(error) => return Err(error).context("Damaged session metadata"),
                },
                None => None,
            };
            let committed = match &meta {
                Some(value) => value.bytes,
                None => path.metadata()?.len(),
            };
            let mut journal = crate::storage::recovery::Journal::open(&path, committed)?;
            let mut valid_end = 0;
            let header = journal
                .next_committed(&mut valid_end)?
                .context("Missing session header")?;
            let usage_line = journal
                .next_committed(&mut valid_end)?
                .context("Missing usage")?;
            let base: Summary = serde_json::from_str(&header)?;
            let base_count = base.messages;
            let indexed = meta.is_some();
            let (mut summary, saved_usage) = match meta {
                Some(value) => (value.summary, value.usage),
                None => (base, serde_json::from_str(&usage_line)?),
            };
            ensure!(
                same_directory(&summary.cwd, &std::env::current_dir()?),
                "Session belongs to another working directory"
            );
            let original_messages = summary.messages;
            summary.updated = 0;
            let mut messages = Vec::new();
            let mut attachments = BTreeMap::new();
            let mut activities = BTreeMap::new();
            let mut rows = Vec::<Row>::new();
            for _ in 0..base_count {
                let line = journal
                    .next_committed(&mut valid_end)?
                    .context("Incomplete session")?;
                rows.push(crate::storage::record::decode(dir.path(), line.as_bytes())?);
            }
            let base_end = valid_end;
            if indexed {
                while let Some(line) = journal.next_committed(&mut valid_end)? {
                    let (id, row): (usize, Row) =
                        crate::storage::record::decode(dir.path(), line.as_bytes())?;
                    ensure!(id <= rows.len(), "Invalid transcript index");
                    if id == rows.len() {
                        rows.push(row);
                    } else {
                        rows[id] = row;
                    }
                }
                if journal.is_short() {
                    // A torn tail can drop committed rows. Keep the rows that
                    // are present and commit their count with the repaired offset.
                    let recovered = rows.len().min(summary.messages);
                    summary.messages = recovered;
                }
                rows.truncate(summary.messages);
            }
            for Row((mark, mut text), items, group, _legacy_submission_time) in rows {
                ensure!(
                    clean(&text) == text && !mark.is_control(),
                    "Invalid session text"
                );
                if mark == '$'
                    && let Some(prefix) = text.strip_suffix("\nRunning…")
                {
                    text = format!("{prefix}\nInterrupted");
                }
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
                        if let Some(ops) = &mut action.edit_ops {
                            *ops = clean(ops).replace('\n', " ");
                        }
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
            let metadata = serde_json::to_vec(&(&summary, &saved_usage))?;
            let (usage, estimate, totals, cache_target) = match saved_usage {
                SavedUsage::Current(usage, estimate, totals, cache_target) => (
                    usage,
                    estimate,
                    totals,
                    cache_target.map(|target| target.sanitized()),
                ),
                SavedUsage::V2(usage, estimate, totals) => (usage, estimate, totals, None),
                SavedUsage::Legacy(usage, estimate) => (
                    usage,
                    estimate,
                    SessionUsage::from_request(usage, estimate),
                    None,
                ),
            };
            let bytes = if indexed { valid_end } else { base_end };
            if repair
                && let Some(raw) = &meta_raw
                && (bytes != committed || summary.messages != original_messages)
            {
                let original: serde_json::Value = serde_json::from_slice(raw)?;
                let mut updated = original.clone();
                updated["bytes"] = serde_json::json!(bytes);
                updated["messages"] = serde_json::json!(summary.messages);
                let reason = format!(
                    "journal ends at byte {bytes} before committed byte {committed}; recovered {} of {original_messages} messages",
                    summary.messages
                );
                crate::storage::recovery::repair_snapshot(
                    &meta_path,
                    &crate::storage::recovery::backup_path(dir.path(), "metadata.json"),
                    &original,
                    &updated,
                    &reason,
                )?;
            }
            self.journal = Transcript {
                bytes,
                unchanged: messages.len(),
                metadata,
            };
            self.manual_title = summary.manual_title.then_some(summary.title);
            self.forked = summary.forked;
            self.model_override = summary.session_model;
            self.memory_override = summary.session_memory;
            self.messages = messages;
            self.activities = activities;
            self.mcp_details.clear();
            self.restore_edit_diffs();
            self.message_attachments = attachments;
            self.usage = usage;
            self.estimate = estimate;
            self.totals = totals;
            // Older sessions only stored the latest request. After a target
            // switch that snapshot can still belong to the previous model.
            if cache_target.is_none() || totals.actual_input.is_some() {
                self.totals.last_input = totals.last_input.or(usage.input);
            }
            self.in_flight = SessionUsage::default();
            self.cache_target = cache_target;
            self.scroll = vec![Scroll::Bottom];
            self.retry = None;
            self.streaming = None;
            self.running_agents = 0;
        } else {
            self.memory_override = None;
        }
        self.directory = Some(dir);
        Ok(())
    }

    /// Write supporting files first. A copy becomes selectable only when the
    /// complete transcript has been durably published in the new directory.
    pub(crate) fn copy_snapshot(
        mut self,
        target: &mut SessionDir,
        summary: &Summary,
        fork: bool,
    ) -> Result<()> {
        let source = self.directory.take().context("Missing session source")?;
        let dst = target.writable_path()?.to_owned();
        for items in self.message_attachments.values_mut() {
            *items = copy_attachments_into(target, items)?;
        }
        copy_supporting_files(source.path(), &dst, None)?;
        if fork {
            self.forked = true;
            self.manual_title = self.manual_title.as_deref().map(with_fork_suffix);
        }
        self.status = summary.model.clone();
        self.directory = Some(target.clone());
        self.journal = Transcript::default();
        ensure!(
            self.session_opening().is_some(),
            "No recoverable conversation"
        );
        self.save_transcript(summary.agents)
    }

    /// Persist a new sibling session copied up to `target` without modifying
    /// the current session on disk or in memory.
    pub fn prepare_fork(&mut self, target: ForkTarget) -> Result<ForkedSession> {
        self.save_chat()?;
        let source_dir = self
            .directory
            .as_ref()
            .context("Session storage unavailable")?
            .clone();
        let prompts: Vec<(usize, String)> = self
            .messages
            .iter()
            .enumerate()
            .filter_map(|(msg_idx, (mark, text))| {
                if *mark != '›' {
                    return None;
                }
                let attachments = self
                    .message_attachments
                    .get(&msg_idx)
                    .map(Vec::as_slice)
                    .unwrap_or_default();
                Some((msg_idx, build_prompt(text, attachments).text))
            })
            .collect();
        ensure!(!prompts.is_empty(), "No prompts in this session to fork.");
        let expanded_prompts: Vec<String> = prompts.iter().map(|(_, text)| text.clone()).collect();
        let (is_latest, prompt_index, cut_msg_idx, notice, composer_source) = match target {
            ForkTarget::Latest => (
                true,
                prompts.len(),
                self.messages.len(),
                "Forked session from latest".to_owned(),
                None,
            ),
            ForkTarget::BeforePrompt {
                prompt_index,
                message_index,
            } => {
                let (actual_msg_idx, _) = prompts
                    .get(prompt_index)
                    .context("Selected prompt no longer exists")?;
                ensure!(
                    *actual_msg_idx == message_index,
                    "Selected prompt index no longer matches this session"
                );
                let cut = if prompt_index == 0 { 0 } else { message_index };
                (
                    false,
                    prompt_index,
                    cut,
                    format!("Forked session before prompt #{}", prompt_index + 1),
                    Some(message_index),
                )
            }
        };
        let mut target_dir = source_dir.sibling();
        let model_override = self
            .model_override
            .clone()
            .or_else(|| self.active_model_id());
        let memory_override = self.memory_override;
        let build = (|| -> Result<ForkedSession> {
            let (composer_draft, composer_attachments) = match composer_source {
                None => (String::new(), Vec::new()),
                Some(message_index) => {
                    let draft = self.messages[message_index].1.clone();
                    let raw_attachments = self
                        .message_attachments
                        .get(&message_index)
                        .map(Vec::as_slice)
                        .unwrap_or_default();
                    let attachments = copy_attachments_into(&mut target_dir, raw_attachments)?;
                    (draft, attachments)
                }
            };
            if cut_msg_idx > 0 {
                let dst_root = target_dir.writable_path()?.to_owned();
                let mut kept_messages = self.messages[..cut_msg_idx].to_vec();
                kept_messages.push(('·', notice.clone()));
                let mut kept_attachments = BTreeMap::new();
                for (&msg_idx, items) in self.message_attachments.range(..cut_msg_idx) {
                    kept_attachments
                        .insert(msg_idx, copy_attachments_into(&mut target_dir, items)?);
                }
                let kept_activities: BTreeMap<usize, Activity> = self
                    .activities
                    .range(..cut_msg_idx)
                    .map(|(&msg_idx, group)| (msg_idx, group.clone()))
                    .collect();
                let manual_title = self.manual_title.as_deref().map(with_fork_suffix);
                let mut snapshot = Chat {
                    directory: Some(target_dir.clone()),
                    messages: kept_messages,
                    message_attachments: kept_attachments,
                    activities: kept_activities,
                    manual_title,
                    forked: true,
                    status: self.status.clone(),
                    model_override: model_override.clone(),
                    memory_override,
                    cache_target: self.cache_target.clone(),
                    usage: if is_latest {
                        self.usage
                    } else {
                        Usage::default()
                    },
                    estimate: if is_latest {
                        self.estimate
                    } else {
                        Estimate::default()
                    },
                    totals: if is_latest {
                        self.totals
                    } else {
                        SessionUsage::default()
                    },
                    team: is_latest.then(|| self.team.clone()).flatten(),
                    ..Default::default()
                };
                snapshot.save_chat()?;
                copy_supporting_files(
                    source_dir.path(),
                    &dst_root,
                    if is_latest {
                        None
                    } else {
                        Some((&expanded_prompts, prompt_index))
                    },
                )?;
            }
            Ok(ForkedSession {
                dir: target_dir.clone(),
                empty_history: cut_msg_idx == 0,
                model_override,
                memory_override,
                notice,
                draft: composer_draft,
                attachments: composer_attachments,
            })
        })();
        if build.is_err() {
            target_dir.discard_created();
        }
        build
    }

    /// Switch the UI into a prepared forked session and populate the composer
    /// with the chosen prompt when forking before a prompt.
    pub fn apply_fork(&mut self, forked: ForkedSession) -> Result<()> {
        self.switch_chat(forked.dir)?;
        self.forked = true;
        if forked.empty_history {
            self.memory_override = forked.memory_override;
            self.messages.push(('·', forked.notice));
            self.scroll.push(Scroll::Bottom);
        }
        if !forked.draft.is_empty() || !forked.attachments.is_empty() {
            self.draft = forked.draft;
            self.cursor = self.draft.len();
            self.attachments = forked.attachments;
            self.menu.dismissed = true;
            self.composer.manual = false;
            self.composer.preferred_column = None;
            self.undo = History::default();
            self.redo = History::default();
            self.typing = false;
            self.browse = None;
        }
        Ok(())
    }
}

fn normalized_prefix(text: &str, max_chars: usize) -> String {
    text.split_whitespace()
        .flat_map(|word| std::iter::once(' ').chain(word.chars()))
        .skip(1)
        .take(max_chars)
        .collect()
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
    fn rolled_back_checkpoints_restore_the_previous_context_on_resume() {
        use crate::llm::Progress;

        let root = tempfile::tempdir().unwrap();
        let mut chat = new_chat(root.path());
        chat.input(b"first task\r");
        chat.totals.last_input = Some(60_000);
        chat.totals.last_input_estimated = true;
        for after in [5_000, 3_000] {
            chat.commit_usage(
                Usage {
                    input: Some(70_000),
                    ..Default::default()
                },
                Estimate::default(),
            );
            chat.progress(Progress::Compacted {
                before: 70_000,
                after,
                post_turn: false,
                manual: false,
            });
            chat.save_chat().unwrap();
        }
        chat.progress(Progress::CompactionRolledBack);
        chat.finish(Err(anyhow::anyhow!("Request failed")));
        chat.save_chat().unwrap();
        let path = chat.directory.as_ref().unwrap().path().to_owned();
        drop(chat);
        let mut loaded = Chat::default();
        loaded
            .restore_chat(SessionDir::resume(path).unwrap())
            .unwrap();
        assert_eq!(loaded.totals.last_input, Some(60_000));
        assert!(loaded.totals.last_input_estimated);
        assert_eq!(loaded.totals.input, Some(140_000));
        assert_eq!(
            loaded
                .messages
                .iter()
                .filter(|(_, text)| text == "Context compaction rolled back")
                .count(),
            2
        );
        assert!(
            !loaded
                .messages
                .iter()
                .any(|(_, text)| text.contains("compacted automatically"))
        );
    }

    #[test]
    fn checkpoint_estimate_survives_partial_usage_and_resume() {
        let root = tempfile::tempdir().unwrap();
        for post_turn in [false, true] {
            let mut chat = new_chat(root.path());
            chat.input(b"first task\r");
            if post_turn {
                chat.progress(crate::llm::Progress::AnswerReady {
                    text: "done".into(),
                    usage: Usage {
                        input: Some(70_000),
                        output: Some(10),
                        ..Default::default()
                    },
                    estimate: Estimate::default(),
                });
            }
            chat.progress(crate::llm::Progress::Compacted {
                before: 70_000,
                after: 4_000,
                post_turn,
                manual: false,
            });
            let output_only = Usage {
                output: Some(10),
                ..Default::default()
            };
            if !post_turn {
                chat.update_usage(output_only, Estimate::default());
                assert!(chat.displayed_totals().last_input_estimated);
                assert_eq!(chat.displayed_totals().last_input, Some(4_000));
            }
            chat.finish(Ok(Reply {
                usage: Usage {
                    input: post_turn.then_some(70_000),
                    ..output_only
                },
                estimate: Estimate::default(),
                text: "done".into(),
                effort: None,
            }));
            chat.save_chat().unwrap();
            let path = chat.directory.as_ref().unwrap().path().to_owned();
            drop(chat);
            let mut loaded = Chat::default();
            loaded
                .restore_chat(SessionDir::resume(path).unwrap())
                .unwrap();
            loaded.update_usage(Usage::default(), Estimate::default());
            assert!(loaded.displayed_totals().last_input_estimated);
            loaded.commit_usage(output_only, Estimate::default());
            assert_eq!(loaded.totals.last_input, Some(4_000));
            assert!(loaded.totals.last_input_estimated);
            loaded.commit_usage(
                Usage {
                    input: Some(4_500),
                    ..output_only
                },
                Estimate::default(),
            );
            assert_eq!(loaded.totals.last_input, Some(4_500));
            assert!(!loaded.totals.last_input_estimated);
        }
    }

    #[test]
    fn transcript_accepts_rows_with_legacy_submission_times() {
        let root = tempfile::tempdir().unwrap();
        let mut chat = new_chat(root.path());
        chat.input(b"first prompt\r");
        chat.save_chat().unwrap();
        let path = chat.directory.as_ref().unwrap().path().to_owned();
        let transcript = path.join("chat.jsonl");
        let recent = std::fs::read_to_string(&transcript).unwrap();
        drop(chat);

        let mut lines: Vec<_> = recent.lines().map(str::to_owned).collect();
        let mut row: serde_json::Value = serde_json::from_str(&lines[2]).unwrap();
        let fields = row.as_array_mut().unwrap();
        assert_eq!(fields.len(), 3);
        fields.push(1_800_000_000.into());
        lines[2] = row.to_string();
        std::fs::write(&transcript, lines.join("\n") + "\n").unwrap();

        let mut resumed = Chat::default();
        resumed
            .restore_chat(SessionDir::resume(path.clone()).unwrap())
            .unwrap();
        assert_eq!(resumed.copy_text(0), "first prompt");
        resumed.input(b"second prompt\r");
        resumed.save_chat().unwrap();
        drop(resumed);

        let mut resumed = Chat::default();
        resumed
            .restore_chat(SessionDir::resume(path).unwrap())
            .unwrap();
        assert_eq!(resumed.copy_text(0), "first prompt");
        assert_eq!(resumed.copy_text(1), "second prompt");
    }

    #[test]
    fn switching_sessions_keeps_the_shared_prompt_history() {
        let root = tempfile::tempdir().unwrap();
        let history = root.path().join("prompt-history.json");
        let mut chat = new_chat(root.path());
        chat.history = crate::chat::history::PromptHistory::load(&history);
        chat.composer.width = 40;
        chat.input(b"first prompt\r");
        chat.save_chat().unwrap();

        // `/resume` swaps the conversation, never the prompt history.
        let mut other = new_chat(root.path());
        other.input(b"other prompt\r");
        other.save_chat().unwrap();
        let resumed = other.directory.as_ref().unwrap().path().to_owned();
        drop(other);
        chat.switch_chat(SessionDir::resume(resumed).unwrap())
            .unwrap();
        chat.input(b"\x1b[A");
        assert_eq!(chat.draft, "first prompt");
        chat.input(b"\r");

        // `/new` starts a fresh conversation, not a fresh history, and the
        // prompts keep going to the shared file.
        chat.switch_chat(SessionDir::pending(
            root.path(),
            chrono::Local::now().date_naive(),
        ))
        .unwrap();
        chat.input(b"\x1b[A");
        assert_eq!(chat.draft, "first prompt");
        chat.input(b"\x03third prompt\r");
        let reopened = crate::chat::history::PromptHistory::load(&history);
        assert_eq!(
            reopened.entries(),
            ["third prompt".to_owned(), "first prompt".to_owned()]
        );
    }

    #[test]
    fn transcript_appends_updates_and_recovers_only_committed_rows() {
        use std::os::unix::fs::MetadataExt;
        let root = tempfile::tempdir().unwrap();
        let mut chat = new_chat(root.path());
        chat.input(b"first prompt\r");
        chat.save_chat().unwrap();
        let dir = chat.directory.as_ref().unwrap().path().to_owned();
        let path = dir.join("chat.jsonl");
        let first = std::fs::read(&path).unwrap();
        let inode = path.metadata().unwrap().ino();
        chat.append_delta("partial");
        chat.save_chat().unwrap();
        chat.append_delta(" answer");
        chat.save_chat().unwrap();
        let meta = dir.join("metadata.json");
        let snapshot = meta.metadata().unwrap().ino();
        chat.save_chat().unwrap();
        assert_eq!(meta.metadata().unwrap().ino(), snapshot);
        assert_eq!(path.metadata().unwrap().ino(), inode);
        let committed = std::fs::read(&path).unwrap();
        assert!(committed.starts_with(&first));
        drop(chat);
        std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap()
            .write_all(b"[2,")
            .unwrap();
        let mut chat = Chat::default();
        chat.restore_chat(SessionDir::resume(dir.clone()).unwrap())
            .unwrap();
        assert_eq!(chat.messages[1].1, "partial answer");
        chat.messages.push(('›', "next".into()));
        chat.save_chat().unwrap();
        assert!(std::fs::read(&path).unwrap().starts_with(&committed));
        drop(chat);
        let mut chat = Chat::default();
        chat.restore_chat(SessionDir::resume(dir).unwrap()).unwrap();
        assert_eq!(chat.messages[2].1, "next");
    }

    #[test]
    fn torn_chat_journal_recovers_complete_rows_and_repairs_metadata_once() {
        use serde_json::json;
        use std::os::unix::fs::MetadataExt;
        let root = tempfile::tempdir().unwrap();
        let mut chat = new_chat(root.path());
        chat.input(b"first prompt\r");
        chat.save_chat().unwrap();
        chat.messages.push(('●', "first answer".into()));
        chat.save_chat().unwrap();
        chat.messages.push(('●', "second answer".into()));
        chat.save_chat().unwrap();
        let dir = chat.directory.as_ref().unwrap().path().to_owned();
        drop(chat);
        let journal = dir.join("chat.jsonl");
        let meta = dir.join("metadata.json");
        let backup = dir.join("metadata.recovery.json");
        let full = std::fs::read(&journal).unwrap();
        let mut meta_json: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&meta).unwrap()).unwrap();
        meta_json["unknown_future"] = json!({"keep": true});
        std::fs::write(&meta, serde_json::to_vec(&meta_json).unwrap()).unwrap();
        let committed = meta_json["bytes"].as_u64().unwrap();
        assert_eq!(meta_json["messages"], json!(3));
        let keep = full[..full.len() - 1]
            .iter()
            .rposition(|&b| b == b'\n')
            .unwrap()
            + 1;
        assert!(keep < committed as usize);
        std::fs::write(&journal, &full[..keep]).unwrap();
        let journal_inode = journal.metadata().unwrap().ino();

        let mut chat = Chat::default();
        chat.restore_chat(SessionDir::resume(dir.clone()).unwrap())
            .unwrap();
        assert_eq!(
            chat.messages,
            [
                ('›', "first prompt".to_owned()),
                ('●', "first answer".to_owned())
            ]
        );
        assert_eq!(std::fs::read(&journal).unwrap(), full[..keep]);
        assert_eq!(journal.metadata().unwrap().ino(), journal_inode);
        let repaired: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&meta).unwrap()).unwrap();
        assert_eq!(repaired["bytes"], json!(keep as u64));
        assert_eq!(repaired["messages"], json!(2));
        assert_eq!(repaired["unknown_future"], json!({"keep": true}));
        let record: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&backup).unwrap()).unwrap();
        assert_eq!(record["snapshot"], json!("metadata.json"));
        assert_eq!(record["original"]["messages"], json!(3));
        assert_eq!(record["original"]["bytes"], json!(committed));
        assert_eq!(record["original"]["unknown_future"], json!({"keep": true}));
        drop(chat);

        let meta_inode = meta.metadata().unwrap().ino();
        let backup_inode = backup.metadata().unwrap().ino();
        let mut chat = Chat::default();
        chat.restore_chat(SessionDir::resume(dir.clone()).unwrap())
            .unwrap();
        assert_eq!(meta.metadata().unwrap().ino(), meta_inode);
        assert_eq!(backup.metadata().unwrap().ino(), backup_inode);
        assert_eq!(chat.messages.len(), 2);

        chat.messages.push(('●', "after recovery".into()));
        chat.save_chat().unwrap();
        drop(chat);
        let mut chat = Chat::default();
        chat.restore_chat(SessionDir::resume(dir.clone()).unwrap())
            .unwrap();
        assert_eq!(chat.messages.len(), 3);
        assert_eq!(chat.messages[2].1, "after recovery");
        let repaired: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&meta).unwrap()).unwrap();
        assert_eq!(repaired["messages"], json!(3));
        assert_eq!(
            repaired["bytes"].as_u64().unwrap(),
            std::fs::metadata(&journal).unwrap().len()
        );
    }

    #[test]
    fn torn_chat_journal_drops_a_partial_line_without_rewriting_it_on_open() {
        use serde_json::json;
        use std::os::unix::fs::MetadataExt;
        let root = tempfile::tempdir().unwrap();
        let mut chat = new_chat(root.path());
        chat.input(b"first prompt\r");
        chat.save_chat().unwrap();
        chat.messages.push(('●', "first answer".into()));
        chat.save_chat().unwrap();
        let dir = chat.directory.as_ref().unwrap().path().to_owned();
        drop(chat);
        let journal = dir.join("chat.jsonl");
        let meta = dir.join("metadata.json");
        let backup = dir.join("metadata.recovery.json");
        let full = std::fs::read(&journal).unwrap();
        let cut = full.len() - 3;
        let valid_end = full[..cut]
            .iter()
            .rposition(|&b| b == b'\n')
            .map_or(0, |i| i + 1);
        assert!(valid_end < cut);
        std::fs::write(&journal, &full[..cut]).unwrap();
        let truncated = std::fs::read(&journal).unwrap();

        let mut chat = Chat::default();
        chat.restore_chat(SessionDir::resume(dir.clone()).unwrap())
            .unwrap();
        assert_eq!(chat.messages, [('›', "first prompt".to_owned())]);
        assert_eq!(std::fs::read(&journal).unwrap(), truncated);
        let repaired: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&meta).unwrap()).unwrap();
        assert_eq!(repaired["bytes"], json!(valid_end as u64));
        assert_eq!(repaired["messages"], json!(1));
        assert!(backup.is_file());
        drop(chat);

        let meta_inode = meta.metadata().unwrap().ino();
        let mut chat = Chat::default();
        chat.restore_chat(SessionDir::resume(dir.clone()).unwrap())
            .unwrap();
        assert_eq!(meta.metadata().unwrap().ino(), meta_inode);
        assert_eq!(chat.messages.len(), 1);

        chat.messages.push(('●', "fresh answer".into()));
        chat.save_chat().unwrap();
        drop(chat);
        let mut chat = Chat::default();
        chat.restore_chat(SessionDir::resume(dir.clone()).unwrap())
            .unwrap();
        assert_eq!(
            chat.messages,
            [
                ('›', "first prompt".to_owned()),
                ('●', "fresh answer".to_owned())
            ]
        );
        let appended = std::fs::read(&journal).unwrap();
        assert!(appended.starts_with(&truncated[..valid_end]));
        let repaired: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&meta).unwrap()).unwrap();
        assert_eq!(repaired["bytes"].as_u64().unwrap(), appended.len() as u64);
    }

    fn saved_two_message_chat(root: &Path) -> (PathBuf, Vec<u8>) {
        let mut chat = new_chat(root);
        chat.input(b"first prompt\r");
        chat.save_chat().unwrap();
        chat.messages.push(('●', "first answer".into()));
        chat.save_chat().unwrap();
        let dir = chat.directory.as_ref().unwrap().path().to_owned();
        let full = std::fs::read(dir.join("chat.jsonl")).unwrap();
        (dir, full)
    }

    fn assert_damaged_chat_fails_closed(dir: &Path) {
        let journal = dir.join("chat.jsonl");
        let meta = dir.join("metadata.json");
        let backup = dir.join("metadata.recovery.json");
        let journal_before = std::fs::read(&journal).ok();
        let meta_before = std::fs::read(&meta).ok();
        let mut chat = Chat::default();
        assert!(
            chat.restore_chat(SessionDir::resume(dir.to_owned()).unwrap())
                .is_err()
        );
        assert_eq!(std::fs::read(&journal).ok(), journal_before);
        assert_eq!(std::fs::read(&meta).ok(), meta_before);
        assert!(!backup.exists());
    }

    #[test]
    fn damaged_chat_journals_fail_closed_without_writing() {
        use serde_json::json;
        let root = tempfile::tempdir().unwrap();

        // Malformed complete JSON line with its newline still in place.
        let (dir, full) = saved_two_message_chat(root.path());
        let keep = full[..full.len() - 1]
            .iter()
            .rposition(|&b| b == b'\n')
            .unwrap()
            + 1;
        let mut damaged = full[..keep].to_vec();
        damaged.extend_from_slice(b"not-json\n");
        std::fs::write(dir.join("chat.jsonl"), &damaged).unwrap();
        assert_damaged_chat_fails_closed(&dir);

        // Transcript index gaps are rejected.
        let (dir, full) = saved_two_message_chat(root.path());
        let mut damaged = full.clone();
        damaged
            .extend_from_slice(format!("{}\n", json!([5, [["●", "gap"], null, null]])).as_bytes());
        std::fs::write(dir.join("chat.jsonl"), &damaged).unwrap();
        let mut meta: serde_json::Value =
            serde_json::from_slice(&std::fs::read(dir.join("metadata.json")).unwrap()).unwrap();
        meta["bytes"] = json!(damaged.len());
        std::fs::write(
            dir.join("metadata.json"),
            serde_json::to_vec(&meta).unwrap(),
        )
        .unwrap();
        assert_damaged_chat_fails_closed(&dir);

        // A shared record with a missing blob is rejected.
        let (dir, full) = saved_two_message_chat(root.path());
        let mut damaged = full.clone();
        damaged.extend_from_slice(
            format!(
                "{}\n",
                json!({"shared_v1": [0, [format!("~text:{}", "0".repeat(64))]]})
            )
            .as_bytes(),
        );
        std::fs::write(dir.join("chat.jsonl"), &damaged).unwrap();
        let mut meta: serde_json::Value =
            serde_json::from_slice(&std::fs::read(dir.join("metadata.json")).unwrap()).unwrap();
        meta["bytes"] = json!(damaged.len());
        std::fs::write(
            dir.join("metadata.json"),
            serde_json::to_vec(&meta).unwrap(),
        )
        .unwrap();
        assert_damaged_chat_fails_closed(&dir);

        // A torn journal that lost initial base rows is not repaired.
        let (dir, full) = saved_two_message_chat(root.path());
        let after_header = full.iter().position(|&b| b == b'\n').unwrap() + 1;
        let after_usage = full[after_header..]
            .iter()
            .position(|&b| b == b'\n')
            .unwrap()
            + after_header
            + 1;
        std::fs::write(dir.join("chat.jsonl"), &full[..after_usage]).unwrap();
        assert_damaged_chat_fails_closed(&dir);

        // Metadata without its transcript cannot open a trustworthy base.
        let (dir, _) = saved_two_message_chat(root.path());
        std::fs::remove_file(dir.join("chat.jsonl")).unwrap();
        assert_damaged_chat_fails_closed(&dir);

        // Corrupt metadata fails closed instead of being rebuilt.
        let (dir, _) = saved_two_message_chat(root.path());
        std::fs::write(dir.join("metadata.json"), b"{broken").unwrap();
        assert_damaged_chat_fails_closed(&dir);
    }

    #[test]
    fn chat_save_publishes_committed_state_before_directory_sync() {
        use serde_json::json;
        let root = tempfile::tempdir().unwrap();
        let mut chat = new_chat(root.path());
        chat.input(b"first\r");
        chat.save_chat().unwrap();
        let dir = chat.directory.as_ref().unwrap().path().to_owned();
        chat.messages.push(('●', "answer one".into()));
        // Fault 3 is the directory sync after the metadata snapshot rename.
        crate::storage::faults::reset(3);
        let result = chat.save_chat();
        crate::storage::faults::reset(0);
        assert!(result.is_err());
        let published = std::fs::read(dir.join("chat.jsonl")).unwrap();
        assert_eq!(chat.journal.bytes, published.len() as u64);
        let meta: serde_json::Value =
            serde_json::from_slice(&std::fs::read(dir.join("metadata.json")).unwrap()).unwrap();
        assert_eq!(meta["bytes"], json!(published.len() as u64));

        chat.messages.push(('●', "answer two".into()));
        chat.save_chat().unwrap();
        let appended = std::fs::read(dir.join("chat.jsonl")).unwrap();
        assert!(appended.starts_with(&published) && appended.len() > published.len());
        drop(chat);
        let mut loaded = Chat::default();
        loaded
            .restore_chat(SessionDir::resume(dir).unwrap())
            .unwrap();
        assert_eq!(loaded.messages.len(), 3);
        assert_eq!(loaded.messages[1].1, "answer one");
        assert_eq!(loaded.messages[2].1, "answer two");
    }

    #[test]
    fn clean_chat_open_and_noop_save_do_no_writes() {
        let root = tempfile::tempdir().unwrap();
        let mut chat = new_chat(root.path());
        chat.input(b"first prompt\r");
        chat.save_chat().unwrap();
        chat.messages.push(('●', "first answer".into()));
        chat.save_chat().unwrap();
        let dir = chat.directory.as_ref().unwrap().path().to_owned();
        crate::storage::faults::reset(0);
        chat.save_chat().unwrap();
        assert_eq!(crate::storage::faults::syncs(), 0);
        drop(chat);

        crate::storage::faults::reset(0);
        let mut loaded = Chat::default();
        loaded
            .restore_chat(SessionDir::resume(dir.clone()).unwrap())
            .unwrap();
        assert_eq!(crate::storage::faults::syncs(), 0);
        assert!(!dir.join("metadata.recovery.json").exists());
        assert_eq!(loaded.messages.len(), 2);
    }

    #[test]
    fn transcript_write_volume_grows_linearly() {
        let root = tempfile::tempdir().unwrap();
        let mut chat = new_chat(root.path());
        let dir = chat.directory.as_ref().unwrap().path().to_owned();
        let mut metadata_bytes = 0;
        let mut rewrite_bytes = 0;
        for i in 0..100 {
            chat.messages
                .push(('›', format!("message {i} {}", "x".repeat(10_000))));
            chat.save_chat().unwrap();
            if i > 0 {
                metadata_bytes += dir.join("metadata.json").metadata().unwrap().len();
            }
            rewrite_bytes += chat
                .messages
                .iter()
                .map(|(_, text)| text.len() as u64)
                .sum::<u64>();
        }
        let written = metadata_bytes + dir.join("chat.jsonl").metadata().unwrap().len();
        eprintln!("Journal and metadata bytes {written}, repeated message bytes {rewrite_bytes}");
        assert!(written < 1_200_000);
        assert!(written * 40 < rewrite_bytes);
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
    fn workspace_title_looks_at_a_bounded_utf8_prompt_prefix() {
        let mut chat = Chat::default();
        chat.messages.push((
            '›',
            format!("{}\nPlease update the migration", "\u{2003}".repeat(600)),
        ));
        chat.messages.push(('›', "Please review the schema".into()));
        assert_eq!(chat.workspace_title(), "review the schema");
        assert_eq!(chat.session_title(""), "update the migration");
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
    fn manual_name_survives_resume_and_stays_with_its_session() {
        let root = tempfile::tempdir().unwrap();
        let mut chat = new_chat(root.path());
        chat.input(b"/name First draft\r");
        chat.save_chat().unwrap();
        assert!(!chat.directory.as_ref().unwrap().path().exists());
        chat.input(b"Investigate payment retries\r");
        chat.save_chat().unwrap();
        let dir = chat.directory.as_ref().unwrap();
        assert_eq!(dir.list().unwrap()[0].title, "First draft");
        let path = dir.path().to_owned();

        chat.input("/name  Rencana 界  \r".as_bytes());
        chat.save_chat().unwrap();
        drop(chat);
        let mut chat = new_chat(root.path());
        chat.switch_chat(SessionDir::resume(path).unwrap()).unwrap();
        chat.input(b"Another prompt\r");
        chat.save_chat().unwrap();
        for query in ["Rencana", "payment"] {
            chat.input(format!("/resume {query}\r").as_bytes());
            let selected = chat.picker.as_ref().unwrap().entry(0).unwrap();
            assert_eq!(selected.title, "Rencana 界");
            chat.input(b"\x1b[27u");
        }
        chat.switch_chat(SessionDir::pending(
            root.path(),
            chrono::Local::now().date_naive(),
        ))
        .unwrap();
        chat.input(b"Review accounting\r");
        assert_eq!(chat.session_title(""), "Review accounting");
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
    fn migrated_sessions_resume_with_their_image_attachments() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("sessions");
        let mut chat = new_chat(&root);
        let path = chat
            .directory
            .as_ref()
            .unwrap()
            .writable_path()
            .unwrap()
            .to_owned();
        let image = path.join("image-1.png");
        std::fs::write(&image, b"fixture").unwrap();
        chat.input(b"see ");
        chat.attach_image(1, image.clone());
        chat.input(b"\r");
        chat.messages.push(('●', "answer".into()));
        chat.save_chat().unwrap();
        // A second save commits the indexed snapshot with its byte offset.
        chat.messages.push(('●', "more".into()));
        chat.save_chat().unwrap();
        drop(chat);

        // Demote the session to the older flat date layout, then migrate it.
        let date = path.parent().unwrap().file_name().unwrap().to_owned();
        let flat = root.join(&date).join(path.file_name().unwrap());
        std::fs::create_dir_all(flat.parent().unwrap()).unwrap();
        std::fs::rename(&path, &flat).unwrap();
        crate::storage::migrate::run(&root);
        assert!(!flat.exists());
        assert!(!root.join(&date).exists());

        let mut other = new_chat(&root);
        let selected = other.directory.as_ref().unwrap().select("").unwrap();
        assert_eq!(selected.path(), path);
        other.restore_chat(selected).unwrap();
        assert_eq!(other.messages[2].1, "more");
        assert_eq!(other.images(Some(0)).next().unwrap().1, image);
        assert_eq!(
            std::fs::read_to_string(root.join(crate::storage::migrate::LAYOUT))
                .unwrap()
                .trim(),
            crate::storage::migrate::LAYOUT_VERSION
        );
    }

    #[test]
    fn fresh_session_resets_conversation_and_preserves_the_saved_chat() {
        let root = tempfile::tempdir().unwrap();
        let mut chat = new_chat(root.path());
        chat.workdir = "workspace".into();
        chat.backspace_is_bs = true;
        chat.input(b"old prompt\r");
        chat.commit_usage(
            Usage {
                input: Some(100),
                output: Some(20),
                total: Some(120),
                cached: None,
            },
            Default::default(),
        );
        chat.save_chat().unwrap();
        chat.waiting = true;
        chat.append_delta("partial");
        chat.update_usage(
            Usage {
                input: Some(500),
                output: Some(50),
                total: Some(550),
                cached: None,
            },
            Default::default(),
        );
        chat.input(b"/clear\r");
        chat.save_chat().unwrap();
        let next = SessionDir::pending(root.path(), chrono::Local::now().date_naive());
        chat.switch_chat(next).unwrap();
        assert!(chat.messages.is_empty() && chat.draft.is_empty());
        assert!(
            !chat.waiting
                && chat.streaming.is_none()
                && chat.usage.total.is_none()
                && chat.totals == SessionUsage::default()
                && chat.displayed_totals() == SessionUsage::default()
        );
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
        // Transient in-flight usage from the interrupted turn is not persisted into totals.
        assert_eq!(
            chat.totals,
            SessionUsage {
                input: Some(100),
                output: Some(20),
                input_estimated: false,
                output_estimated: false,
                cached: None,
                actual_input: Some(100),
                cache_requests: 1,
                cache_hits: 0,
                last_input: Some(100),
                last_input_estimated: false,
            }
        );
        assert_eq!(chat.displayed_totals(), chat.totals);
    }

    #[test]
    fn resume_marks_the_active_session_independently_of_selection() {
        let root = tempfile::tempdir().unwrap();
        let mut chat = new_chat(root.path());
        chat.input(b"Alpha project\r");
        chat.save_chat().unwrap();
        let mut other = new_chat(root.path());
        other.input(b"Beta project\r");
        other.save_chat().unwrap();

        let mut renderer = Renderer::default();
        chat.input(b"/resume\r");
        let first = chat.picker.as_ref().unwrap().entry(0).unwrap();
        if first.title != "Alpha project" {
            chat.input(b"\x1b[B");
        }
        let frame = renderer.render(&mut chat, (60, 14));
        assert!(frame.contains("› [Active] Alpha project"));
        assert!(frame.contains("Current · "));
        chat.input(if chat.picker.as_ref().unwrap().selected == 0 {
            b"\x1b[B"
        } else {
            b"\x1b[A"
        });
        let frame = renderer.render(&mut chat, (60, 14));
        assert!(frame.contains("  [Active] Alpha project"));
        assert_eq!(frame.matches("[Active]").count(), 1);
        assert!(frame.contains("› Beta project"));
        assert!(frame.contains("Selected · "));
        let frame = renderer.render(&mut chat, (22, 8));
        assert!(frame.contains("  ✓ Alpha project") && frame.contains("› Beta project"));
        chat.input(b"Beta");
        let frame = renderer.render(&mut chat, (60, 14));
        assert!(frame.contains("› Beta project") && !frame.contains("[Active]"));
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
            frame.contains("› ✓ fix login")
                && frame.contains("forms on")
                && frame.contains("mobile devices")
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
        assert!(
            renderer
                .render(&mut chat, (16, 6))
                .contains("› ✓ fix login")
        );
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

    #[test]
    fn resume_does_not_restore_context_from_the_previous_model() {
        let root = tempfile::tempdir().unwrap();
        let mut chat = new_chat(root.path());
        let target = |model| {
            CacheTarget::new(
                "test",
                model,
                crate::llm::Api::Responses,
                "https://example.com/v1",
            )
        };
        chat.sync_cache_target(Some(target("first")));
        chat.input(b"hello\r");
        chat.commit_usage(
            Usage {
                input: Some(550),
                ..Default::default()
            },
            Estimate::default(),
        );
        assert!(chat.sync_cache_target(Some(target("second"))));
        chat.save_chat().unwrap();
        let path = chat.directory.as_ref().unwrap().path().to_owned();
        drop(chat);
        let mut loaded = Chat::default();
        loaded
            .restore_chat(SessionDir::resume(path).unwrap())
            .unwrap();
        assert_eq!(loaded.totals.input, Some(550));
        assert_eq!(loaded.totals.last_input, None);
        assert_eq!(loaded.totals.hit_rate(), None);
    }

    #[test]
    fn resume_handles_current_and_legacy_usage_records() {
        let root = tempfile::tempdir().unwrap();

        // Current 4-tuple format preserves totals, cache counters, flags, and sanitized target.
        let mut chat = new_chat(root.path());
        chat.sync_cache_target(Some(CacheTarget {
            provider_key: "acme".into(),
            model_id: "m1".into(),
            api: crate::llm::Api::Responses,
            base_url: "https://alice:topsecret@api.example.com/v1/?api_key=leak#frag".into(),
        }));
        chat.input(b"hello\r");
        chat.commit_usage(
            Usage {
                input: Some(500),
                output: Some(100),
                total: Some(600),
                cached: Some(50),
            },
            Default::default(),
        );
        chat.commit_usage(
            Usage {
                input: Some(700),
                output: None,
                total: None,
                cached: None,
            },
            Estimate {
                input: None,
                output: Some(40),
                elapsed: std::time::Duration::from_secs(1),
            },
        );
        chat.save_chat().unwrap();
        let dir_path = chat.directory.as_ref().unwrap().path().to_owned();
        let raw_saved = std::fs::read_to_string(dir_path.join("chat.jsonl")).unwrap();
        assert!(!raw_saved.contains("alice"), "{raw_saved}");
        assert!(!raw_saved.contains("topsecret"), "{raw_saved}");
        assert!(!raw_saved.contains("api_key"), "{raw_saved}");
        assert!(!raw_saved.contains("leak"), "{raw_saved}");
        assert!(!raw_saved.contains("#frag"), "{raw_saved}");
        assert!(
            raw_saved.contains("https://api.example.com/v1"),
            "{raw_saved}"
        );
        drop(chat);

        let expected_target = CacheTarget::new(
            "acme",
            "m1",
            crate::llm::Api::Responses,
            "https://api.example.com/v1",
        );
        let mut loaded = Chat::default();
        loaded
            .restore_chat(SessionDir::resume(dir_path.clone()).unwrap())
            .unwrap();
        assert_eq!(
            loaded.totals,
            SessionUsage {
                input: Some(1_200),
                output: Some(140),
                input_estimated: false,
                output_estimated: true,
                cached: Some(50),
                actual_input: Some(1_200),
                cache_requests: 2,
                cache_hits: 1,
                last_input: Some(700),
                last_input_estimated: false,
            }
        );
        assert_eq!(loaded.cache_target(), Some(&expected_target));
        assert_eq!(loaded.usage.input, Some(700));
        assert_eq!(loaded.displayed_totals(), loaded.totals);
        // Switching to a fresh session clears cache_target so /new and /clear start clean.
        loaded
            .switch_chat(SessionDir::pending(
                root.path(),
                chrono::Local::now().date_naive(),
            ))
            .unwrap();
        assert_eq!(loaded.cache_target(), None);
        drop(loaded);

        // Rewrite line 2 as a 3a1778a 3-tuple without cached/actual_input: must stay None
        // (never seeded from the single last usage.cached because totals are multi-turn).
        let file = dir_path.join("chat.jsonl");
        let lines: Vec<String> = std::fs::read_to_string(&file)
            .unwrap()
            .lines()
            .map(str::to_owned)
            .collect();
        let v2_usage = serde_json::json!([
            Usage {
                input: Some(700),
                output: Some(40),
                total: Some(740),
                cached: Some(350),
            },
            Estimate::default(),
            {
                "input": 50_000,
                "output": 4_000,
                "input_estimated": false,
                "output_estimated": false
            }
        ]);
        std::fs::write(&file, format!("{}\n{v2_usage}\n{}\n", lines[0], lines[2])).unwrap();
        let mut v2 = Chat::default();
        v2.restore_chat(SessionDir::resume(dir_path.clone()).unwrap())
            .unwrap();
        assert_eq!(
            v2.totals,
            SessionUsage {
                input: Some(50_000),
                output: Some(4_000),
                input_estimated: false,
                output_estimated: false,
                cached: None,
                actual_input: None,
                last_input: Some(700),
                last_input_estimated: false,
                ..Default::default()
            }
        );
        assert_eq!(v2.cache_target(), None);
        assert_eq!(v2.totals.cache_rate(), None);
        drop(v2);

        // Rewrite line 2 with an unsanitized 4-tuple base_url -> sanitized on load.
        let dirty_v3 = serde_json::json!([
            Usage::default(),
            Estimate::default(),
            SessionUsage::default(),
            {
                "provider_key": "acme",
                "model_id": "m1",
                "api": "chat-completions",
                "base_url": "https://user:pw@example.com/v1/?token=abc#h"
            }
        ]);
        std::fs::write(&file, format!("{}\n{dirty_v3}\n{}\n", lines[0], lines[2])).unwrap();
        let mut sanitized = Chat::default();
        sanitized
            .restore_chat(SessionDir::resume(dir_path.clone()).unwrap())
            .unwrap();
        assert_eq!(
            sanitized.cache_target().unwrap().base_url,
            "https://example.com/v1"
        );
        drop(sanitized);

        // Rewrite line 2 as a legacy 2-tuple with recorded usage -> seeded from (usage, estimate).
        let legacy_usage = serde_json::to_string(&(
            Usage {
                input: Some(180_992),
                output: Some(1_406),
                total: Some(182_398),
                cached: Some(3_828),
            },
            Estimate::default(),
        ))
        .unwrap();
        std::fs::write(
            &file,
            format!("{}\n{legacy_usage}\n{}\n", lines[0], lines[2]),
        )
        .unwrap();
        let mut legacy = Chat::default();
        legacy
            .restore_chat(SessionDir::resume(dir_path.clone()).unwrap())
            .unwrap();
        assert_eq!(
            legacy.totals,
            SessionUsage {
                input: Some(180_992),
                output: Some(1_406),
                input_estimated: false,
                output_estimated: false,
                cached: Some(3_828),
                actual_input: Some(180_992),
                cache_requests: 1,
                cache_hits: 1,
                last_input: Some(180_992),
                last_input_estimated: false,
            }
        );
        assert_eq!(legacy.cache_target(), None);
        drop(legacy);

        // Empty legacy 2-tuple stays empty (no spurious 0 or ~0).
        let empty_legacy = serde_json::to_string(&(Usage::default(), Estimate::default())).unwrap();
        std::fs::write(
            &file,
            format!("{}\n{empty_legacy}\n{}\n", lines[0], lines[2]),
        )
        .unwrap();
        let mut empty = Chat::default();
        empty
            .restore_chat(SessionDir::resume(dir_path).unwrap())
            .unwrap();
        assert_eq!(empty.totals, SessionUsage::default());
        assert!(!empty.totals.input_estimated && !empty.totals.output_estimated);
        let mut frame = String::new();
        crate::view::footer(&mut frame, &empty, 120, 24);
        assert!(!frame.contains("↑ ") && !frame.contains("↓ ") && !frame.contains("token"));
    }

    #[test]
    fn session_model_persists_per_session_and_resets_on_new() {
        let root = tempfile::tempdir().unwrap();
        let mut chat = new_chat(root.path());
        chat.model_override = Some("acme/alpha".into());
        chat.input(b"session one\r");
        chat.save_chat().unwrap();
        let dir_one = chat.directory.as_ref().unwrap().path().to_owned();
        assert_eq!(
            chat.directory.as_ref().unwrap().saved_model().as_deref(),
            Some("acme/alpha")
        );

        // Second message updates metadata.json; saved_model reads metadata.json too.
        chat.messages.push(('●', "reply".into()));
        chat.save_chat().unwrap();
        assert_eq!(
            chat.directory.as_ref().unwrap().saved_model().as_deref(),
            Some("acme/alpha")
        );

        // `/new` clears model_override so the new session uses its own model.
        let fresh = SessionDir::pending(root.path(), chrono::Local::now().date_naive());
        chat.switch_chat(fresh).unwrap();
        assert_eq!(chat.model_override, None);

        // `/resume` restores the saved session's own model_override.
        chat.switch_chat(SessionDir::resume(dir_one).unwrap())
            .unwrap();
        assert_eq!(chat.model_override.as_deref(), Some("acme/alpha"));
    }

    #[test]
    fn session_memory_persists_per_session_and_resets_on_new() {
        let root = tempfile::tempdir().unwrap();
        let mut chat = new_chat(root.path());
        chat.memory_override = Some(false);
        assert!(!chat.effective_memory_enabled());
        chat.input(b"memory off session\r");
        chat.save_chat().unwrap();
        let dir_off = chat.directory.as_ref().unwrap().path().to_owned();
        assert_eq!(chat.directory.as_ref().unwrap().saved_memory(), Some(false));

        // Subsequent metadata.json updates preserve session_memory.
        chat.messages.push(('●', "reply".into()));
        chat.save_chat().unwrap();
        assert_eq!(chat.directory.as_ref().unwrap().saved_memory(), Some(false));

        // New session resets override to None (follows global config).
        let fresh = SessionDir::pending(root.path(), chrono::Local::now().date_naive());
        chat.switch_chat(fresh).unwrap();
        assert_eq!(chat.memory_override, None);
        assert!(chat.effective_memory_enabled());

        // Resuming restores the saved override.
        chat.switch_chat(SessionDir::resume(dir_off).unwrap())
            .unwrap();
        assert_eq!(chat.memory_override, Some(false));
        assert!(!chat.effective_memory_enabled());
    }

    #[test]
    fn fork_before_prompt_c_keeps_a_to_b_loads_c_into_composer_and_keeps_original() {
        let root = tempfile::tempdir().unwrap();
        let history = root.path().join("prompt-history.json");
        let mut chat = new_chat(root.path());
        chat.history = crate::chat::history::PromptHistory::load(&history);
        chat.manual_title = Some("Main work".into());
        chat.input(b"prompt A\r");
        chat.messages.push(('●', "reply A".into()));
        chat.input(b"prompt B\r");
        chat.messages.push(('●', "reply B".into()));
        chat.input(b"prompt C\r");
        chat.messages.push(('●', "reply C".into()));
        chat.save_chat().unwrap();
        let orig_dir = chat.directory.as_ref().unwrap().path().to_owned();
        let orig_chat_jsonl = std::fs::read_to_string(orig_dir.join("chat.jsonl")).unwrap();

        let forked = chat
            .prepare_fork(ForkTarget::BeforePrompt {
                prompt_index: 2,
                message_index: 4,
            })
            .unwrap();
        let forked_path = forked.dir.path().to_owned();
        assert_ne!(forked_path, orig_dir);
        assert!(!forked.empty_history);

        chat.apply_fork(forked).unwrap();
        assert_eq!(
            chat.messages
                .iter()
                .map(|(m, t)| (*m, t.as_str()))
                .collect::<Vec<_>>(),
            vec![
                ('›', "prompt A"),
                ('●', "reply A"),
                ('›', "prompt B"),
                ('●', "reply B"),
                ('·', "Forked session before prompt #3"),
            ]
        );
        assert_eq!(chat.draft, "prompt C");
        assert_eq!(chat.cursor, "prompt C".len());
        assert!(chat.forked);
        assert_eq!(chat.manual_title.as_deref(), Some("Main work (fork)"));
        assert_eq!(chat.history.entries()[0], "prompt C");

        // Original session is untouched and both appear in list().
        assert_eq!(
            std::fs::read_to_string(orig_dir.join("chat.jsonl")).unwrap(),
            orig_chat_jsonl
        );
        assert_eq!(chat.directory.as_ref().unwrap().list().unwrap().len(), 2);

        // Release the session lock before reopening the forked session.
        drop(chat);
        let mut reloaded = Chat::default();
        reloaded
            .restore_chat(SessionDir::resume(forked_path).unwrap())
            .unwrap();
        assert_eq!(reloaded.messages.len(), 5);
        assert_eq!(reloaded.messages[0].1, "prompt A");
        assert_eq!(reloaded.messages[3].1, "reply B");
        assert!(reloaded.forked);
    }

    #[test]
    fn fork_copies_image_and_text_attachments_and_updates_image_counter() {
        let root = tempfile::tempdir().unwrap();
        let mut chat = new_chat(root.path());
        let src_root = chat
            .directory
            .as_ref()
            .unwrap()
            .writable_path()
            .unwrap()
            .to_owned();
        let img1 = src_root.join("image-1.png");
        let img2 = src_root.join("image-2.png");
        std::fs::write(&img1, b"png-one").unwrap();
        std::fs::write(&img2, b"png-two").unwrap();
        chat.directory.as_mut().unwrap().note_image_number(2);

        chat.attach_image(1, img1.clone());
        chat.input(b" first\r");
        chat.messages.push(('●', "reply 1".into()));

        let big_paste = "line\n".repeat(60);
        chat.insert_paste(big_paste.as_bytes().to_vec());
        chat.attach_image(2, img2.clone());
        chat.input(b" second\r");
        chat.messages.push(('●', "reply 2".into()));
        chat.save_chat().unwrap();

        let forked = chat
            .prepare_fork(ForkTarget::BeforePrompt {
                prompt_index: 1,
                message_index: 2,
            })
            .unwrap();
        let dst_root = forked.dir.path().to_owned();
        chat.apply_fork(forked).unwrap();

        // Kept prompt #1's image points at the forked session dir.
        let kept_img = chat.images(Some(0)).next().unwrap().1.to_owned();
        assert_eq!(kept_img, dst_root.join("image-1.png"));
        assert_eq!(std::fs::read(&kept_img).unwrap(), b"png-one");

        // Composer prompt #2 keeps its text paste and rewritten image-2.png.
        let composer_img = chat.images(None).next().unwrap().1.to_owned();
        assert_eq!(composer_img, dst_root.join("image-2.png"));
        assert_eq!(std::fs::read(&composer_img).unwrap(), b"png-two");
        assert!(chat.draft.contains("[#60 lines]") && chat.draft.contains("[#image 2]"));

        // Next pasted image number won't overwrite image-1.png or image-2.png.
        let forked_dir = chat.directory.clone().unwrap();
        let next = forked_dir.writable_path().unwrap().join("image-3.png");
        assert!(!next.exists());
        let expected_path = forked_dir.path().to_owned();
        drop(forked_dir);
        drop(chat);

        // Restoring the forked session passes image parent-dir validation.
        let mut reloaded = Chat::default();
        reloaded
            .restore_chat(SessionDir::resume(dst_root.clone()).unwrap())
            .unwrap();
        assert_eq!(
            reloaded.images(Some(0)).next().unwrap().1,
            dst_root.join("image-1.png")
        );
        assert_eq!(reloaded.directory.as_ref().unwrap().path(), expected_path);
    }

    #[test]
    fn fork_before_first_prompt_and_latest_preserve_overrides_and_usage() {
        let root = tempfile::tempdir().unwrap();
        let mut chat = new_chat(root.path());
        chat.model_override = Some("acme/m1".into());
        chat.memory_override = Some(false);
        chat.manual_title = Some("Spec (fork)".into());
        chat.input(b"first prompt\r");
        chat.messages.push(('●', "first reply".into()));
        chat.commit_usage(
            Usage {
                input: Some(500),
                output: Some(100),
                total: Some(600),
                cached: Some(250),
            },
            Estimate::default(),
        );
        chat.sync_cache_target(Some(CacheTarget::new(
            "acme",
            "m1",
            crate::llm::Api::ChatCompletions,
            "https://example.com/v1",
        )));
        chat.save_chat().unwrap();

        let orig_path = chat.directory.as_ref().unwrap().path().to_owned();
        drop(chat);

        // Fork Latest: duplicates full transcript, usage/cache, empty composer, no double "(fork)".
        let mut latest_chat = new_chat(root.path());
        latest_chat
            .switch_chat(SessionDir::resume(orig_path).unwrap())
            .unwrap();
        let latest = latest_chat.prepare_fork(ForkTarget::Latest).unwrap();
        let latest_path = latest.dir.path().to_owned();
        latest_chat.apply_fork(latest).unwrap();
        assert!(latest_chat.draft.is_empty());
        assert_eq!(latest_chat.messages.len(), 3);
        assert_eq!(
            latest_chat.messages[2],
            ('·', "Forked session from latest".into())
        );
        assert_eq!(latest_chat.totals.input, Some(500));
        assert_eq!(latest_chat.totals.cached, Some(250));
        assert_eq!(latest_chat.manual_title.as_deref(), Some("Spec (fork)"));
        assert!(latest_path.join("chat.jsonl").is_file());

        // Fork before prompt #1: empty unmaterialized session, notice + prompt in composer, keeps overrides.
        let before_first = latest_chat
            .prepare_fork(ForkTarget::BeforePrompt {
                prompt_index: 0,
                message_index: 0,
            })
            .unwrap();
        assert!(before_first.empty_history);
        assert!(!before_first.dir.path().exists());
        assert_eq!(before_first.model_override.as_deref(), Some("acme/m1"));
        assert_eq!(before_first.memory_override, Some(false));
        latest_chat.apply_fork(before_first).unwrap();
        assert_eq!(
            latest_chat.messages,
            vec![('·', "Forked session before prompt #1".into())]
        );
        assert_eq!(latest_chat.draft, "first prompt");
        assert_eq!(latest_chat.memory_override, Some(false));
        assert!(latest_chat.forked);
        assert_eq!(latest_chat.workspace_title(), "New session (fork)");
    }

    #[test]
    fn forked_auto_title_and_resume_badge_and_search_work_after_rename() {
        let root = tempfile::tempdir().unwrap();
        let mut chat = new_chat(root.path());
        chat.input(b"prompt A\r");
        chat.messages.push(('●', "reply A".into()));
        chat.input(b"prompt B\r");
        chat.messages.push(('●', "reply B".into()));
        chat.save_chat().unwrap();
        let orig_dir = chat.directory.as_ref().unwrap().path().to_owned();

        // Auto-titled fork appends "(fork)" and persists forked=true.
        let forked = chat
            .prepare_fork(ForkTarget::BeforePrompt {
                prompt_index: 1,
                message_index: 2,
            })
            .unwrap();
        let forked_dir = forked.dir.path().to_owned();
        chat.apply_fork(forked).unwrap();
        assert!(chat.forked);
        assert_eq!(chat.workspace_title(), "prompt A (fork)");
        let listed = chat.directory.as_ref().unwrap().list().unwrap();
        let forked_summary = listed.iter().find(|s| s.path == forked_dir).unwrap();
        let orig_summary = listed.iter().find(|s| s.path == orig_dir).unwrap();
        assert!(forked_summary.forked);
        assert_eq!(forked_summary.title, "prompt A (fork)");
        assert!(!orig_summary.forked);
        assert_eq!(orig_summary.title, "prompt A");

        // /resume renders [Active] [Fork] on the active fork and handles narrow sizes.
        let mut renderer = Renderer::default();
        chat.input(b"\x03/resume\r");
        let frame = renderer.render(&mut chat, (80, 20));
        assert!(frame.contains("[Active] [Fork] prompt A (fork)"), "{frame}");
        for cols in [10, 18, 24, 31, 32, 48, 80] {
            for rows in [5, 10, 14, 20] {
                let _ = renderer.render(&mut chat, (cols, rows));
            }
        }
        chat.close_picker();

        // Renaming removes "(fork)" from the manual title, yet forked remains true and searchable.
        chat.input(b"/name Custom Title\r");
        chat.save_chat().unwrap();
        chat.input(b"/resume fork\r");
        let picker = chat.picker.as_ref().unwrap();
        assert_eq!(picker.matches.len(), 1);
        assert_eq!(picker.entry(0).unwrap().path, forked_dir);
        assert_eq!(picker.entry(0).unwrap().title, "Custom Title");
        chat.close_picker();

        // Fork before prompt #1 keeps workspace_title "New session (fork)" and suffixes after submit.
        let empty_fork = chat
            .prepare_fork(ForkTarget::BeforePrompt {
                prompt_index: 0,
                message_index: 0,
            })
            .unwrap();
        let empty_dir = empty_fork.dir.path().to_owned();
        chat.apply_fork(empty_fork).unwrap();
        assert!(chat.forked);
        assert_eq!(chat.workspace_title(), "New session (fork)");
        chat.input(b"\x03fresh branch\r");
        chat.save_chat().unwrap();
        let listed = chat.directory.as_ref().unwrap().list().unwrap();
        let fresh_summary = listed.iter().find(|s| s.path == empty_dir).unwrap();
        assert!(fresh_summary.forked);
        assert_eq!(fresh_summary.title, "fresh branch (fork)");

        // Inactive fork still shows [Fork] badge in /resume.
        chat.input(b"/resume\r");
        let frame = renderer.render(&mut chat, (80, 20));
        assert!(frame.contains("[Fork] Custom Title"), "{frame}");
    }
}
