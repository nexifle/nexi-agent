//! One registry for command discovery, completion, highlighting and dispatch.
use super::{Chat, ComposerPanel, SessionAction};
use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::sync::mpsc::{Receiver, TryRecvError, sync_channel};
use std::time::{Duration, Instant};

const SKILL_REFRESH_INTERVAL: Duration = Duration::from_millis(500);
const SKILL_IDLE_INTERVAL: Duration = Duration::from_secs(1);

struct Entry {
    description: String,
    run: Option<fn(&mut Chat)>,
}

type SkillScan = (PathBuf, BTreeMap<String, crate::skills::Skill>);

#[derive(Default)]
pub(super) struct SkillRefresh {
    job: Option<Receiver<SkillScan>>,
    pub(super) next_scan: Option<Instant>,
    slash_open: bool,
    fingerprint: Option<crate::skills::Fingerprint>,
}

pub struct Registry {
    entries: BTreeMap<String, Entry>,
    skill_root: Option<PathBuf>,
    skills_snapshot: Option<BTreeMap<String, crate::skills::Skill>>,
    refresh: SkillRefresh,
}

impl Default for Registry {
    fn default() -> Self {
        let mut commands = Self {
            entries: BTreeMap::new(),
            skill_root: None,
            skills_snapshot: None,
            refresh: SkillRefresh::default(),
        };
        commands.register(
            "/effort",
            "Adjust thinking effort for the active model",
            Chat::open_effort,
        );
        commands.register(
            "/models",
            "Choose a model for this session",
            Chat::open_models,
        );
        commands.register("/name", "Set the current session name", Chat::name_session);
        commands.register("/new", "Start a new session", Chat::new_session);
        commands.register(
            "/clear",
            "Start a new session (alias for /new)",
            Chat::new_session,
        );
        commands.register("/compact", "Compact the supervisor's context now", |chat| {
            chat.draft.clear();
            chat.cursor = 0;
            chat.attachments.clear();
            if chat.compacting {
                return;
            }
            chat.session_action = Some(SessionAction::Compact);
        });
        commands.register("/exit", "Exit Nexi", |chat| {
            chat.session_action = Some(SessionAction::Exit);
        });
        commands.register(
            "/fork",
            "Fork the current session from a chosen prompt",
            Chat::open_fork,
        );
        commands.register(
            "/resume",
            "Search and resume sessions in this directory",
            Chat::open_resume,
        );
        commands.register("/agents", "Manage agents and follow their work", |chat| {
            chat.draft.clear();
            chat.cursor = 0;
            chat.attachments.clear();
            chat.open_agents();
        });
        commands.register(
            "/usage",
            "Show session token and cache usage",
            Chat::show_usage,
        );
        commands.register("/config", "Edit global configuration settings", |chat| {
            chat.reload_config_from_disk();
            let query = chat
                .draft
                .trim_start()
                .split_once(char::is_whitespace)
                .map_or("", |(_, rest)| rest.trim())
                .replace('\n', " ");
            let context = chat.setting_context();
            let mut panel =
                ComposerPanel::config(chat.config.clone(), chat.config_path.clone(), context);
            if !query.is_empty() {
                panel.set_query(&query);
            }
            panel.set_backspace_is_bs(chat.backspace_is_bs);
            chat.composer_panel = Some(panel);
            chat.stash = None;
            chat.draft.clear();
            chat.cursor = 0;
            chat.attachments.clear();
        });
        commands.register("/provider", "Manage providers and models", |chat| {
            chat.reload_config_from_disk();
            let mut panel = ComposerPanel::provider(chat.config.clone(), chat.config_path.clone());
            panel.set_backspace_is_bs(chat.backspace_is_bs);
            chat.composer_panel = Some(panel);
            chat.stash = Some(std::mem::take(&mut chat.draft));
            chat.cursor = 0;
        });
        commands.register("/mcp", "Manage MCP servers", Chat::open_mcp);
        commands
    }
}

static BUILTINS: LazyLock<BTreeSet<String>> =
    LazyLock::new(|| Registry::default().entries.into_keys().collect());

impl Registry {
    // A new command cannot shadow an existing one or inject terminal escapes.
    pub fn register(&mut self, name: &str, description: &str, run: fn(&mut Chat)) -> bool {
        self.insert(name, description, Some(run))
    }

    fn insert(&mut self, name: &str, description: &str, run: Option<fn(&mut Chat)>) -> bool {
        if !name.starts_with('/')
            || name.len() == 1
            || name.chars().any(|c| c.is_whitespace() || c.is_control())
            || self.entries.contains_key(name)
        {
            return false;
        }
        let description = super::clean(description).replace('\n', " ");
        self.entries
            .insert(name.to_owned(), Entry { description, run });
        true
    }

    fn is_skill(&self, token: &str) -> bool {
        self.entries
            .get(token)
            .is_some_and(|entry| entry.run.is_none())
    }

    fn has_command(&self, token: &str) -> bool {
        self.entries
            .get(token)
            .is_some_and(|entry| entry.run.is_some())
    }
}

/// The skill a slash input invokes, or `None` for text, empty input and
/// built-in commands. A `/skill:name` fallback always names a skill, even when
/// `/name` is a built-in command that shadows it.
pub(crate) fn skill_name(text: &str) -> Option<&str> {
    let token = text.split_whitespace().next()?;
    let name = token.strip_prefix('/')?;
    if let Some(name) = name.strip_prefix("skill:") {
        return (!name.is_empty()).then_some(name);
    }
    if name.is_empty() || BUILTINS.contains(token) {
        return None;
    }
    Some(name)
}

#[derive(Default)]
pub(super) struct Menu {
    pub(super) selected: usize,
    pub(super) dismissed: bool,
}
impl Chat {
    /// Discovers the project skills available to this session and remembers
    /// `root` for background refreshes. This initial snapshot stays silent;
    /// later discoveries queue notices. Tests and hosts without a workspace
    /// never call this, so a test process does not pick up the repository's own
    /// `.agents` skills.
    pub fn attach_skill_root(&mut self, root: &Path) {
        self.commands.skill_root = Some(root.to_path_buf());
        let fp = crate::skills::fingerprint(root);
        let discovered = crate::skills::discover(root);
        self.apply_discovered_skills(&discovered);
        self.commands.skills_snapshot = Some(discovered);
        self.commands.refresh.fingerprint = Some(fp);
        self.commands.refresh.slash_open = self.slash_menu_active();
        self.commands.refresh.next_scan = None;
        self.skill_chat_notices.clear();
        self.skill_model_notices.clear();
    }

    /// Whether the slash popup owns the draft right now, including when no
    /// entry matches yet.
    pub(super) fn slash_menu_active(&self) -> bool {
        let prefix = self.draft.trim_start();
        !self.menu.dismissed
            && self.composer_panel.is_none()
            && self.cursor == self.draft.len()
            && prefix.starts_with('/')
            && !prefix.chars().any(char::is_whitespace)
    }

    fn skill_refresh_interval(&self) -> Duration {
        if self.slash_menu_active() {
            SKILL_REFRESH_INTERVAL
        } else {
            SKILL_IDLE_INTERVAL
        }
    }

    /// How long the host loop may wait for input without missing the next
    /// background skill scan. `None` means no refresh is installed and the
    /// host can block indefinitely.
    pub fn skill_refresh_wait(&self) -> Option<Duration> {
        self.commands.skill_root.as_ref()?;
        if self.commands.refresh.job.is_some() {
            return Some(Duration::from_millis(50));
        }
        if self.unfocused && !self.slash_menu_active() {
            return None;
        }
        let Some(due) = self.commands.refresh.next_scan else {
            return Some(self.skill_refresh_interval());
        };
        Some(
            due.saturating_duration_since(Instant::now())
                .max(Duration::from_millis(1)),
        )
    }

    fn desired_skills(
        &self,
        discovered: &BTreeMap<String, crate::skills::Skill>,
    ) -> BTreeMap<String, String> {
        let mut desired = BTreeMap::new();
        for (name, skill) in discovered {
            let direct = format!("/{name}");
            let token = if self.commands.has_command(&direct) {
                format!("/skill:{name}")
            } else {
                direct
            };
            if self.commands.has_command(&token) || desired.contains_key(&token) {
                continue;
            }
            let description = super::clean(&skill.description).replace('\n', " ");
            desired.insert(token, description);
        }
        desired
    }

    fn apply_discovered_skills(
        &mut self,
        discovered: &BTreeMap<String, crate::skills::Skill>,
    ) -> bool {
        let desired = self.desired_skills(discovered);
        if self
            .commands
            .entries
            .iter()
            .filter(|(_, entry)| entry.run.is_none())
            .map(|(token, entry)| (token, &entry.description))
            .eq(desired.iter())
        {
            return false;
        }
        let exact_before = self.commands.entries.contains_key(self.draft.trim_start());
        let selected_token = self
            .suggestions()
            .nth(self.menu.selected)
            .map(|(name, _)| name.to_owned());
        let selected_index = self.menu.selected;
        self.commands.entries.retain(|_, entry| entry.run.is_some());
        for (token, description) in desired {
            self.commands.insert(&token, &description, None);
        }
        let exact_appeared =
            !exact_before && self.commands.entries.contains_key(self.draft.trim_start());
        let names: Vec<&str> = self.suggestions().map(|(name, _)| name).collect();
        let selected = if exact_appeared && selected_index == 0 {
            0
        } else {
            selected_token
                .as_deref()
                .map_or(selected_index, |token| {
                    names
                        .binary_search_by(|name| (*name).cmp(token))
                        .unwrap_or_else(|index| index)
                })
                .min(names.len().saturating_sub(1))
        };
        self.menu.selected = selected;
        true
    }

    fn notice_skill_token(&self, name: &str) -> String {
        if self.commands.has_command(&format!("/{name}")) {
            format!("skill:{name}")
        } else {
            name.to_owned()
        }
    }

    fn handle_skill_scan(&mut self, discovered: BTreeMap<String, crate::skills::Skill>) -> bool {
        if self.commands.skills_snapshot.as_ref() == Some(&discovered) {
            return false;
        }
        let (chat_notice, model_notice) = match self.commands.skills_snapshot.as_ref() {
            Some(previous) => {
                let ui = crate::skills::SkillChanges::between(previous, &discovered, false);
                let chat = (!ui.is_empty()).then(|| {
                    crate::skills::SkillChanges {
                        added: ui
                            .added
                            .iter()
                            .map(|name| self.notice_skill_token(name))
                            .collect(),
                        removed: ui
                            .removed
                            .iter()
                            .map(|name| self.notice_skill_token(name))
                            .collect(),
                    }
                    .chat_text()
                });
                let model = crate::skills::SkillChanges::between(previous, &discovered, true);
                let model = (!model.is_empty()).then(|| model.model_text());
                (chat, model)
            }
            None => (None, None),
        };
        let redraw = self.apply_discovered_skills(&discovered);
        self.commands.skills_snapshot = Some(discovered);
        if let Some(text) = chat_notice {
            self.skill_chat_notices.push_back(text);
        }
        if let Some(text) = model_notice {
            self.skill_model_notices.push_back(text);
        }
        redraw
    }

    /// Starts at most one background discovery scan. Calling it while a scan is
    /// outstanding is a no-op; the result is applied on the UI thread.
    fn start_skill_scan(&mut self) {
        let Some(root) = self.commands.skill_root.clone() else {
            self.commands.refresh.next_scan = None;
            return;
        };
        let (sender, receiver) = sync_channel(1);
        let spawned = std::thread::Builder::new()
            .name("nexi-skills".into())
            .spawn(move || {
                let discovered = crate::skills::discover(&root);
                let _ = sender.send((root, discovered));
            });
        match spawned {
            Ok(_) => {
                self.commands.refresh.job = Some(receiver);
                self.commands.refresh.next_scan = None;
            }
            Err(_) => {
                let interval = self.skill_refresh_interval();
                self.commands.refresh.next_scan = Some(Instant::now() + interval);
            }
        }
    }

    pub(super) fn schedule_immediate_skill_scan(&mut self) {
        self.commands.refresh.next_scan = Some(Instant::now());
    }

    pub(super) fn tick_skills(&mut self) -> bool {
        self.tick_skills_at(Instant::now())
    }

    pub(super) fn tick_skills_at(&mut self, now: Instant) -> bool {
        if self.commands.skill_root.is_none() {
            return false;
        }
        let slash_open = self.slash_menu_active();
        let mut redraw = false;
        if slash_open != self.commands.refresh.slash_open {
            self.commands.refresh.slash_open = slash_open;
            if slash_open {
                if self.commands.refresh.job.is_none() {
                    self.commands.refresh.next_scan = Some(now);
                }
            } else {
                self.commands.refresh.next_scan = Some(now + SKILL_IDLE_INTERVAL);
            }
        }
        if let Some(job) = self.commands.refresh.job.take() {
            match job.try_recv() {
                Ok((root, discovered)) => {
                    if self.commands.skill_root.as_deref() == Some(root.as_path()) {
                        redraw |= self.handle_skill_scan(discovered);
                        self.commands.refresh.next_scan = Some(now + self.skill_refresh_interval());
                    } else {
                        self.commands.refresh.next_scan = Some(now);
                    }
                }
                Err(TryRecvError::Empty) => {
                    self.commands.refresh.job = Some(job);
                }
                Err(TryRecvError::Disconnected) => {
                    self.commands.refresh.next_scan = Some(now + self.skill_refresh_interval());
                }
            }
        }
        if self.commands.refresh.job.is_none() {
            if self.unfocused && !slash_open {
                return redraw;
            }
            if self.commands.refresh.next_scan.is_none() {
                self.commands.refresh.next_scan = Some(now + self.skill_refresh_interval());
            }
            if self
                .commands
                .refresh
                .next_scan
                .is_some_and(|due| now >= due)
            {
                if let Some(root) = self.commands.skill_root.as_deref() {
                    let fp = crate::skills::fingerprint(root);
                    if self.commands.refresh.fingerprint.as_ref() == Some(&fp) {
                        self.commands.refresh.next_scan = Some(now + self.skill_refresh_interval());
                        return redraw;
                    }
                    self.commands.refresh.fingerprint = Some(fp);
                }
                self.start_skill_scan();
            }
        }
        redraw
    }

    fn skill_notice_safe(&self) -> bool {
        !self.waiting && !self.has_animated_indicator() && self.streaming.is_none()
    }

    /// Drains queued skill notices. Model notices are returned for the host to
    /// forward to an active session; neutral chat notices are appended only at
    /// a safe point so a streaming answer and its message ids stay intact.
    pub fn drain_skill_notices(&mut self) -> (bool, Vec<String>) {
        let model = self.skill_model_notices.drain(..).collect();
        let mut changed = false;
        if self.skill_notice_safe() {
            while let Some(text) = self.skill_chat_notices.pop_front() {
                self.messages.push(('·', super::clean(&text)));
                changed = true;
            }
        }
        (changed, model)
    }

    /// Whether `text` starts with the token of a discovered skill. Only the
    /// first slash token counts, so arbitrary multiline text never invokes one.
    pub(super) fn is_skill_invocation(&self, text: &str) -> bool {
        text.split_whitespace()
            .next()
            .is_some_and(|token| self.commands.is_skill(token))
    }

    /// `/mcp` and its exact deep links. Management input is handled locally:
    /// it never becomes a prompt, steer or history entry.
    fn open_mcp(&mut self) {
        let Some(backend) = self.mcp.clone() else {
            self.mcp_notice("MCP management is not available in this session.");
            return;
        };
        if !self.attachments.is_empty() {
            self.mcp_notice("Remove attachments before running /mcp.");
            return;
        }
        let link = match crate::chat::mcp::parse_command(&self.draft) {
            Ok(link) => link,
            Err(message) => {
                self.mcp_notice(message);
                return;
            }
        };
        let mut panel = crate::wizard::McpPanel::open(backend, link);
        panel.set_backspace_is_bs(self.backspace_is_bs);
        // The command is consumed: nothing from it is restored on dismissal.
        self.stash = None;
        self.draft.clear();
        self.cursor = 0;
        self.attachments.clear();
        self.composer_panel = Some(ComposerPanel::mcp(panel));
    }

    /// Local, single-line notice for a rejected management command. The draft
    /// and attachments stay untouched so nothing unrelated is cleared.
    fn mcp_notice(&mut self, message: &str) {
        self.messages
            .push(('!', super::clean(message).replace('\n', " ")));
        self.scroll.push(super::Scroll::Bottom);
        self.menu.dismissed = true;
    }

    fn show_usage(&mut self) {
        self.messages.push(('·', crate::view::usage_details(self)));
        self.scroll.push(super::Scroll::Bottom);
        self.draft.clear();
        self.cursor = 0;
        self.attachments.clear();
    }

    fn name_session(&mut self) {
        let title = self
            .draft
            .trim_start()
            .split_once(char::is_whitespace)
            .map_or("", |(_, name)| name)
            .trim();
        let message = if title.is_empty() {
            ('!', "Usage: /name <session name>".into())
        } else if !self.attachments.is_empty() || title.contains('\n') {
            (
                '!',
                "Use a single line of text for the session name.".into(),
            )
        } else {
            self.manual_title = Some(title.to_owned());
            ('·', format!("Session named {title}"))
        };
        self.messages.push(message);
        self.scroll.push(super::Scroll::Bottom);
        self.draft.clear();
        self.cursor = 0;
        self.attachments.clear();
    }

    fn new_session(&mut self) {
        self.draft.clear();
        self.cursor = 0;
        self.attachments.clear();
        self.session_action = Some(SessionAction::New);
    }

    pub(super) fn slash_token(&self) -> Option<&str> {
        let text = self.draft.trim_start();
        text.starts_with('/')
            .then(|| text.split_whitespace().next().unwrap())
    }

    pub fn command_range(&self) -> Option<Range<usize>> {
        let token = self.slash_token()?;
        self.commands.entries.get(token)?;
        let start = self.draft.len() - self.draft.trim_start().len();
        Some(start..start + token.len())
    }

    pub fn suggestions(&self) -> impl Iterator<Item = (&str, &str)> {
        let prefix = self.draft.trim_start();
        let active = self.slash_menu_active();
        self.commands
            .entries
            .iter()
            .filter(move |(name, _)| active && name.starts_with(prefix))
            .map(|(name, entry)| (name.as_str(), entry.description.as_str()))
    }

    pub fn selected_suggestion(&self) -> usize {
        self.menu.selected
    }

    pub(super) fn move_suggestion(&mut self, step: isize) -> bool {
        let count = self.suggestions().count();
        if count == 0 {
            return false;
        }
        self.menu.selected =
            (self.menu.selected as isize + step).rem_euclid(count as isize) as usize;
        true
    }

    pub(super) fn complete_slash(&mut self) {
        let prefix = self.draft.trim_start();
        let Some(name) = self
            .suggestions()
            .nth(self.menu.selected)
            .map(|(name, _)| name.to_owned())
        else {
            return;
        };
        if name != prefix {
            let suffix = name[prefix.len()..].to_owned();
            self.edit(self.cursor..self.cursor, &suffix);
        }
        self.menu.dismissed = true;
    }

    /// Dispatches a slash input. Returns `false` when the completed token names
    /// a skill: the caller then submits the draft as a regular prompt.
    pub(super) fn slash(&mut self) -> bool {
        self.complete_slash();
        let Some(token) = self.slash_token() else {
            return true;
        };
        match self.commands.entries.get(token).map(|entry| entry.run) {
            Some(Some(run)) => run(self),
            Some(None) => {
                self.menu.dismissed = true;
                return false;
            }
            None => {
                self.messages
                    .push(('!', format!("Unknown command: {token}")));
                self.scroll.push(super::Scroll::Bottom);
                self.draft.clear();
                self.cursor = 0;
                self.attachments.clear();
            }
        }
        self.menu.dismissed = true;
        self.undo = super::History::default();
        self.redo = super::History::default();
        self.typing = false;
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_commands_are_local_and_accept_modified_terminal_encodings() {
        for enter in ["\r", "\x1b[13u", "\x1b[27;1;13~"] {
            for waiting in [false, true] {
                for command in ["/new", "/clear", "/exit"] {
                    let mut chat = Chat {
                        waiting,
                        status: Some("model".into()),
                        ..Default::default()
                    };
                    assert_eq!(
                        chat.input(format!("{command}{enter}").as_bytes()),
                        command != "/exit"
                    );
                    if command != "/exit" {
                        assert!(matches!(chat.session_action, Some(SessionAction::New)));
                        assert!(chat.draft.is_empty());
                    }
                    assert!(chat.messages.is_empty() && chat.submission.is_none());
                }
            }
        }
    }

    #[test]
    fn name_is_local_and_blank_input_preserves_the_title() {
        for enter in ["\r", "\x1b[13u", "\x1b[27;1;13~"] {
            let mut chat = Chat::default();
            chat.input(b"/na\t");
            assert_eq!(chat.draft, "/name");
            chat.input(format!(" Release notes{enter}").as_bytes());
            assert!(chat.draft.is_empty() && chat.submission.is_none());
            assert_eq!(chat.manual_title.as_deref(), Some("Release notes"));
            chat.input(b"/name   \r");
            assert!(chat.messages.last().unwrap().1.contains("Usage: /name"));
            chat.input(b"/name first\nsecond\r");
            assert_eq!(chat.manual_title.as_deref(), Some("Release notes"));
            assert!(chat.submission.is_none());
        }
    }

    #[test]
    fn compact_is_local_and_only_runs_between_turns() {
        for enter in ["\r", "\x1b[13u", "\x1b[27;1;13~"] {
            let mut chat = Chat {
                waiting: true,
                status: Some("model".into()),
                ..Default::default()
            };
            chat.input(b"/com\t");
            chat.input(enter.as_bytes());
            assert_eq!(chat.draft, "/compact");
            assert!(chat.session_action.is_none());
            chat.waiting = false;
            chat.input(enter.as_bytes());
            assert!(matches!(chat.session_action, Some(SessionAction::Compact)));
            assert!(chat.draft.is_empty() && chat.submission.is_none() && !chat.waiting);
        }
    }

    #[test]
    fn usage_displays_exact_counts_without_submitting_a_prompt() {
        let mut chat = Chat {
            context_window: Some(32_000),
            status: Some("(Ex\x1b[2Jample) Claude Sonnet".into()),
            effort: Some("hi\x1b[1mgh".into()),
            ..Default::default()
        };
        chat.sync_cache_target(Some(crate::chat::CacheTarget::new(
            "example",
            "family/claude-sonnet-4-20260601",
            crate::llm::Api::ChatCompletions,
            "https://name:test-password@example.com/v1?api_key=test-token",
        )));
        chat.commit_usage(
            crate::usage::Usage {
                input: Some(4_000),
                output: Some(60),
                total: Some(4_060),
                cached: Some(1_000),
            },
            Default::default(),
        );
        chat.input(b"/usage\r");
        assert!(chat.draft.is_empty());
        assert!(chat.submission.is_none());
        let (role, notice) = &chat.messages[0];
        assert_eq!(*role, '·');
        assert!(notice.contains("Model         Claude Sonnet"));
        assert!(notice.contains("Provider      Example"));
        assert!(notice.contains("Model ID      family/claude-sonnet-4-20260601"));
        assert!(notice.contains("Effort        high"));
        assert!(!notice.contains('\x1b'));
        for endpoint_value in ["test-password", "test-token", "example.com"] {
            assert!(!notice.contains(endpoint_value));
        }
        assert!(notice.contains("Total tokens  4060"));
        assert!(notice.contains("Context       12.5% (4000 / 32000)"));
        assert!(notice.contains("Cached input  25%"));
    }

    #[test]
    fn runtime_registration_drives_filter_completion_and_dispatch() {
        let mut chat = Chat::default();
        chat.input(b"  /");
        assert!(chat.commands.register("/plan", "Create a plan", |chat| {
            chat.messages.push(('!', chat.draft.clone()));
        }));
        assert!(!chat.commands.register("/provider", "duplicate", |_| {}));
        assert!(!chat.commands.register("/bad name", "", |_| {}));
        assert_eq!(
            chat.suggestions().map(|(name, _)| name).collect::<Vec<_>>(),
            [
                "/agents",
                "/clear",
                "/compact",
                "/config",
                "/effort",
                "/exit",
                "/fork",
                "/mcp",
                "/models",
                "/name",
                "/new",
                "/plan",
                "/provider",
                "/resume",
                "/usage",
            ]
        );
        chat.input(b"pl");
        assert_eq!(chat.suggestions().count(), 1);
        assert_eq!(chat.command_range(), None);
        chat.input(b"\t");
        assert_eq!(chat.draft, "  /plan");
        assert_eq!(chat.command_range(), Some(2..7));
        assert_eq!(chat.suggestions().count(), 0);
        chat.input(b" topic\r");
        assert_eq!(chat.messages, [('!', "  /plan topic".into())]);
        assert!(chat.submission.is_none());
    }

    #[test]
    fn selection_wraps_and_completion_is_undoable_across_key_encodings() {
        for (up, down, tab) in [
            ("\x1b[A", "\x1b[B", "\t"),
            ("\x1bOA", "\x1bOB", "\x1b[27;1;9~"),
            ("\x1b[57352u", "\x1b[57353u", "\x1b[9u"),
        ] {
            let mut chat = Chat::default();
            chat.commands.register("/plan", "", |_| {});
            chat.input(b"/p");
            for byte in up.bytes() {
                chat.input(&[byte]);
            }
            assert_eq!(chat.selected_suggestion(), 1);
            chat.input(down.as_bytes());
            assert_eq!(chat.selected_suggestion(), 0);
            chat.input(tab.as_bytes());
            assert_eq!(chat.draft, "/plan");
            chat.input(&[26]);
            assert_eq!(chat.draft, "/p");
            chat.input(down.as_bytes());
            chat.input(b"\r");
            assert!(chat.composer_panel.is_some());
            assert_eq!(chat.stash.as_deref(), Some("/provider"));
            chat.input(b"\x1b");
            chat.expire_escape();
            assert!(chat.composer_panel.is_none());
            assert_eq!(chat.suggestions().count(), 0);
        }
    }

    #[test]
    fn dismiss_preserves_text_and_non_commands_stay_plain() {
        for escape in ["\x1b", "\x1b[27u", "\x1b[27;1;27~"] {
            let mut chat = Chat::default();
            chat.input(b"/pr");
            chat.input(escape.as_bytes());
            chat.expire_escape();
            assert_eq!(chat.suggestions().count(), 0);
            assert_eq!(chat.draft, "/pr");
            chat.input(b"o");
            assert_eq!(chat.suggestions().count(), 1);
            chat.input(b"\n");
            assert_eq!(chat.draft, "/pro\n");
            assert_eq!(chat.suggestions().count(), 0);
            chat.input(&[3]);
            assert!(chat.draft.is_empty());
            assert!(!chat.input(&[4]));
        }
        for text in [
            "a /provider",
            "/providers",
            "/tmp/x",
            "https://example.org/",
        ] {
            let mut chat = Chat::default();
            chat.input(text.as_bytes());
            assert_eq!(chat.command_range(), None);
            assert_eq!(chat.suggestions().count(), 0);
        }
    }

    #[test]
    fn mcp_deep_links_open_the_panel_locally_and_consume_the_command() {
        use crate::chat::mcp::tests::FakeMcp;
        for line in [
            "/mcp",
            "/mcp list",
            "/mcp add",
            "/mcp add docs",
            "/mcp edit docs",
            "/mcp auth docs",
            "/mcp enable docs",
            "/mcp login docs",
            "/mcp logout docs",
            "/mcp disable docs",
            "/mcp remove docs",
            "/mcp test docs",
            "/mcp reload",
        ] {
            let mut chat = Chat::default();
            chat.attach_mcp_backend(FakeMcp::new());
            chat.input(format!("{line}\r").as_bytes());
            assert!(chat.has_composer_panel(), "{line}");
            assert!(chat.draft.is_empty(), "{line}");
            assert!(chat.stash.is_none(), "{line}");
            assert!(chat.submission.is_none(), "{line}");
            assert!(chat.messages.is_empty(), "{line}");
            assert!(chat.history.is_empty(), "{line}");
            assert!(chat.steers.is_empty(), "{line}");
            // Esc backs out one page per press, so a deep-linked form
            // returns to the server list before closing; it must never trap
            // the keyboard inside the panel.
            let mut escapes = 0;
            while chat.has_composer_panel() && escapes < 4 {
                chat.input(b"\x1b");
                chat.expire_escape();
                escapes += 1;
            }
            assert!(!chat.has_composer_panel(), "{line}: {escapes} escapes");
            assert!(escapes <= 2, "{line} needed {escapes} escapes");
            assert!(chat.draft.is_empty() && chat.stash.is_none(), "{line}");
            assert!(chat.attachments.is_empty(), "{line}");
            assert!(chat.messages.is_empty(), "{line}");
        }
    }
    #[test]
    fn mcp_completion_uses_the_whole_draft() {
        let mut chat = Chat::default();
        chat.input(b"/mc");
        assert_eq!(
            chat.suggestions().map(|(name, _)| name).collect::<Vec<_>>(),
            ["/mcp"]
        );
        chat.input(b"\t");
        assert_eq!(chat.draft, "/mcp");
        assert_eq!(chat.suggestions().count(), 0);
        chat.input(b" list");
        assert_eq!(chat.suggestions().count(), 0);
        chat.input(b"\r");
        assert_eq!(chat.draft, "/mcp list");
    }

    #[test]
    fn mcp_rejects_extra_input_and_attachments_without_clearing_the_draft() {
        use crate::chat::mcp::tests::FakeMcp;
        use crate::chat::{Attachment, Body};
        for line in [
            "/mcp add docs extra",
            "/mcp remove https://x",
            "/mcp edit",
            "/mcp list\n/mcp remove docs",
            "/mcp frobnicate",
            "/mcp login",
            "/mcp login docs token",
            "/mcp logout",
            "/mcp logout docs extra",
        ] {
            let mut chat = Chat::default();
            chat.attach_mcp_backend(FakeMcp::new());
            chat.input(line.as_bytes());
            chat.input(b"\r");
            assert!(!chat.has_composer_panel(), "{line:?}");
            assert_eq!(chat.draft, line, "{line:?}");
            assert!(chat.submission.is_none(), "{line:?}");
            assert!(chat.steers.is_empty(), "{line:?}");
            assert!(chat.history.is_empty(), "{line:?}");
            let (role, text) = chat.messages.last().unwrap();
            assert_eq!(*role, '!', "{line:?}");
            assert!(
                text.contains("single-line")
                    || text.contains("Usage")
                    || text.contains("Server names"),
                "{line:?}: {text}"
            );
        }
        let mut chat = Chat::default();
        chat.attach_mcp_backend(FakeMcp::new());
        chat.input(b"/mcp");
        chat.attachments.push(Attachment {
            range: 0..0,
            body: Body::Text("note".into()),
        });
        chat.input(b"\r");
        assert!(!chat.has_composer_panel());
        assert_eq!(chat.attachments.len(), 1);
        assert!(chat.messages.last().unwrap().1.contains("attachments"));
        assert!(chat.submission.is_none() && chat.steers.is_empty());
    }

    #[test]
    fn mcp_management_never_becomes_a_steer_while_waiting() {
        use crate::chat::mcp::tests::FakeMcp;
        let backend = FakeMcp::new();
        for line in [
            "/mcp",
            "/mcp list",
            "/mcp disable docs",
            "/mcp login docs",
            "/mcp logout docs",
        ] {
            let mut chat = Chat {
                waiting: true,
                status: Some("model".into()),
                ..Default::default()
            };
            chat.attach_mcp_backend(backend.clone());
            chat.input(format!("{line}\r").as_bytes());
            assert!(chat.has_composer_panel(), "{line}");
            assert!(chat.steers.is_empty(), "{line}");
            assert!(chat.submission.is_none(), "{line}");
            assert!(chat.draft.is_empty(), "{line}");
        }
        let mut chat = Chat {
            waiting: true,
            status: Some("model".into()),
            ..Default::default()
        };
        chat.attach_mcp_backend(backend.clone());
        chat.input(b"/mcp remove two names\r");
        assert!(!chat.has_composer_panel());
        assert!(chat.steers.is_empty() && chat.submission.is_none());
        assert_eq!(chat.messages.last().unwrap().0, '!');
    }

    #[test]
    fn mcp_login_masks_the_token_and_keeps_it_out_of_the_chat() {
        use crate::chat::mcp::tests::FakeMcp;
        use crate::chat::mcp::{
            DraftAuth, LoginMode, LoginState, McpDraft, ServerState, Transport,
        };
        let mut draft = McpDraft::new("docs");
        draft.clear_for(Transport::Http);
        draft.url = "https://docs.example.org/mcp".to_owned();
        draft.auth = DraftAuth::stored();
        let backend = FakeMcp::new()
            .with_server("docs", Transport::Http, ServerState::Untrusted)
            .with_draft(draft)
            .with_login("docs", LoginMode::StoredToken, LoginState::NotSignedIn);
        let mut chat = Chat::default();
        chat.attach_mcp_backend(backend.clone());
        chat.input(b"/mcp login docs\r");
        assert!(chat.has_composer_panel());
        assert!(chat.draft.is_empty() && chat.stash.is_none());
        let canary = "sk-canary-chat-4242";
        chat.input(canary.as_bytes());
        // The masked panel consumes the token; the composer stays untouched.
        assert!(chat.draft.is_empty());
        assert!(chat.stash.is_none());
        assert!(chat.history.is_empty());
        // Kitty Enter submits the masked entry through the chat input path.
        chat.input(b"\x1b[13u");
        for _ in 0..200 {
            chat.tick();
            if !backend.state.lock().unwrap().stored_tokens.is_empty()
                && !chat.composer_panel_busy()
            {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        assert_eq!(
            backend.state.lock().unwrap().stored_tokens,
            [("docs".to_owned(), canary.to_owned())]
        );
        assert!(chat.draft.is_empty());
        assert!(chat.stash.is_none());
        assert!(chat.history.is_empty());
        assert!(chat.messages.is_empty());
        assert!(chat.steers.is_empty());
        assert!(chat.submission.is_none());
        // Closing the panel never restores the token into the draft.
        chat.input(b"\x1b");
        chat.expire_escape();
        assert!(!chat.has_composer_panel());
        assert!(chat.draft.is_empty());
        assert!(chat.history.is_empty());
        assert!(chat.messages.is_empty());
    }
    #[test]
    fn mcp_requires_an_attached_backend() {
        let mut chat = Chat::default();
        chat.input(b"/mcp\r");
        assert!(!chat.has_composer_panel());
        assert!(chat.messages.last().unwrap().1.contains("not available"));
        assert!(chat.submission.is_none());
    }

    fn add_skill(chat: &mut Chat, token: &str, description: &str) {
        assert!(chat.commands.insert(token, description, None));
    }

    fn write_skill(root: &Path, name: &str, description: &str) {
        let dir = root.join(".agents").join("skills").join(name);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("SKILL.md"),
            format!("---\ndescription: {description}\n---\n\nFollow the skill.\n"),
        )
        .unwrap();
    }

    fn write_manual_skill(root: &Path, name: &str, description: &str) {
        let dir = root.join(".agents").join("skills").join(name);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("SKILL.md"),
            format!(
                "---\ndescription: {description}\ndisable-model-invocation: true\n---\n\nManual.\n"
            ),
        )
        .unwrap();
    }

    fn finish_reply(chat: &mut Chat) {
        chat.finish(Ok(crate::usage::Reply {
            estimate: Default::default(),
            text: "done".into(),
            usage: Default::default(),
            effort: None,
        }));
    }

    #[test]
    fn skill_name_parses_the_first_slash_token_and_excludes_builtins() {
        assert_eq!(skill_name("/example"), Some("example"));
        assert_eq!(skill_name("  /example two\nlines"), Some("example"));
        assert_eq!(skill_name("/example\nsecond"), Some("example"));
        assert_eq!(skill_name("/skill:name args"), Some("name"));
        assert_eq!(crate::chat::skill_name("/example args"), Some("example"));
        for (command, _) in Registry::default().entries {
            let name = command.trim_start_matches('/');
            assert_eq!(skill_name(&command), None, "{command}");
            assert_eq!(skill_name(&format!("{command} arg")), None, "{command}");
            assert_eq!(skill_name(&format!("/skill:{name}")), Some(name));
        }
        for text in [
            "",
            " ",
            "/",
            "/ foo",
            "use /example",
            "hello\n/example",
            "/skill:",
            "/skill: ",
        ] {
            assert_eq!(skill_name(text), None, "{text:?}");
        }
    }

    #[test]
    fn attach_skill_root_discovers_skills_and_builtin_fallbacks() {
        let root = tempfile::tempdir().unwrap();
        write_skill(root.path(), "nexi-composer-attach", "Attach this skill");
        write_skill(root.path(), "name", "Collides with the built-in");
        let mut chat = Chat::default();
        add_skill(&mut chat, "/nexi-composer-stale", "stale");
        chat.attach_skill_root(root.path());
        assert!(!chat.commands.entries.contains_key("/nexi-composer-stale"));
        assert!(matches!(
            chat.commands.entries.get("/nexi-composer-attach"),
            Some(Entry {
                description,
                run: None,
            }) if description == "Attach this skill"
        ));
        assert!(matches!(
            chat.commands.entries.get("/skill:name"),
            Some(Entry {
                description,
                run: None,
            }) if description == "Collides with the built-in"
        ));
        assert!(matches!(
            chat.commands.entries.get("/name"),
            Some(Entry { run: Some(_), .. })
        ));
        chat.input(b"/nexi-composer-at");
        assert_eq!(
            chat.suggestions().map(|(name, _)| name).collect::<Vec<_>>(),
            ["/nexi-composer-attach"]
        );
        chat.input(b"\t");
        assert_eq!(chat.draft, "/nexi-composer-attach");
        assert_eq!(chat.command_range(), Some(0..chat.draft.len()));
        chat.input(&[3]);
        chat.input(b"/skill:na");
        assert_eq!(
            chat.suggestions().map(|(name, _)| name).collect::<Vec<_>>(),
            ["/skill:name"]
        );
        chat.input(b"\t");
        assert_eq!(chat.draft, "/skill:name");
        assert_eq!(chat.command_range(), Some(0..chat.draft.len()));
    }

    #[test]
    fn skills_complete_highlight_and_submit_unchanged_as_prompts() {
        for enter in ["\r", "\x1b[13u", "\x1b[27;1;13~"] {
            let mut chat = Chat {
                status: Some("model".into()),
                ..Default::default()
            };
            add_skill(&mut chat, "/nexi-composer-demo", "Demo skill");
            chat.input(b"/nexi-composer-d");
            assert_eq!(
                chat.suggestions().map(|(name, _)| name).collect::<Vec<_>>(),
                ["/nexi-composer-demo"]
            );
            chat.input(b"\t");
            assert_eq!(chat.draft, "/nexi-composer-demo");
            assert_eq!(chat.command_range(), Some(0..chat.draft.len()));
            chat.input(format!("  keep   spaces\nnext line{enter}").as_bytes());
            let prompt = chat.submission.take().unwrap();
            assert_eq!(prompt.text, "/nexi-composer-demo  keep   spaces\nnext line");
            assert_eq!(chat.messages.last(), Some(&('›', prompt.text.clone())));
            assert_eq!(chat.history.entry(0), Some(prompt.text.as_str()));
            assert!(chat.draft.is_empty());
            assert!(chat.messages.iter().all(|(role, _)| *role != '!'));
        }
        let mut chat = Chat {
            status: Some("model".into()),
            ..Default::default()
        };
        add_skill(&mut chat, "/skill:name", "Shadowed name");
        chat.input(b"/skill:na\t");
        assert_eq!(chat.draft, "/skill:name");
        chat.input(b" args\r");
        assert_eq!(chat.submission.unwrap().text, "/skill:name args");
        // The built-in still owns its direct token.
        let mut chat = Chat {
            status: Some("model".into()),
            ..Default::default()
        };
        add_skill(&mut chat, "/skill:name", "Shadowed name");
        chat.input(b"/name Custom\r");
        assert_eq!(chat.manual_title.as_deref(), Some("Custom"));
        assert!(chat.submission.is_none());
        // Unknown slash input keeps the existing local error.
        let mut chat = Chat {
            status: Some("model".into()),
            ..Default::default()
        };
        chat.input(b"/unknown-skill arg\r");
        assert!(chat.submission.is_none());
        assert!(
            chat.messages
                .last()
                .unwrap()
                .1
                .starts_with("Unknown command")
        );
        assert!(chat.draft.is_empty());
    }

    #[test]
    fn skill_invocations_steer_while_a_turn_runs() {
        for enter in ["\r", "\x1b[13u", "\x1b[27;1;13~"] {
            let mut chat = Chat {
                status: Some("model".into()),
                waiting: true,
                ..Default::default()
            };
            chat.composer.width = 80;
            add_skill(&mut chat, "/nexi-composer-steer", "Steer skill");
            chat.input(format!("/nexi-composer-steer  go\nnow{enter}").as_bytes());
            assert_eq!(chat.steers.len(), 1);
            assert_eq!(chat.steers[0].draft, "/nexi-composer-steer  go\nnow");
            assert_eq!(chat.history.entry(0), Some("/nexi-composer-steer  go\nnow"));
            assert!(chat.draft.is_empty());
            assert!(chat.submission.is_none());
            assert!(chat.messages.is_empty());
            let dispatches = chat.pending_steer_dispatches();
            assert_eq!(dispatches.len(), 1);
            assert_eq!(dispatches[0].1.text, "/nexi-composer-steer  go\nnow");
        }
        let mut chat = Chat {
            status: Some("model".into()),
            waiting: true,
            ..Default::default()
        };
        chat.input(b"/usage\r");
        assert!(chat.steers.is_empty());
        assert_eq!(chat.draft, "/usage");
        let mut chat = Chat {
            status: Some("model".into()),
            waiting: true,
            ..Default::default()
        };
        add_skill(&mut chat, "/nexi-composer-steer", "Steer skill");
        chat.input(b"/nexi-composer-ste\t arg\r");
        assert_eq!(chat.steers.len(), 1);
        assert_eq!(chat.steers[0].draft, "/nexi-composer-steer arg");
    }

    #[test]
    fn finish_keeps_late_skill_steers_out_of_a_combined_prompt() {
        let mut chat = Chat {
            status: Some("model".into()),
            ..Default::default()
        };
        add_skill(&mut chat, "/nexi-composer-second", "Second skill");
        add_skill(&mut chat, "/nexi-composer-third", "Third skill");
        chat.input(b"start\r");
        chat.submission.take();
        chat.input(b"alpha\r/nexi-composer-second args\rbeta\r/nexi-composer-third tail\r");
        assert_eq!(chat.steers.len(), 4);
        for (id, _) in chat.pending_steer_dispatches() {
            chat.mark_steer_dispatched(id);
        }
        assert!(chat.pending_steer_dispatches().is_empty());
        finish_reply(&mut chat);
        assert!(chat.waiting);
        assert_eq!(chat.submission.take().unwrap().text, "alpha");
        assert_eq!(
            chat.steers
                .iter()
                .map(|steer| steer.draft.as_str())
                .collect::<Vec<_>>(),
            [
                "/nexi-composer-second args",
                "beta",
                "/nexi-composer-third tail"
            ]
        );
        assert!(chat.steers.iter().all(|steer| !steer.dispatched));
        let pending = chat.pending_steer_dispatches();
        assert_eq!(pending.len(), 3);
        assert_eq!(pending[1].1.text, "beta");
        assert_eq!(
            chat.messages
                .iter()
                .map(|(_, text)| text.as_str())
                .collect::<Vec<_>>(),
            ["start", "done", "alpha"]
        );
    }

    #[test]
    fn finish_promotes_a_leading_skill_and_defers_the_next_one() {
        let mut chat = Chat {
            status: Some("model".into()),
            ..Default::default()
        };
        add_skill(&mut chat, "/nexi-composer-first", "First skill");
        add_skill(&mut chat, "/nexi-composer-second", "Second skill");
        chat.input(b"start\r");
        chat.submission.take();
        chat.input(b"/nexi-composer-first one\r/nexi-composer-second two\r");
        finish_reply(&mut chat);
        assert_eq!(
            chat.submission.take().unwrap().text,
            "/nexi-composer-first one"
        );
        assert_eq!(chat.steers.len(), 1);
        assert_eq!(chat.steers[0].draft, "/nexi-composer-second two");
        assert!(!chat.steers[0].dispatched);
        let mut chat = Chat {
            status: Some("model".into()),
            ..Default::default()
        };
        add_skill(&mut chat, "/nexi-composer-first", "First skill");
        chat.input(b"start\r");
        chat.submission.take();
        chat.input(b"/nexi-composer-first one\rplain follow\r");
        finish_reply(&mut chat);
        assert_eq!(
            chat.submission.take().unwrap().text,
            "/nexi-composer-first one\n\nplain follow"
        );
        assert!(chat.steers.is_empty());
        // Only the first token of a steer is inspected.
        assert!(chat.is_skill_invocation("/nexi-composer-first args"));
        assert!(chat.is_skill_invocation("/nexi-composer-first\nnext"));
        assert!(!chat.is_skill_invocation("plain\n/nexi-composer-first"));
    }

    #[test]
    fn waiting_skill_steer_check_uses_the_selected_completion() {
        let mut chat = Chat {
            status: Some("model".into()),
            waiting: true,
            ..Default::default()
        };
        add_skill(&mut chat, "/us", "Short skill");
        chat.input(b"/us");
        assert_eq!(
            chat.suggestions().map(|(name, _)| name).collect::<Vec<_>>(),
            ["/us", "/usage"]
        );
        chat.input(b"\x1b[B");
        assert_eq!(chat.selected_suggestion(), 1);
        chat.input(b"\r");
        assert!(chat.steers.is_empty());
        assert_eq!(chat.draft, "/us");
        assert!(chat.messages.is_empty());
        assert!(chat.composer_panel.is_none());
    }

    fn remove_skill(root: &Path, name: &str) {
        std::fs::remove_dir_all(root.join(".agents").join("skills").join(name)).unwrap();
    }

    fn selected_token(chat: &Chat) -> Option<String> {
        chat.suggestions()
            .nth(chat.selected_suggestion())
            .map(|(name, _)| name.to_owned())
    }

    fn wait_for_skill_scan(chat: &mut Chat, now: Instant) -> bool {
        let mut redraw = chat.tick_skills_at(now);
        let deadline = Instant::now() + Duration::from_secs(2);
        while chat.commands.refresh.job.is_some() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(2));
            redraw |= chat.tick_skills_at(now);
        }
        assert!(
            chat.commands.refresh.job.is_none(),
            "background skill scan did not finish"
        );
        redraw
    }

    #[test]
    fn skills_refresh_runs_while_idle_and_immediately_on_open() {
        let root = tempfile::tempdir().unwrap();
        let mut chat = Chat::default();
        chat.attach_skill_root(root.path());
        let now = Instant::now();
        chat.input(b"hello");
        assert!(!chat.tick_skills_at(now));
        assert_eq!(
            chat.commands.refresh.next_scan,
            Some(now + Duration::from_secs(1))
        );
        assert!(chat.commands.refresh.job.is_none());
        let wait = chat.skill_refresh_wait().unwrap();
        assert!(wait > Duration::from_millis(900) && wait <= Duration::from_secs(1));

        write_skill(root.path(), "nexi-passive-alpha", "Idle add");
        let idle = now + Duration::from_secs(1);
        assert!(wait_for_skill_scan(&mut chat, idle));
        assert_eq!(
            chat.commands.refresh.next_scan,
            Some(idle + Duration::from_secs(1))
        );
        assert!(chat.messages.is_empty());
        let (changed, model) = chat.drain_skill_notices();
        assert!(changed);
        assert_eq!(
            chat.messages,
            [('·', "Skill added: /nexi-passive-alpha".into())]
        );
        assert_eq!(
            model,
            [
                "<skill_catalog_update>\n{\"added\":[\"nexi-passive-alpha\"],\"removed\":[]}\n</skill_catalog_update>"
            ]
        );
        assert_eq!(chat.draft, "hello");

        chat.input(&[3]);
        chat.input(b"/nexi-");
        let opened = idle + Duration::from_millis(100);
        assert!(!wait_for_skill_scan(&mut chat, opened));
        assert_eq!(
            chat.commands.refresh.next_scan,
            Some(opened + Duration::from_millis(500))
        );
        assert_eq!(chat.draft, "/nexi-");
    }

    #[test]
    fn skills_refresh_uses_half_second_slash_and_one_second_idle_cadence() {
        let root = tempfile::tempdir().unwrap();
        write_skill(root.path(), "nexi-refresh-alpha", "Alpha");
        let mut chat = Chat::default();
        chat.attach_skill_root(root.path());
        chat.input(b"/nexi-refresh-");
        let now = Instant::now();
        assert!(!wait_for_skill_scan(&mut chat, now));
        assert_eq!(
            chat.commands.refresh.next_scan,
            Some(now + Duration::from_millis(500))
        );
        assert!(!chat.tick_skills_at(now + Duration::from_millis(100)));
        assert!(chat.commands.refresh.job.is_none());

        chat.input(&[3]);
        let closed = now + Duration::from_millis(100);
        assert!(!chat.tick_skills_at(closed));
        assert_eq!(
            chat.commands.refresh.next_scan,
            Some(closed + Duration::from_secs(1))
        );
        remove_skill(root.path(), "nexi-refresh-alpha");
        write_skill(root.path(), "nexi-refresh-beta", "Beta");
        let idle_due = closed + Duration::from_secs(1);
        assert!(wait_for_skill_scan(&mut chat, idle_due));
        assert!(chat.commands.entries.contains_key("/nexi-refresh-beta"));
        assert!(!chat.commands.entries.contains_key("/nexi-refresh-alpha"));
        assert_eq!(
            chat.commands.refresh.next_scan,
            Some(idle_due + Duration::from_secs(1))
        );
        assert!(!chat.tick_skills_at(idle_due + Duration::from_millis(500)));
        assert!(chat.commands.refresh.job.is_none());
    }

    #[test]
    fn skills_refresh_skips_unchanged_scans_and_pauses_while_unfocused() {
        let root = tempfile::tempdir().unwrap();
        write_skill(root.path(), "nexi-fp-alpha", "Alpha");
        let mut chat = Chat::default();
        chat.attach_skill_root(root.path());
        let now = Instant::now();
        assert!(!chat.tick_skills_at(now));
        let due = now + Duration::from_secs(1);
        assert!(!chat.tick_skills_at(due));
        // Unchanged fingerprint skips spawning a background thread.
        assert!(chat.commands.refresh.job.is_none());
        assert_eq!(
            chat.commands.refresh.next_scan,
            Some(due + Duration::from_secs(1))
        );

        // Unfocused idle sessions suppress periodic scanning and wake timer.
        chat.set_unfocused(true);
        assert!(chat.skill_refresh_wait().is_none());
        write_skill(root.path(), "nexi-fp-beta", "Beta");
        assert!(!chat.tick_skills_at(due + Duration::from_secs(10)));
        assert!(chat.commands.refresh.job.is_none());

        // Regaining focus schedules an immediate scan.
        chat.set_unfocused(false);
        assert!(chat.skill_refresh_wait().is_some());
        assert!(wait_for_skill_scan(
            &mut chat,
            Instant::now() + Duration::from_millis(10)
        ));
        assert!(chat.commands.entries.contains_key("/nexi-fp-beta"));
    }

    #[test]
    fn skill_refresh_preserves_selection_by_token_and_never_moves_the_draft() {
        let root = tempfile::tempdir().unwrap();
        for name in [
            "nexi-refresh-alpha",
            "nexi-refresh-beta",
            "nexi-refresh-gamma",
        ] {
            write_skill(root.path(), name, name);
        }
        let mut chat = Chat::default();
        chat.attach_skill_root(root.path());
        chat.input(b"/nexi-refresh-");
        assert_eq!(
            chat.suggestions().map(|(name, _)| name).collect::<Vec<_>>(),
            [
                "/nexi-refresh-alpha",
                "/nexi-refresh-beta",
                "/nexi-refresh-gamma"
            ]
        );
        chat.input(b"\x1b[B");
        assert_eq!(selected_token(&chat).as_deref(), Some("/nexi-refresh-beta"));

        let mut now = Instant::now();
        write_skill(root.path(), "nexi-refresh-aaa", "New first");
        now += Duration::from_millis(500);
        assert!(wait_for_skill_scan(&mut chat, now));
        assert_eq!(chat.draft, "/nexi-refresh-");
        assert_eq!(chat.selected_suggestion(), 2);
        assert_eq!(selected_token(&chat).as_deref(), Some("/nexi-refresh-beta"));

        remove_skill(root.path(), "nexi-refresh-beta");
        now += Duration::from_millis(500);
        assert!(wait_for_skill_scan(&mut chat, now));
        assert_eq!(
            chat.suggestions().map(|(name, _)| name).collect::<Vec<_>>(),
            [
                "/nexi-refresh-aaa",
                "/nexi-refresh-alpha",
                "/nexi-refresh-gamma"
            ]
        );
        assert_eq!(
            selected_token(&chat).as_deref(),
            Some("/nexi-refresh-gamma")
        );
        assert_eq!(chat.draft, "/nexi-refresh-");
        assert!(chat.commands.has_command("/name"));

        chat.input(&[3]);
        chat.input(b"/");
        let usage = chat
            .suggestions()
            .position(|(name, _)| name == "/usage")
            .unwrap();
        chat.menu.selected = usage;
        write_skill(root.path(), "nexi-refresh-zeta", "Later");
        now += Duration::from_millis(500);
        assert!(wait_for_skill_scan(&mut chat, now));
        assert_eq!(selected_token(&chat).as_deref(), Some("/usage"));
        assert_eq!(chat.draft, "/");
        assert!(chat.commands.has_command("/usage"));
    }

    #[test]
    fn skills_refresh_continues_passively_when_menu_is_dismissed() {
        let root = tempfile::tempdir().unwrap();
        let mut chat = Chat::default();
        chat.attach_skill_root(root.path());
        chat.input(b"/");
        let now = Instant::now();
        assert!(!wait_for_skill_scan(&mut chat, now));
        chat.input(b"\x1b");
        chat.expire_escape();
        assert!(chat.menu.dismissed);
        assert_eq!(chat.draft, "/");
        let closed = now + Duration::from_millis(100);
        assert!(!chat.tick_skills_at(closed));
        assert_eq!(
            chat.commands.refresh.next_scan,
            Some(closed + Duration::from_secs(1))
        );
        write_skill(root.path(), "nexi-passive-beta", "Passive");
        let due = closed + Duration::from_secs(1);
        assert!(wait_for_skill_scan(&mut chat, due));
        let (changed, model) = chat.drain_skill_notices();
        assert!(changed);
        assert_eq!(
            chat.messages,
            [('·', "Skill added: /nexi-passive-beta".into())]
        );
        assert_eq!(
            model,
            [
                "<skill_catalog_update>\n{\"added\":[\"nexi-passive-beta\"],\"removed\":[]}\n</skill_catalog_update>"
            ]
        );
        assert_eq!(chat.draft, "/");
        assert!(chat.history.is_empty());
        assert!(chat.submission.is_none());
        assert!(!chat.waiting);
    }

    #[test]
    fn skills_refresh_runs_through_chat_tick() {
        let root = tempfile::tempdir().unwrap();
        let mut chat = Chat::default();
        chat.attach_skill_root(root.path());
        chat.input(b"/nexi-refresh-tick");
        write_skill(root.path(), "nexi-refresh-tick", "Tick");
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline && chat.suggestions().count() == 0 {
            chat.tick();
            std::thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(
            chat.suggestions().map(|(name, _)| name).collect::<Vec<_>>(),
            ["/nexi-refresh-tick"]
        );
        assert_eq!(chat.draft, "/nexi-refresh-tick");
    }

    #[test]
    fn skills_refresh_uses_idle_cadence_when_arguments_follow_the_token() {
        let root = tempfile::tempdir().unwrap();
        let mut chat = Chat::default();
        chat.attach_skill_root(root.path());
        chat.input(b"/demo lengthy arguments that stay in the draft");
        let now = Instant::now();
        assert!(!chat.tick_skills_at(now));
        assert_eq!(
            chat.commands.refresh.next_scan,
            Some(now + Duration::from_secs(1))
        );
        write_skill(root.path(), "demo", "Demo");
        let due = now + Duration::from_secs(1);
        assert!(wait_for_skill_scan(&mut chat, due));
        assert_eq!(chat.draft, "/demo lengthy arguments that stay in the draft");
        assert!(chat.commands.entries.contains_key("/demo"));
        assert_eq!(chat.suggestions().count(), 0);
    }

    #[test]
    fn passive_skill_notices_filter_manual_only_and_leave_chat_input_alone() {
        let root = tempfile::tempdir().unwrap();
        let mut chat = Chat::default();
        chat.attach_skill_root(root.path());
        let (changed, model) = chat.drain_skill_notices();
        assert!(!changed && model.is_empty());
        assert!(chat.messages.is_empty());
        let now = Instant::now();
        assert!(!chat.tick_skills_at(now));
        write_skill(root.path(), "nexi-passive-public", "Public");
        write_manual_skill(root.path(), "nexi-passive-manual", "Manual");
        let due = now + Duration::from_secs(1);
        assert!(wait_for_skill_scan(&mut chat, due));
        let (changed, model) = chat.drain_skill_notices();
        assert!(changed);
        assert_eq!(
            chat.messages,
            [(
                '·',
                "Skills added: /nexi-passive-manual, /nexi-passive-public".into()
            )]
        );
        assert_eq!(
            model,
            [
                "<skill_catalog_update>\n{\"added\":[\"nexi-passive-public\"],\"removed\":[]}\n</skill_catalog_update>"
            ]
        );
        assert!(!model[0].contains("manual"));
        assert!(chat.draft.is_empty());
        assert!(chat.history.is_empty());
        assert!(chat.submission.is_none());
        assert!(!chat.waiting);
    }

    #[test]
    fn passive_skill_removals_map_builtin_collisions_to_the_skill_slash_token() {
        let root = tempfile::tempdir().unwrap();
        write_skill(root.path(), "name", "Collides");
        write_skill(root.path(), "nexi-passive-remove", "Remove me");
        let mut chat = Chat::default();
        chat.attach_skill_root(root.path());
        let (changed, model) = chat.drain_skill_notices();
        assert!(!changed && model.is_empty());
        assert!(chat.commands.entries.contains_key("/skill:name"));
        assert!(chat.commands.has_command("/name"));
        let now = Instant::now();
        assert!(!chat.tick_skills_at(now));
        remove_skill(root.path(), "name");
        remove_skill(root.path(), "nexi-passive-remove");
        let due = now + Duration::from_secs(1);
        assert!(wait_for_skill_scan(&mut chat, due));
        let (changed, model) = chat.drain_skill_notices();
        assert!(changed);
        assert_eq!(
            chat.messages,
            [(
                '·',
                "Skills removed: /skill:name, /nexi-passive-remove".into()
            )]
        );
        assert_eq!(
            model,
            [
                "<skill_catalog_update>\n{\"added\":[],\"removed\":[\"name\",\"nexi-passive-remove\"]}\n</skill_catalog_update>"
            ]
        );
        assert!(chat.commands.has_command("/name"));
        assert!(!chat.commands.entries.contains_key("/skill:name"));
    }

    #[test]
    fn passive_chat_notices_defer_while_streaming_and_flush_at_safe_point() {
        let root = tempfile::tempdir().unwrap();
        let mut chat = Chat {
            status: Some("model".into()),
            ..Default::default()
        };
        chat.attach_skill_root(root.path());
        let now = Instant::now();
        assert!(!chat.tick_skills_at(now));
        write_skill(root.path(), "nexi-passive-stream", "Stream");
        let due = now + Duration::from_secs(1);
        assert!(wait_for_skill_scan(&mut chat, due));
        chat.input(b"hi\r");
        chat.submission.take();
        chat.scroll.clear();
        chat.append_delta("partial");
        assert_eq!(chat.streaming, Some(1));
        let (changed, model) = chat.drain_skill_notices();
        assert!(!changed);
        assert_eq!(model.len(), 1);
        assert_eq!(chat.messages.len(), 2);
        assert_eq!(chat.streaming, Some(1));
        assert!(chat.scroll.is_empty());
        finish_reply(&mut chat);
        assert_eq!(chat.messages, [('›', "hi".into()), ('●', "done".into())]);
        let (changed, model) = chat.drain_skill_notices();
        assert!(changed && model.is_empty());
        assert_eq!(
            chat.messages.last(),
            Some(&('·', "Skill added: /nexi-passive-stream".into()))
        );
        assert!(chat.scroll.is_empty());
    }
    #[test]
    fn exact_typed_skill_wins_over_a_longer_highlighted_completion() {
        let root = tempfile::tempdir().unwrap();
        write_skill(root.path(), "nexi-refresh-exact-longer", "Longer");
        let mut chat = Chat::default();
        chat.attach_skill_root(root.path());
        chat.input(b"/nexi-refresh-exact");
        assert_eq!(
            chat.suggestions().map(|(name, _)| name).collect::<Vec<_>>(),
            ["/nexi-refresh-exact-longer"]
        );
        write_skill(root.path(), "nexi-refresh-exact", "Exact");
        let now = Instant::now();
        assert!(wait_for_skill_scan(&mut chat, now));
        assert_eq!(chat.selected_suggestion(), 0);
        assert_eq!(
            selected_token(&chat).as_deref(),
            Some("/nexi-refresh-exact")
        );
        // Intentional navigation to the longer completion still wins.
        chat.input(b"\x1b[B");
        assert_eq!(
            selected_token(&chat).as_deref(),
            Some("/nexi-refresh-exact-longer")
        );
        chat.input(b"\t");
        assert_eq!(chat.draft, "/nexi-refresh-exact-longer");
        chat.input(&[3]);
        chat.input(b"/nexi-refresh-exact");
        chat.input(b"\x1b[B");
        assert_eq!(
            selected_token(&chat).as_deref(),
            Some("/nexi-refresh-exact-longer")
        );
        chat.status = Some("model".into());
        chat.input(b"\r");
        assert_eq!(chat.submission.unwrap().text, "/nexi-refresh-exact-longer");
        assert_eq!(chat.messages.last().unwrap().0, '›');
    }

    #[test]
    fn models_and_provider_open_while_waiting_without_stopping_or_steering() {
        let mut chat = Chat {
            status: Some("model".into()),
            waiting: true,
            ..Default::default()
        };
        chat.input(b"/mo\t");
        assert_eq!(chat.draft, "/models");
        chat.input(b" query\r");
        assert!(chat.picker.is_some());
        assert_eq!(chat.picker.as_ref().unwrap().query, "query");
        assert!(chat.waiting && !chat.stop_requested);
        assert!(chat.steers.is_empty());
        chat.input(b"\x1b");
        assert!(chat.expire_escape());
        assert!(chat.picker.is_none());
        assert!(chat.waiting && !chat.stop_requested);

        chat.input(b"/provider\r");
        assert!(chat.composer_panel.is_some());
        assert!(chat.waiting && !chat.stop_requested);
        assert!(chat.steers.is_empty());
        chat.input(b"\x1b");
        assert!(chat.expire_escape());
        assert!(chat.composer_panel.is_none());
        assert_eq!(chat.draft, "/provider");
        assert!(chat.waiting && !chat.stop_requested);
    }

    #[test]
    fn effort_opens_and_reopens_while_waiting_without_stopping_or_steering() {
        use crate::chat::picker::Selection;
        use crate::config::{Config, Effort};

        let config: Config = toml::from_str(
            r#"
            default_model = "alpha/one"
            [providers.alpha]
            api = "chat-completions"
            base_url = "https://example.com/v1"
            models = ["one"]
            [providers.alpha.settings.one.thinking]
            default_effort = "low"
            efforts = ["low", "medium", "high"]
        "#,
        )
        .unwrap();

        for enter in ["\r", "\x1b[13u", "\x1b[27;1;13~"] {
            let mut chat = Chat {
                config: config.clone(),
                status: Some("model".into()),
                waiting: true,
                ..Default::default()
            };
            // Tab completion + query while waiting.
            chat.input(b"/ef\t");
            assert_eq!(chat.draft, "/effort");
            chat.input(format!(" high{enter}").as_bytes());
            assert!(chat.picker.is_some());
            assert_eq!(chat.picker.as_ref().unwrap().query, "high");
            assert!(chat.waiting && !chat.stop_requested && chat.steers.is_empty());
            chat.input(enter.as_bytes());
            assert_eq!(
                chat.selection.take(),
                Some(Selection::Effort(Some(Effort::High)))
            );
            chat.close_picker();
            assert!(chat.waiting && !chat.stop_requested && chat.steers.is_empty());

            // Direct prefix `/ef` + Enter while waiting.
            chat.input(format!("/ef{enter}").as_bytes());
            assert!(chat.picker.is_some());
            assert!(chat.waiting && !chat.stop_requested && chat.steers.is_empty());
            chat.input(b"\x1b");
            assert!(chat.expire_escape());
            assert!(chat.picker.is_none());
            assert!(chat.waiting && !chat.stop_requested);

            // Re-open with `/effort` + Enter and dismiss via Kitty Esc.
            chat.input(format!("/effort{enter}").as_bytes());
            assert!(chat.picker.is_some());
            assert!(chat.waiting && !chat.stop_requested && chat.steers.is_empty());
            chat.input(b"\x1b[27u");
            assert!(chat.picker.is_none());
            assert!(chat.waiting && !chat.stop_requested && chat.steers.is_empty());
        }
    }

    #[test]
    fn escape_during_idle_compaction_requests_stop_and_finish_clears_state() {
        let mut chat = Chat {
            status: Some("model".into()),
            waiting: false,
            compacting: true,
            ..Default::default()
        };
        chat.progress(crate::llm::Progress::Compacted {
            before: 10_000,
            after: 2_000,
            post_turn: false,
            manual: false,
        });
        chat.compacting = true;
        chat.input(b"\x1b");
        assert!(chat.expire_escape());
        assert!(chat.stop_requested);
        chat.finish_compaction(false, Err(anyhow::anyhow!("Stopped by user")));
        assert!(!chat.compacting);
        assert!(!chat.stopping);
        assert_eq!(chat.messages.last().unwrap().1, "Stopped by user");
        // A later failed turn must not roll back the cleared checkpoint notice.
        chat.progress(crate::llm::Progress::CompactionRolledBack);
        assert!(
            chat.messages
                .iter()
                .any(|(_, text)| text.contains("compacted automatically"))
        );
    }

    #[test]
    fn message_during_compaction_waits_instead_of_stopping_it() {
        let mut chat = Chat {
            status: Some("model".into()),
            compacting: true,
            ..Chat::default()
        };
        chat.input(b"hello\r");
        assert!(chat.compacting && chat.submission.is_none());
        assert_eq!(chat.steers.len(), 1);
        assert!(chat.pending_steer_dispatches().is_empty());
        chat.finish_compaction(true, Ok(true));
        assert_eq!(chat.submission.take().unwrap().text, "hello");
        assert!(chat.waiting && chat.steers.is_empty());
    }

    #[test]
    fn manual_compaction_messages_and_busy_guard() {
        let mut chat = Chat {
            status: Some("model".into()),
            compacting: true,
            ..Default::default()
        };

        // Invoking /compact while already compacting must not queue a second action.
        chat.input(b"/compact\r");
        assert!(chat.session_action.is_none());
        assert!(chat.draft.is_empty());

        chat.progress(crate::llm::Progress::Compacted {
            before: 12_000,
            after: 2_000,
            post_turn: false,
            manual: true,
        });
        assert!(!chat.compacting);
        assert_eq!(
            chat.messages.last().unwrap(),
            &('·', "Context compacted · 12K → ~2K tokens".to_owned())
        );

        // Manual compaction is not tied to a turn rollback.
        chat.progress(crate::llm::Progress::CompactionRolledBack);
        assert!(
            chat.messages
                .iter()
                .any(|(_, text)| text == "Context compacted · 12K → ~2K tokens")
        );

        chat.finish_compaction(true, Ok(false));
        assert_eq!(chat.messages.last().unwrap().1, "Nothing to compact.");

        chat.finish_compaction(true, Err(anyhow::anyhow!("boom")));
        assert_eq!(
            chat.messages.last().unwrap().1,
            "Could not compact context: boom"
        );
    }
}
