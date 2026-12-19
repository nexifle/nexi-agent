//! One registry for command discovery, completion, highlighting and dispatch.
use super::{Chat, ComposerPanel, SessionAction};
use std::collections::BTreeMap;
use std::ops::Range;

struct Entry {
    description: String,
    run: fn(&mut Chat),
}

pub struct Registry(BTreeMap<String, Entry>);

impl Default for Registry {
    fn default() -> Self {
        let mut commands = Self(BTreeMap::new());
        commands.register(
            "/effort",
            "Adjust thinking effort for the active model",
            Chat::open_effort,
        );
        commands.register("/models", "Choose and remember a model", Chat::open_models);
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
            chat.session_action = Some(SessionAction::Compact);
        });
        commands.register("/exit", "Exit Nexi", |chat| {
            chat.session_action = Some(SessionAction::Exit);
        });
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
            let query = chat
                .draft
                .trim_start()
                .split_once(char::is_whitespace)
                .map_or("", |(_, rest)| rest.trim())
                .replace('\n', " ");
            let context = chat.config.setting_context(chat.model_override.as_deref());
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

impl Registry {
    // A new command cannot shadow an existing one or inject terminal escapes.
    pub fn register(&mut self, name: &str, description: &str, run: fn(&mut Chat)) -> bool {
        if !name.starts_with('/')
            || name.len() == 1
            || name.chars().any(|c| c.is_whitespace() || c.is_control())
            || self.0.contains_key(name)
        {
            return false;
        }
        let description = super::clean(description).replace('\n', " ");
        self.0.insert(name.to_owned(), Entry { description, run });
        true
    }
}

#[derive(Default)]
pub(super) struct Menu {
    pub(super) selected: usize,
    pub(super) dismissed: bool,
}

impl Chat {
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
        self.commands.0.get(token)?;
        let start = self.draft.len() - self.draft.trim_start().len();
        Some(start..start + token.len())
    }

    pub fn suggestions(&self) -> impl Iterator<Item = (&str, &str)> {
        let prefix = self.draft.trim_start();
        let active = !self.menu.dismissed
            && self.composer_panel.is_none()
            && self.cursor == self.draft.len()
            && prefix.starts_with('/');
        self.commands
            .0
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
        let Some(name) = self
            .suggestions()
            .nth(self.menu.selected)
            .map(|(name, _)| name.to_owned())
        else {
            return;
        };
        let prefix = self.draft.trim_start();
        if name != prefix {
            self.edit(self.cursor..self.cursor, &name[prefix.len()..]);
        }
        self.menu.dismissed = true;
    }

    pub(super) fn slash(&mut self) {
        self.complete_slash();
        let Some(token) = self.slash_token() else {
            return;
        };
        if let Some(entry) = self.commands.0.get(token) {
            (entry.run)(self);
        } else {
            self.messages
                .push(('!', format!("Unknown command: {token}")));
            self.scroll.push(super::Scroll::Bottom);
            self.draft.clear();
            self.cursor = 0;
            self.attachments.clear();
        }
        self.menu.dismissed = true;
        self.undo = super::History::default();
        self.redo = super::History::default();
        self.typing = false;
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

    fn approval_view(now: std::time::Instant) -> crate::chat::mcp::ApprovalView {
        crate::chat::mcp::ApprovalView {
            id: 7,
            server: "docs".into(),
            tool: "search".into(),
            alias: "mcp__docs__abc".into(),
            destination: "https://docs.example.org/mcp".into(),
            generation: 3,
            arguments: "{\"q\":\"x\"}".into(),
            deadline: now + std::time::Duration::from_secs(30),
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
        draft.auth = DraftAuth::Stored;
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

    #[test]
    fn approval_view_waits_for_focus_and_never_decides_twice() {
        use crate::chat::mcp::tests::FakeMcp;
        let backend = FakeMcp::new();
        backend.set_approval(Some(approval_view(std::time::Instant::now())));
        let mut chat = Chat::default();
        chat.attach_mcp_backend(backend.clone());
        assert!(chat.mcp_busy());
        assert!(chat.tick());
        assert_eq!(
            chat.composer_panel
                .as_ref()
                .and_then(ComposerPanel::approval_id),
            Some(7)
        );
        assert!(!chat.tick());
        // Revoked or expired elsewhere: the stale view closes, no second decision.
        backend.set_approval(None);
        assert!(chat.tick());
        assert!(!chat.has_composer_panel());
        assert!(!chat.mcp_busy());
        assert!(backend.state.lock().unwrap().decisions.is_empty());
    }

    #[test]
    fn approval_does_not_steal_focus_from_another_panel() {
        use crate::chat::mcp::tests::FakeMcp;
        let backend = FakeMcp::new();
        let mut chat = Chat {
            config_path: "/tmp/mcp-test-config.toml".into(),
            ..Default::default()
        };
        chat.attach_mcp_backend(backend.clone());
        chat.input(b"/config\r");
        assert!(matches!(
            chat.composer_panel,
            Some(ComposerPanel::Config(_))
        ));
        backend.set_approval(Some(approval_view(std::time::Instant::now())));
        chat.tick();
        assert!(matches!(
            chat.composer_panel,
            Some(ComposerPanel::Config(_))
        ));
        chat.composer_panel = None;
        assert!(chat.tick());
        assert_eq!(
            chat.composer_panel
                .as_ref()
                .and_then(ComposerPanel::approval_id),
            Some(7)
        );
    }
}
