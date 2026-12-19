//! `/mcp` composer panel: server list, editor, confirmations and the
//! single-use approval view.
//!
//! The panel owns only presentation and navigation. Every read and write goes
//! through [`McpBackend`], so validation, serialized commits, discovery and
//! approval decisions stay with the runtime manager. Rendered lines are
//! background-free and reset with [`super::RESET`] to keep the composer tint.

use super::components::{Confirm, Key, KeyParser, Row, SecretInput, Select, TextInput};
use super::{DANGER, PanelOutcome, PanelScrollbar, TITLE, muted, provider, styled};
use crate::chat::clean;
use crate::chat::mcp::{
    ApprovalView, DeepLink, DraftAuth, DraftField, DraftSession, LoginMode, McpDraft, McpHandle,
    Protocol, SaveError, ServerState, ServerSummary, Transport,
};
use crate::view::ACCENT;
use std::fmt;
use std::time::Instant;

const UNBOUNDED_ROWS: usize = usize::MAX;
const DEFAULT_WIDTH: usize = 80;

/// Editor page sequence for a draft, in display order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Step {
    Name,
    Transport,
    Command,
    Args,
    Env,
    Url,
    Auth,
    AuthSource,
    AuthClientId,
    Options,
    StartupTimeout,
    CallTimeout,
    Protocol,
    ToolFilter,
    Tools,
    Review,
}

impl Step {
    fn label(self) -> &'static str {
        match self {
            Self::Name => "Name",
            Self::Transport => "Transport",
            Self::Command => "Program",
            Self::Args => "Arguments",
            Self::Env => "Environment",
            Self::Url => "URL",
            Self::Auth => "Authentication",
            Self::AuthSource => "Token environment variable",
            Self::AuthClientId => "OAuth client ID",
            Self::Options => "Options",
            Self::StartupTimeout => "Startup timeout",
            Self::CallTimeout => "Call timeout",
            Self::Protocol => "Protocol",
            Self::ToolFilter => "Tool filter",
            Self::Tools => "Allowed tools",
            Self::Review => "Review",
        }
    }
}

/// A confirmation that names the affected server and defaults to Cancel.
#[derive(Clone, Debug, PartialEq, Eq)]
enum ConfirmAction {
    Remove(String),
    Disable(String),
    Connect(String),
    Test(String),
    Login(String),
    Logout(String),
    DiscardEditor,
    SwitchTransport(Transport),
    Conflict,
}

impl ConfirmAction {
    fn prompt(&self) -> String {
        match self {
            Self::Remove(name) => format!("Remove server \"{name}\"?"),
            Self::Disable(name) => format!("Disable server \"{name}\"?"),
            Self::Connect(name) => format!("Connect and trust server \"{name}\"?"),
            Self::Test(name) => format!("Test server \"{name}\"?"),
            Self::Login(name) => {
                format!("Sign in to \"{name}\" through the browser?")
            }
            Self::Logout(name) => format!(
                "Sign out of \"{name}\"? Saved credentials for this server will be removed."
            ),
            Self::DiscardEditor => "Discard unsaved changes?".to_owned(),
            Self::SwitchTransport(Transport::Stdio) => {
                "Switch to stdio? URL and authentication will be cleared.".to_owned()
            }
            Self::SwitchTransport(Transport::Http) => {
                "Switch to http? Program, arguments and environment will be cleared.".to_owned()
            }
            Self::Conflict => "mcp.toml changed on disk. Your draft is kept.".to_owned(),
        }
    }

    fn confirm_label(&self) -> &'static str {
        match self {
            Self::Remove(_) => "Remove",
            Self::Disable(_) => "Disable",
            Self::Connect(_) => "Connect",
            Self::Test(_) => "Test",
            Self::Login(_) => "Sign in",
            Self::Logout(_) => "Sign out",
            Self::DiscardEditor | Self::SwitchTransport(_) => "Continue",
            Self::Conflict => "Reload from file",
        }
    }

    /// Existing server addressed by this confirmation, if any.
    fn server(&self) -> Option<&str> {
        match self {
            Self::Remove(name)
            | Self::Disable(name)
            | Self::Connect(name)
            | Self::Test(name)
            | Self::Login(name)
            | Self::Logout(name) => Some(name),
            _ => None,
        }
    }
}

/// Result of one background backend operation.
enum TaskDone {
    Saved {
        name: String,
        draft: Box<McpDraft>,
        result: Result<(), SaveError>,
    },
    Enabled {
        name: String,
        enabled: bool,
        result: Result<(), String>,
    },
    Removed {
        name: String,
        result: Result<(), String>,
    },
    Reloaded(Result<(), String>),
    Connected {
        name: String,
        result: Result<(), String>,
    },
    Tested {
        name: String,
        result: Result<(), String>,
    },
    LoggedIn {
        name: String,
        result: Result<(), String>,
    },
    ChildLoggedIn {
        name: String,
        child: String,
        result: Result<(), String>,
    },
    LoggedOut {
        name: String,
        result: Result<(), String>,
    },
}

/// One editor in progress: the draft session plus the focused page and inline
/// input state.
struct Editor {
    session: DraftSession,
    step: Step,
    input: TextInput,
    /// List selection on the current multi-row page (args, env, tools, options).
    list: Select,
    /// Editing an existing list entry (`Some(index)`) or appending a new one.
    editing: Option<usize>,
    /// Inline entry input is focused on a list page.
    entry_input: bool,
    dirty: bool,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Page {
    List,
    Actions,
    Editor,
    Confirm,
    Login,
}

/// UI state of a native sign-in. Secrets live only in [`SecretInput`], never
/// in the draft, the status line or any rendered row.
enum LoginPage {
    /// HTTP `Auth::Stored`: masked token entry.
    Token {
        name: String,
        reviewed: McpDraft,
        secret: SecretInput,
    },
    /// stdio `@stored` with several children: pick which one to set.
    ChooseChild {
        name: String,
        reviewed: McpDraft,
        children: Vec<String>,
        list: Select,
    },
    /// stdio `@stored`: masked secret entry for one child variable.
    ChildToken {
        name: String,
        reviewed: McpDraft,
        child: String,
        secret: SecretInput,
    },
    /// HTTP `Auth::OAuth`: background browser sign-in with URL fallback.
    OAuth {
        name: String,
        url: Option<String>,
        lines: Vec<String>,
        started: bool,
    },
}

impl fmt::Debug for LoginPage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Token { name, .. } => f.debug_struct("Token").field("name", name).finish(),
            Self::ChooseChild { name, .. } => {
                f.debug_struct("ChooseChild").field("name", name).finish()
            }
            Self::ChildToken { name, child, .. } => f
                .debug_struct("ChildToken")
                .field("name", name)
                .field("child", child)
                .finish(),
            Self::OAuth { name, .. } => f.debug_struct("OAuth").field("name", name).finish(),
        }
    }
}

/// Interactive `/mcp` composer panel.
pub struct McpPanel {
    backend: McpHandle,
    parser: KeyParser,
    pages: Vec<Page>,
    servers: Vec<ServerSummary>,
    revision: u64,
    list: Select,
    actions: Select,
    confirm: Option<ConfirmAction>,
    confirm_select: Confirm,
    confirm_details: Vec<String>,
    /// Server name and exact draft the open confirmation was reviewed against.
    confirm_draft: Option<(String, McpDraft)>,
    detail: Option<String>,
    editor: Option<Editor>,
    login: Option<LoginPage>,
    status: Option<String>,
    /// Exact status text that is an error and renders in DANGER.
    error_status: Option<String>,
    mcp_change: bool,
    was_busy: bool,
    worker: Option<std::sync::mpsc::Receiver<TaskDone>>,
    rows: usize,
    max_height: Option<usize>,
    top: usize,
    viewport_height: usize,
    scroll: usize,
    last_width: usize,
}

impl fmt::Debug for McpPanel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("McpPanel")
            .field("page", &self.pages.last())
            .field("servers", &self.servers.len())
            .finish_non_exhaustive()
    }
}

impl McpPanel {
    /// Open the panel for a deep link. Invalid targets stay on the list with an
    /// inline error rather than closing the panel or writing anything.
    pub fn open(backend: McpHandle, link: DeepLink) -> Self {
        let mut panel = Self {
            revision: backend.revision(),
            servers: backend.servers(),
            backend,
            parser: KeyParser::new(),
            pages: vec![Page::List],
            list: Select::default(),
            actions: Select::default(),
            confirm: None,
            confirm_select: Confirm::new(),
            confirm_details: Vec::new(),
            confirm_draft: None,
            detail: None,
            editor: None,
            login: None,
            status: None,
            error_status: None,
            mcp_change: false,
            was_busy: false,
            worker: None,
            rows: UNBOUNDED_ROWS,
            max_height: None,
            top: 0,
            viewport_height: usize::MAX,
            scroll: 0,
            last_width: DEFAULT_WIDTH,
        };
        panel.rebuild_list();
        panel.apply_link(link);
        panel
    }

    pub fn set_backspace_is_bs(&mut self, value: bool) {
        self.parser.set_backspace_is_bs(value);
    }

    pub fn set_rows(&mut self, rows: usize) {
        self.rows = rows.max(1);
        self.max_height = None;
    }

    pub fn set_max_height(&mut self, max_height: usize) {
        self.max_height = Some(max_height.max(1));
    }

    pub fn set_bounds(&mut self, top: usize, height: usize, scroll: usize, width: usize) {
        self.top = top;
        self.viewport_height = height;
        self.scroll = scroll;
        self.last_width = width;
    }
}

impl McpPanel {
    fn apply_link(&mut self, link: DeepLink) {
        match link {
            DeepLink::List => {}
            DeepLink::Add { name } => {
                self.open_editor(None, name, false);
            }
            DeepLink::Edit(name) => {
                self.open_editor(Some(&name), None, false);
            }
            DeepLink::Auth(name) => {
                self.open_editor(Some(&name), None, true);
            }
            DeepLink::Login(name) => self.start_login(&name),
            DeepLink::Logout(name) => self.start_logout(&name),
            DeepLink::Enable(name) => {
                let backend = self.backend.clone();
                let task_name = name.clone();
                self.spawn_task(&format!("Enabling {name}…"), move || TaskDone::Enabled {
                    name: task_name.clone(),
                    enabled: true,
                    result: backend.set_enabled(&task_name, true),
                });
            }
            DeepLink::Disable(name) => self.confirm(ConfirmAction::Disable(name)),
            DeepLink::Remove(name) => self.confirm(ConfirmAction::Remove(name)),
            DeepLink::Test(name) => self.confirm(ConfirmAction::Test(name)),
            DeepLink::Reload => self.spawn_reload(),
        }
    }

    fn status_is_error(&self) -> bool {
        self.status
            .as_ref()
            .is_some_and(|status| self.error_status.as_deref() == Some(status.as_str()))
    }

    fn set_error_status(&mut self, message: impl Into<String>) {
        let message = message.into();
        self.error_status = Some(message.clone());
        self.status = Some(message);
    }

    fn report(&mut self, result: Result<(), String>, ok: &str) {
        match result {
            Ok(()) => self.status = Some(ok.to_owned()),
            Err(message) => self.set_error_status(clean(&message).replace('\n', " ")),
        }
    }

    /// Mark a committed configuration change and re-read the server list.
    fn changed(&mut self) {
        self.mcp_change = true;
        self.revision = self.backend.revision();
        self.servers = self.backend.servers();
        self.rebuild_list();
    }

    fn spawn_task(
        &mut self,
        status: &str,
        task: impl FnOnce() -> TaskDone + Send + 'static,
    ) -> bool {
        if self.worker.is_some() {
            self.status = Some("Wait for the current operation to finish.".to_owned());
            return false;
        }
        let (sender, receiver) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = sender.send(task());
        });
        self.worker = Some(receiver);
        self.status = Some(status.to_owned());
        true
    }

    fn spawn_reload(&mut self) {
        let backend = self.backend.clone();
        self.spawn_task("Reloading mcp.toml…", move || {
            TaskDone::Reloaded(backend.reload())
        });
    }

    fn spawn_connect(&mut self, name: &str) {
        let backend = self.backend.clone();
        let name = name.to_owned();
        let task_name = name.clone();
        self.spawn_task(&format!("Connecting {name}…"), move || {
            TaskDone::Connected {
                name: task_name.clone(),
                result: backend.connect(&task_name),
            }
        });
    }

    fn spawn_test(&mut self, name: &str) {
        let backend = self.backend.clone();
        let name = name.to_owned();
        let task_name = name.clone();
        self.spawn_task(&format!("Testing {name}…"), move || TaskDone::Tested {
            name: task_name.clone(),
            result: backend.test(&task_name),
        });
    }

    fn spawn_enable(&mut self, name: &str, enabled: bool) {
        let backend = self.backend.clone();
        let name = name.to_owned();
        let task_name = name.clone();
        let verb = if enabled { "Enabling" } else { "Disabling" };
        self.spawn_task(&format!("{verb} {name}…"), move || TaskDone::Enabled {
            name: task_name.clone(),
            enabled,
            result: backend.set_enabled(&task_name, enabled),
        });
    }

    fn spawn_remove(&mut self, name: &str) {
        let backend = self.backend.clone();
        let name = name.to_owned();
        let task_name = name.clone();
        self.spawn_task(&format!("Removing {name}…"), move || TaskDone::Removed {
            name: task_name.clone(),
            result: backend.remove(&task_name),
        });
    }

    fn spawn_save(&mut self, session: DraftSession) {
        let backend = self.backend.clone();
        let name = session.draft.name.clone();
        let task_name = name.clone();
        let saved_draft = session.draft.clone();
        self.spawn_task("Saving…", move || TaskDone::Saved {
            name: task_name,
            draft: Box::new(saved_draft),
            result: backend.save(&session),
        });
        if self.worker.is_some() {
            self.status = Some(format!("Saving {name}…"));
        }
    }

    /// Store a masked bearer token for HTTP `Auth::Stored`.
    fn spawn_login_stored(&mut self, name: String, token: String) {
        let backend = self.backend.clone();
        let task_name = name.clone();
        self.spawn_task(&format!("Signing in to {name}…"), move || {
            TaskDone::LoggedIn {
                name: task_name.clone(),
                result: backend.login_stored(&task_name, token),
            }
        });
    }
    fn spawn_login_child(&mut self, name: &str, child: &str, token: String) {
        let backend = self.backend.clone();
        let task_name = name.to_owned();
        let task_child = child.to_owned();
        self.spawn_task(
            &format!("Saving credential for {child} on {name}…"),
            move || TaskDone::ChildLoggedIn {
                name: task_name.clone(),
                child: task_child.clone(),
                result: backend.login_child(&task_name, &task_child, token),
            },
        );
    }

    fn spawn_logout(&mut self, name: &str) {
        let backend = self.backend.clone();
        let task_name = name.to_owned();
        self.spawn_task(&format!("Signing out of {name}…"), move || {
            TaskDone::LoggedOut {
                name: task_name.clone(),
                result: backend.logout(&task_name),
            }
        });
    }

    fn confirm(&mut self, action: ConfirmAction) {
        let mut details = Vec::new();
        let mut reviewed = None;
        if let Some(name) = action.server() {
            match self.backend.draft(Some(name)) {
                Ok(session) => {
                    details = review_details(&session.draft);
                    if let Some(hint) = next_step_hint(&session.draft) {
                        details.push(hint);
                    }
                    reviewed = Some((name.to_owned(), session.draft));
                }
                Err(message) => {
                    self.set_error_status(clean(&message).replace('\n', " "));
                    return;
                }
            }
        }
        self.confirm = Some(action);
        self.confirm_details = details;
        self.confirm_draft = reviewed;
        self.confirm_select = Confirm::new();
        self.pages.push(Page::Confirm);
    }

    fn rebuild_list(&mut self) {
        let previous = self.list.selected_row().map(|row| row.label.clone());
        let mut rows: Vec<Row> = self
            .servers
            .iter()
            .map(|server| {
                Row::new(server.name.clone())
                    .with_note(clean(&server.list_note()).replace('\n', " "))
            })
            .collect();
        rows.push(Row::new("Reload configuration").with_note("mcp.toml"));
        rows.push(Row::new("Add server"));
        self.list = Select::new(rows);
        if let Some(label) = previous
            && let Some(index) = self.list.rows.iter().position(|row| row.label == label)
        {
            self.list.selected = index;
        }
    }
}

impl Editor {
    fn new(session: DraftSession, step: Step) -> Self {
        let mut editor = Self {
            session,
            step,
            input: TextInput::new(),
            list: Select::default(),
            editing: None,
            entry_input: false,
            dirty: false,
        };
        editor.enter_step();
        editor
    }

    fn draft_mut(&mut self) -> &mut McpDraft {
        self.dirty = true;
        &mut self.session.draft
    }

    fn main_steps(transport: Transport) -> Vec<Step> {
        match transport {
            Transport::Stdio => vec![
                Step::Name,
                Step::Transport,
                Step::Command,
                Step::Args,
                Step::Env,
                Step::Options,
                Step::Review,
            ],
            Transport::Http => vec![
                Step::Name,
                Step::Transport,
                Step::Url,
                Step::Auth,
                Step::Options,
                Step::Review,
            ],
        }
    }

    fn position(&self) -> Option<(usize, usize)> {
        let steps = Self::main_steps(self.session.draft.transport);
        let index = steps.iter().position(|step| *step == self.step)?;
        Some((index + 1, steps.len()))
    }

    /// Populate the inline input and list rows for the current step.
    fn enter_step(&mut self) {
        self.entry_input = false;
        self.editing = None;
        // A new step starts at its own first row: several list steps share
        // labels such as `Continue`, so the previous page's selection must
        // not carry over into the next one. In-step rebuilds keep the cursor.
        self.list = Select::default();
        let draft = &self.session.draft;
        match self.step {
            Step::Name => self.input.set(draft.name.clone()),
            Step::Command => self.input.set(draft.command.clone()),
            Step::Url => self.input.set(draft.url.clone()),
            Step::StartupTimeout => self.input.set(draft.startup_timeout_ms.clone()),
            Step::CallTimeout => self.input.set(draft.call_timeout_ms.clone()),
            Step::AuthSource => self.input.set(match &draft.auth {
                DraftAuth::BearerEnv(source) => source.clone(),
                _ => String::new(),
            }),
            Step::AuthClientId => self.input.set(match &draft.auth {
                DraftAuth::OAuth { client_id } => client_id.clone(),
                _ => String::new(),
            }),
            Step::Args | Step::Env | Step::Tools => self.input.clear(),
            _ => {}
        }
        self.rebuild_rows();
    }
}

impl Editor {
    fn rebuild_rows(&mut self) {
        let previous = self.list.selected_row().map(|row| row.label.clone());
        let draft = &self.session.draft;
        let rows: Vec<Row> = match self.step {
            Step::Transport => vec![
                Row::new(Transport::Stdio.label()).with_note("Run a local program"),
                Row::new(Transport::Http.label()).with_note("Connect to a URL"),
            ],
            Step::Auth => vec![
                Row::new(DraftAuth::None.label()).with_note("Anonymous access"),
                Row::new("Bearer token from environment")
                    .with_note("Read a token from a parent environment variable"),
                Row::new(DraftAuth::Stored.label())
                    .with_note("Sign in with a token kept in the OS keyring"),
                Row::new("OAuth (browser)").with_note("Sign in through the browser"),
            ],
            Step::Protocol => Protocol::ALL
                .iter()
                .map(|protocol| Row::new(protocol.label()).with_note(protocol.description()))
                .collect(),
            Step::ToolFilter => vec![
                Row::new("All eligible tools"),
                Row::new("Only selected tools"),
            ],
            Step::Options => vec![
                Row::new("Enabled").with_note(if draft.enabled { "on" } else { "off" }),
                Row::new("Protocol").with_note(draft.protocol.label()),
                Row::new("Startup timeout").with_note(format!("{} ms", draft.startup_timeout_ms)),
                Row::new("Call timeout").with_note(format!("{} ms", draft.call_timeout_ms)),
                Row::new("Tool filter").with_note(if draft.allow_all_tools {
                    "all eligible tools".to_owned()
                } else {
                    format!("{} selected", draft.allow_tools.len())
                }),
                Row::new("Continue"),
            ],
            Step::Args => {
                let mut rows: Vec<Row> =
                    draft.args.iter().map(|arg| Row::new(clean(arg))).collect();
                rows.push(Row::new("+ Add argument"));
                rows.push(Row::new("Continue"));
                rows
            }
            Step::Env => {
                let mut rows: Vec<Row> = draft
                    .env
                    .iter()
                    .map(|(child, source)| {
                        if crate::mcp::store::is_stored_env_source(source) {
                            Row::new(format!("{child} ← stored credential"))
                        } else {
                            Row::new(format!("{child}={source}"))
                        }
                    })
                    .collect();
                rows.push(Row::new("+ Add mapping").with_note("CHILD=SOURCE or CHILD=@stored"));
                rows.push(Row::new("Continue"));
                rows
            }
            Step::Tools => {
                let mut rows: Vec<Row> = draft
                    .allow_tools
                    .iter()
                    .map(|tool| Row::new(clean(tool)))
                    .collect();
                rows.push(Row::new("+ Add tool"));
                rows.push(Row::new("Continue"));
                rows
            }
            Step::Review => vec![
                Row::new("Save server").with_note(self.session.draft.name.clone()),
                Row::new("Cancel"),
            ],
            _ => Vec::new(),
        };
        self.list = Select::new(rows);
        match self.step {
            Step::Transport => {
                self.list.selected = usize::from(self.session.draft.transport == Transport::Http);
            }
            Step::Auth => {
                self.list.selected = match self.session.draft.auth {
                    DraftAuth::None => 0,
                    DraftAuth::BearerEnv(_) => 1,
                    DraftAuth::Stored => 2,
                    DraftAuth::OAuth { .. } => 3,
                };
            }
            Step::Protocol => {
                self.list.selected = Protocol::ALL
                    .iter()
                    .position(|protocol| *protocol == self.session.draft.protocol)
                    .unwrap_or(0);
            }
            Step::ToolFilter => {
                self.list.selected = usize::from(!self.session.draft.allow_all_tools);
            }
            _ => {
                if let Some(label) = previous
                    && let Some(index) = self.list.rows.iter().position(|row| row.label == label)
                {
                    self.list.selected = index;
                }
            }
        }
    }
}

impl McpPanel {
    fn open_editor(&mut self, name: Option<&str>, prefill: Option<String>, auth_only: bool) {
        match self.backend.draft(name) {
            Ok(mut session) => {
                if let Some(prefill) = prefill {
                    session.draft.name = prefill;
                    session.existing = false;
                }
                let step = if auth_only {
                    if session.draft.transport == Transport::Http {
                        Step::Auth
                    } else {
                        Step::Env
                    }
                } else {
                    Step::Name
                };
                self.editor = Some(Editor::new(session, step));
                self.detail = None;
                self.pages.push(Page::Editor);
                self.status = None;
            }
            Err(message) => self.set_error_status(clean(&message).replace('\n', " ")),
        }
    }

    fn open_actions(&mut self, name: &str) {
        if let Err(message) = self.backend.draft(Some(name)) {
            self.set_error_status(clean(&message).replace('\n', " "));
            return;
        }
        self.detail = Some(name.to_owned());
        self.login = None;
        self.rebuild_actions();
        self.pages.push(Page::Actions);
        self.status = None;
    }

    fn rebuild_actions(&mut self) {
        let previous = self.actions.selected_row().map(|row| row.label.clone());
        let Some(server) = self
            .detail
            .as_deref()
            .and_then(|name| self.servers.iter().find(|server| server.name == name))
        else {
            self.actions = Select::new(Vec::new());
            return;
        };
        let mut rows = vec![
            Row::new("Connect").with_note("Trust and discover tools"),
            Row::new("Test configuration"),
            Row::new("Edit"),
        ];
        if server.transport == Transport::Http {
            rows.push(Row::new("Edit authentication").with_note(clean(&server.auth)));
        }
        if server.login_mode.needs_login() {
            let signed_in = server.login.signed_in();
            let label = if signed_in {
                "Sign in again"
            } else {
                "Sign in"
            };
            let state_note = server.login.label();
            let method = server.login_mode.method_label();
            let note = if state_note.is_empty() {
                method
            } else {
                format!("{state_note} · {method}")
            };
            rows.push(Row::new(label).with_note(clean(&note).replace('\n', " ")));
            if signed_in {
                rows.push(Row::new("Sign out").with_note("Remove saved credentials"));
            }
        }
        let disabled = matches!(server.state, ServerState::Disabled);
        rows.push(Row::new(if disabled { "Enable" } else { "Disable" }));
        rows.push(Row::new("Remove"));
        rows.push(Row::new("Back"));
        self.actions = Select::new(rows);
        if let Some(label) = previous
            && let Some(index) = self.actions.rows.iter().position(|row| row.label == label)
        {
            self.actions.selected = index;
        }
    }
}

impl McpPanel {
    pub fn escape_pending(&self) -> bool {
        self.parser.escape_pending()
    }

    pub fn input_bytes(&mut self, bytes: &[u8]) -> (PanelOutcome, usize) {
        for (index, byte) in bytes.iter().enumerate() {
            let keys = self.parser.push(std::slice::from_ref(byte));
            let outcome = self.handle_keys(&keys);
            if outcome != PanelOutcome::Open {
                return (outcome, index + 1);
            }
        }
        (PanelOutcome::Open, bytes.len())
    }

    pub fn expire_escape(&mut self) -> (PanelOutcome, bool) {
        if !self.parser.escape_pending() {
            return (PanelOutcome::Open, false);
        }
        let keys = self.parser.flush();
        (self.handle_keys(&keys), !keys.is_empty())
    }

    /// Redraw when a background task finished or the backend changed.
    pub fn poll(&mut self) -> bool {
        let mut redraw = false;
        let received = match &self.worker {
            Some(receiver) => match receiver.try_recv() {
                Ok(done) => Some(Some(done)),
                Err(std::sync::mpsc::TryRecvError::Empty) => None,
                Err(std::sync::mpsc::TryRecvError::Disconnected) => Some(None),
            },
            None => None,
        };
        match received {
            Some(Some(done)) => {
                self.worker = None;
                self.apply_done(done);
                redraw = true;
            }
            Some(None) => {
                self.worker = None;
                self.set_error_status("The operation did not complete.");
                redraw = true;
            }
            None => {}
        }
        let revision = self.backend.revision();
        let busy = self.backend.busy();
        redraw |= busy != self.was_busy;
        self.was_busy = busy;
        if revision != self.revision {
            self.refresh_only();
            redraw = true;
        }
        redraw |= self.poll_login();
        redraw
    }

    pub fn busy(&self) -> bool {
        self.backend.busy() || self.worker.is_some()
    }

    /// True once after a committed save, enable/disable, remove or reload.
    pub fn take_mcp_change(&mut self) -> bool {
        std::mem::take(&mut self.mcp_change)
    }

    fn handle_keys(&mut self, keys: &[Key]) -> PanelOutcome {
        for &key in keys {
            let outcome = match self.pages.last().copied().unwrap_or(Page::List) {
                Page::List => self.handle_list_key(key),
                Page::Actions => self.handle_actions_key(key),
                Page::Editor => self.handle_editor_key(key),
                Page::Confirm => self.handle_confirm_key(key),
                Page::Login => self.login_key(key),
            };
            if outcome != PanelOutcome::Open {
                return outcome;
            }
        }
        PanelOutcome::Open
    }
}

const LIST_VISIBLE: usize = 8;

impl McpPanel {
    fn pop(&mut self) -> bool {
        if self.pages.len() <= 1 {
            false
        } else {
            self.pages.pop();
            true
        }
    }

    fn handle_list_key(&mut self, key: Key) -> PanelOutcome {
        match key {
            Key::Up | Key::MouseWheelUp => self.list.up(LIST_VISIBLE),
            Key::Down | Key::MouseWheelDown => self.list.down(LIST_VISIBLE),
            Key::Home => self.list.home(),
            Key::End => self.list.end(LIST_VISIBLE),
            Key::PageUp => self.list.page(-1, LIST_VISIBLE),
            Key::PageDown => self.list.page(1, LIST_VISIBLE),
            Key::Enter => {
                let Some(row) = self.list.selected_row() else {
                    return PanelOutcome::Open;
                };
                let label = row.label.clone();
                match label.as_str() {
                    "Add server" => self.open_editor(None, None, false),
                    "Reload configuration" => self.spawn_reload(),
                    _ => self.open_actions(&label),
                }
            }
            Key::Click { row, .. } => {
                if let Some(index) = self.click_row(row)
                    && index < self.list.len()
                {
                    self.list.click(index, LIST_VISIBLE);
                }
            }
            Key::Esc | Key::CtrlC => return PanelOutcome::Close,
            Key::CtrlD => return PanelOutcome::Exit,
            _ => {}
        }
        PanelOutcome::Open
    }
}

const ACTION_VISIBLE: usize = 8;

impl McpPanel {
    fn handle_actions_key(&mut self, key: Key) -> PanelOutcome {
        match key {
            Key::Up | Key::MouseWheelUp => self.actions.up(ACTION_VISIBLE),
            Key::Down | Key::MouseWheelDown => self.actions.down(ACTION_VISIBLE),
            Key::Home => self.actions.home(),
            Key::End => self.actions.end(ACTION_VISIBLE),
            Key::PageUp => self.actions.page(-1, ACTION_VISIBLE),
            Key::PageDown => self.actions.page(1, ACTION_VISIBLE),
            Key::Enter => {
                let Some(name) = self.detail.clone() else {
                    self.pop();
                    return PanelOutcome::Open;
                };
                let Some(label) = self.actions.selected_row().map(|row| row.label.clone()) else {
                    return PanelOutcome::Open;
                };
                match label.as_str() {
                    "Connect" => self.confirm(ConfirmAction::Connect(name)),
                    "Test configuration" => self.confirm(ConfirmAction::Test(name)),
                    "Edit" => self.open_editor(Some(&name), None, false),
                    "Edit authentication" => self.open_editor(Some(&name), None, true),
                    "Sign in" | "Sign in again" => self.start_login(&name),
                    "Sign out" => self.confirm(ConfirmAction::Logout(name)),
                    "Enable" => self.spawn_enable(&name, true),
                    "Disable" => self.confirm(ConfirmAction::Disable(name)),
                    "Remove" => self.confirm(ConfirmAction::Remove(name)),
                    _ => {
                        self.pop();
                    }
                }
            }
            Key::Click { row, .. } => {
                if let Some(index) = self.click_row(row)
                    && index < self.actions.len()
                {
                    self.actions.click(index, ACTION_VISIBLE);
                }
            }
            Key::Esc | Key::CtrlC => {
                self.pop();
            }
            Key::CtrlD => return PanelOutcome::Exit,
            _ => {}
        }
        PanelOutcome::Open
    }
}

impl McpPanel {
    fn close_confirm(&mut self) {
        self.confirm = None;
        self.confirm_draft = None;
        self.pop();
    }

    /// Re-read a confirmed server before acting on it. A change made on disk
    /// while the confirmation was open dismisses the stale confirmation, so the
    /// action can never run against a server the user did not review.
    fn confirm_review_current(&mut self) -> bool {
        let Some(name) = self
            .confirm
            .as_ref()
            .and_then(ConfirmAction::server)
            .map(str::to_owned)
        else {
            return true;
        };
        let reviewed = self
            .confirm_draft
            .as_ref()
            .filter(|(target, _)| *target == name)
            .map(|(_, draft)| draft);
        let current = match self.backend.draft(Some(&name)) {
            Ok(session) => session.draft,
            Err(message) => {
                self.close_confirm();
                self.set_error_status(clean(&message).replace('\n', " "));
                return false;
            }
        };
        if reviewed == Some(&current) {
            return true;
        }
        self.close_confirm();
        self.set_error_status("Server configuration changed on disk; review it again.");
        false
    }

    fn handle_confirm_key(&mut self, key: Key) -> PanelOutcome {
        let Some(action) = self.confirm.clone() else {
            self.pop();
            return PanelOutcome::Open;
        };
        match key {
            Key::Up | Key::Down | Key::MouseWheelUp | Key::MouseWheelDown => {
                self.confirm_select.up();
            }
            Key::Enter => {
                if self.confirm_select.is_cancel() {
                    self.close_confirm();
                    return PanelOutcome::Open;
                }
                if !self.confirm_review_current() {
                    return PanelOutcome::Open;
                }
                match action {
                    ConfirmAction::Connect(name) => {
                        self.spawn_connect(&name);
                    }
                    ConfirmAction::Test(name) => {
                        self.spawn_test(&name);
                    }
                    ConfirmAction::Remove(name) => {
                        self.spawn_remove(&name);
                    }
                    ConfirmAction::Disable(name) => {
                        self.spawn_enable(&name, false);
                    }
                    ConfirmAction::Login(name) => {
                        self.close_confirm();
                        self.start_oauth(&name);
                    }
                    ConfirmAction::Logout(name) => {
                        self.spawn_logout(&name);
                    }
                    ConfirmAction::DiscardEditor => {
                        self.close_confirm();
                        self.editor = None;
                        self.pages.truncate(1);
                    }
                    ConfirmAction::SwitchTransport(transport) => {
                        self.close_confirm();
                        if let Some(editor) = &mut self.editor {
                            editor.draft_mut().clear_for(transport);
                            editor.step = match transport {
                                Transport::Stdio => Step::Command,
                                Transport::Http => Step::Url,
                            };
                            editor.enter_step();
                        }
                    }
                    ConfirmAction::Conflict => {
                        self.close_confirm();
                        self.reload_editor();
                    }
                }
            }
            Key::Esc | Key::CtrlC => self.close_confirm(),
            Key::CtrlD => return PanelOutcome::Exit,
            _ => {}
        }
        PanelOutcome::Open
    }
}

const LOGIN_VISIBLE: usize = 8;

/// Editing keys for a masked secret field, matching the provider key page.
fn secret_edit(secret: &mut SecretInput, key: Key) -> Option<bool> {
    match key {
        Key::Char(character) => {
            secret.insert(character);
            Some(true)
        }
        Key::Space => {
            secret.insert(' ');
            Some(true)
        }
        Key::Backspace => {
            secret.backspace();
            Some(true)
        }
        Key::CtrlW => {
            secret.delete_word();
            Some(true)
        }
        Key::Delete => {
            secret.delete();
            Some(true)
        }
        Key::Left => {
            secret.left();
            Some(false)
        }
        Key::Right => {
            secret.right();
            Some(false)
        }
        Key::Home => {
            secret.home();
            Some(false)
        }
        Key::End => {
            secret.end();
            Some(false)
        }
        _ => None,
    }
}

/// One `•` per grapheme with a block caret at the cursor position. The raw
/// secret is never included.
fn secret_caret(secret: &SecretInput) -> String {
    let masked: Vec<char> = secret.masked().chars().collect();
    let index = secret.masked_cursor().min(masked.len());
    let mut out: String = masked[..index].iter().collect();
    out.push('█');
    out.extend(masked[index..].iter());
    out
}

impl Drop for McpPanel {
    fn drop(&mut self) {
        if let Some(LoginPage::OAuth { name, .. }) = &self.login {
            self.backend.oauth_cancel(name);
        }
    }
}

impl McpPanel {
    /// Open the native sign-in flow for a server using its exact current entry.
    /// Confirm sign-out for an entry that uses saved credentials.
    fn start_logout(&mut self, name: &str) {
        let session = match self.backend.draft(Some(name)) {
            Ok(session) => session,
            Err(message) => {
                self.set_error_status(clean(&message).replace('\n', " "));
                return;
            }
        };
        if !session.draft.login_mode().needs_login() {
            self.set_error_status(format!("{name} does not use a saved sign-in"));
            return;
        }
        self.confirm(ConfirmAction::Logout(name.to_owned()));
    }

    fn start_login(&mut self, name: &str) {
        if self.worker.is_some() {
            return;
        }
        let session = match self.backend.draft(Some(name)) {
            Ok(session) => session,
            Err(message) => {
                self.set_error_status(clean(&message).replace('\n', " "));
                return;
            }
        };
        let reviewed = session.draft;
        match reviewed.login_mode() {
            LoginMode::NotAvailable => {
                self.status = Some(match reviewed.transport {
                    Transport::Http => format!(
                        "{name} does not use a saved sign-in; choose it under Edit authentication."
                    ),
                    Transport::Stdio => format!(
                        "{name} has no stored environment bindings; use @stored in Environment."
                    ),
                });
            }
            LoginMode::StoredToken => {
                self.open_login_page(LoginPage::Token {
                    name: name.to_owned(),
                    reviewed,
                    secret: SecretInput::new(),
                });
            }
            LoginMode::OAuth { .. } => {
                self.confirm(ConfirmAction::Login(name.to_owned()));
            }
            LoginMode::StoredChildren(children) => {
                self.open_child_login(name, reviewed, children, false)
            }
        }
    }

    fn open_child_login(
        &mut self,
        name: &str,
        reviewed: McpDraft,
        children: Vec<String>,
        choose: bool,
    ) {
        if children.len() == 1 && !choose {
            self.open_login_page(LoginPage::ChildToken {
                name: name.to_owned(),
                reviewed,
                child: children[0].clone(),
                secret: SecretInput::new(),
            });
        } else {
            let rows = self.child_login_rows(name, &children);
            self.open_login_page(LoginPage::ChooseChild {
                name: name.to_owned(),
                reviewed,
                children,
                list: Select::new(rows),
            });
        }
    }

    fn child_login_rows(&self, name: &str, children: &[String]) -> Vec<Row> {
        let stored: Vec<(String, bool)> = self
            .servers
            .iter()
            .find(|server| server.name == name)
            .map(|server| server.children.clone())
            .unwrap_or_default();
        children
            .iter()
            .map(|child| {
                let present = stored
                    .iter()
                    .find(|(item, _)| item == child)
                    .is_some_and(|(_, present)| *present);
                Row::new(child.clone()).with_note(if present { "stored" } else { "missing" })
            })
            .collect()
    }

    fn selected_child(&self) -> Option<String> {
        match &self.login {
            Some(LoginPage::ChooseChild { list, .. }) => {
                list.selected_row().map(|row| row.label.clone())
            }
            _ => None,
        }
    }

    fn open_login_page(&mut self, page: LoginPage) {
        self.login = Some(page);
        if !matches!(self.pages.last(), Some(Page::Login)) {
            self.pages.push(Page::Login);
        }
        self.status = None;
    }

    fn close_login(&mut self) {
        if let Some(LoginPage::OAuth { name, .. }) = &self.login {
            let name = name.clone();
            self.backend.oauth_cancel(&name);
        }
        self.login = None;
        if matches!(self.pages.last(), Some(Page::Login)) {
            self.pop();
        }
    }

    /// Start the background browser sign-in after its confirmation.
    fn start_oauth(&mut self, name: &str) {
        let session = match self.backend.draft(Some(name)) {
            Ok(session) => session,
            Err(message) => {
                self.set_error_status(clean(&message).replace('\n', " "));
                return;
            }
        };
        let reviewed = session.draft;
        if !matches!(reviewed.login_mode(), LoginMode::OAuth { .. }) {
            self.set_error_status(format!("{name} does not use browser sign-in"));
            return;
        }
        self.open_login_page(LoginPage::OAuth {
            name: name.to_owned(),
            url: None,
            lines: Vec::new(),
            started: false,
        });
        match self.backend.oauth_start(name) {
            Ok(()) => {
                let view = self.backend.oauth_view(name);
                if let Some(LoginPage::OAuth {
                    started,
                    url,
                    lines,
                    ..
                }) = &mut self.login
                {
                    *started = true;
                    if let Some(view) = view {
                        *url = view.url;
                        *lines = view.lines;
                    }
                }
            }
            Err(message) => {
                self.login = None;
                if matches!(self.pages.last(), Some(Page::Login)) {
                    self.pop();
                }
                self.set_error_status(clean(&message).replace('\n', " "));
            }
        }
    }

    /// Poll the live OAuth run; returns true when the view changed.
    fn poll_login(&mut self) -> bool {
        let (name, started) = match &self.login {
            Some(LoginPage::OAuth { name, started, .. }) => (name.clone(), *started),
            _ => return false,
        };
        if !started {
            return false;
        }
        let Some(view) = self.backend.oauth_view(&name) else {
            self.login = None;
            if matches!(self.pages.last(), Some(Page::Login)) {
                self.pop();
            }
            self.status = Some(format!("Sign-in ended for {name}"));
            self.refresh_only();
            return true;
        };
        let mut changed = false;
        if let Some(LoginPage::OAuth { url, lines, .. }) = &mut self.login {
            if *url != view.url {
                *url = view.url.clone();
                changed = true;
            }
            if *lines != view.lines {
                *lines = view.lines.clone();
                changed = true;
            }
        }
        if let Some(outcome) = view.outcome {
            let result = self.backend.oauth_take(&name).unwrap_or(outcome);
            self.login = None;
            if matches!(self.pages.last(), Some(Page::Login)) {
                self.pop();
            }
            match result {
                Ok(()) => self.status = Some(format!("Signed in to {name}")),
                Err(message) => self.set_error_status(clean(&message).replace('\n', " ")),
            }
            self.refresh_only();
            return true;
        }
        changed
    }

    fn login_key(&mut self, key: Key) -> PanelOutcome {
        if key == Key::CtrlD {
            return PanelOutcome::Exit;
        }
        match &self.login {
            Some(LoginPage::Token { .. } | LoginPage::ChildToken { .. }) => {
                self.login_secret_key(key)
            }
            Some(LoginPage::ChooseChild { .. }) => {
                self.login_child_key(key);
                PanelOutcome::Open
            }
            Some(LoginPage::OAuth { .. }) => self.login_oauth_key(key),
            None => {
                self.pop();
                PanelOutcome::Open
            }
        }
    }

    fn login_secret_key(&mut self, key: Key) -> PanelOutcome {
        let (name, multi_child) = match &self.login {
            Some(LoginPage::Token { name, .. }) => (name.clone(), false),
            Some(LoginPage::ChildToken { name, reviewed, .. }) => (
                name.clone(),
                matches!(reviewed.login_mode(), LoginMode::StoredChildren(children) if children.len() > 1),
            ),
            _ => return PanelOutcome::Open,
        };
        match key {
            Key::Esc => {
                if multi_child {
                    self.return_to_child_picker();
                } else {
                    self.close_login();
                    self.status = Some(format!("Sign-in cancelled for {name}"));
                }
            }
            Key::Enter => self.submit_login_secret(),
            Key::CtrlC => {
                let empty = match &mut self.login {
                    Some(
                        LoginPage::Token { secret, .. } | LoginPage::ChildToken { secret, .. },
                    ) => {
                        if secret.is_empty() {
                            true
                        } else {
                            secret.clear();
                            false
                        }
                    }
                    _ => true,
                };
                if empty {
                    self.close_login();
                    return PanelOutcome::Close;
                }
            }
            Key::CtrlA => {
                if let Some(
                    LoginPage::Token { secret, .. } | LoginPage::ChildToken { secret, .. },
                ) = &mut self.login
                {
                    secret.home();
                }
            }
            other => {
                if let Some(LoginPage::Token { secret, .. } | LoginPage::ChildToken { secret, .. }) =
                    &mut self.login
                    && secret_edit(secret, other).is_some_and(|changed| changed)
                {
                    self.status = None;
                }
            }
        }
        PanelOutcome::Open
    }

    fn return_to_child_picker(&mut self) {
        let Some(LoginPage::ChildToken { name, reviewed, .. }) = &self.login else {
            self.close_login();
            return;
        };
        let name = name.clone();
        let reviewed = reviewed.clone();
        let LoginMode::StoredChildren(children) = reviewed.login_mode() else {
            self.close_login();
            return;
        };
        self.open_child_login(&name, reviewed, children, true);
    }

    fn submit_login_secret(&mut self) {
        if self.worker.is_some() {
            self.status = Some("Wait for the current operation to finish.".to_owned());
            return;
        }
        let (name, reviewed, child) = match &self.login {
            Some(LoginPage::Token { name, reviewed, .. }) => (name.clone(), reviewed.clone(), None),
            Some(LoginPage::ChildToken {
                name,
                reviewed,
                child,
                ..
            }) => (name.clone(), reviewed.clone(), Some(child.clone())),
            _ => return,
        };
        let token = match &mut self.login {
            Some(LoginPage::Token { secret, .. } | LoginPage::ChildToken { secret, .. }) => {
                let value = secret.expose().to_owned();
                secret.clear();
                value
            }
            _ => return,
        };
        if token.trim().is_empty() {
            self.set_error_status("Enter a token");
            return;
        }
        let current = match self.backend.draft(Some(&name)) {
            Ok(session) => session.draft,
            Err(message) => {
                self.close_login();
                self.set_error_status(clean(&message).replace('\n', " "));
                return;
            }
        };
        if current != reviewed {
            self.close_login();
            self.set_error_status("Server configuration changed on disk; review it again.");
            return;
        }
        match child {
            Some(child) => self.spawn_login_child(&name, &child, token),
            None => {
                self.login = None;
                if matches!(self.pages.last(), Some(Page::Login)) {
                    self.pop();
                }
                self.spawn_login_stored(name, token);
            }
        }
    }

    fn login_child_key(&mut self, key: Key) {
        let Some(name) = self.login.as_ref().and_then(|page| match page {
            LoginPage::ChooseChild { name, .. } => Some(name.clone()),
            _ => None,
        }) else {
            return;
        };
        match key {
            Key::Up | Key::MouseWheelUp => {
                if let Some(LoginPage::ChooseChild { list, .. }) = &mut self.login {
                    list.up(LOGIN_VISIBLE);
                }
            }
            Key::Down | Key::MouseWheelDown => {
                if let Some(LoginPage::ChooseChild { list, .. }) = &mut self.login {
                    list.down(LOGIN_VISIBLE);
                }
            }
            Key::Home => {
                if let Some(LoginPage::ChooseChild { list, .. }) = &mut self.login {
                    list.home();
                }
            }
            Key::End => {
                if let Some(LoginPage::ChooseChild { list, .. }) = &mut self.login {
                    list.end(LOGIN_VISIBLE);
                }
            }
            Key::PageUp => {
                if let Some(LoginPage::ChooseChild { list, .. }) = &mut self.login {
                    list.page(-1, LOGIN_VISIBLE);
                }
            }
            Key::PageDown => {
                if let Some(LoginPage::ChooseChild { list, .. }) = &mut self.login {
                    list.page(1, LOGIN_VISIBLE);
                }
            }
            Key::Esc | Key::CtrlC => {
                self.close_login();
                self.status = Some(format!("Sign-in cancelled for {name}"));
            }
            Key::Enter => {
                let selected = self.selected_child();
                let next = match (&self.login, selected) {
                    (Some(LoginPage::ChooseChild { name, reviewed, .. }), Some(child)) => {
                        Some((name.clone(), reviewed.clone(), child))
                    }
                    _ => None,
                };
                if let Some((name, reviewed, child)) = next {
                    self.open_login_page(LoginPage::ChildToken {
                        name,
                        reviewed,
                        child,
                        secret: SecretInput::new(),
                    });
                }
            }
            Key::Click { row, .. } => {
                let index = self.click_row(row);
                if let Some(index) = index
                    && let Some(LoginPage::ChooseChild { list, children, .. }) = &mut self.login
                    && index < children.len()
                {
                    list.click(index, LOGIN_VISIBLE);
                }
            }
            _ => {}
        }
    }

    fn login_oauth_key(&mut self, key: Key) -> PanelOutcome {
        let name = match &self.login {
            Some(LoginPage::OAuth { name, .. }) => name.clone(),
            _ => return PanelOutcome::Open,
        };
        match key {
            Key::Esc => {
                self.close_login();
                self.status = Some(format!("Sign-in cancelled for {name}"));
                PanelOutcome::Open
            }
            Key::CtrlC => {
                self.close_login();
                self.status = Some(format!("Sign-in cancelled for {name}"));
                PanelOutcome::Close
            }
            _ => PanelOutcome::Open,
        }
    }
}

impl Editor {
    fn back_step(&self) -> Option<Step> {
        match self.step {
            Step::Name => None,
            Step::Transport => Some(Step::Name),
            Step::Command => Some(Step::Transport),
            Step::Args => Some(Step::Command),
            Step::Env => Some(Step::Args),
            Step::Url => Some(Step::Transport),
            Step::Auth => Some(Step::Url),
            Step::AuthSource | Step::AuthClientId => Some(Step::Auth),
            Step::Options => Some(match self.session.draft.transport {
                Transport::Stdio => Step::Env,
                Transport::Http => Step::Auth,
            }),
            Step::StartupTimeout
            | Step::CallTimeout
            | Step::Protocol
            | Step::ToolFilter
            | Step::Tools => Some(Step::Options),
            Step::Review => Some(Step::Options),
        }
    }

    fn next_step(&self) -> Option<Step> {
        let draft = &self.session.draft;
        match self.step {
            Step::Name => Some(Step::Transport),
            Step::Transport => Some(match draft.transport {
                Transport::Stdio => Step::Command,
                Transport::Http => Step::Url,
            }),
            Step::Command => Some(Step::Args),
            Step::Args => Some(Step::Env),
            Step::Env => Some(Step::Options),
            Step::Url => Some(Step::Auth),
            Step::Auth => Some(match draft.auth {
                DraftAuth::BearerEnv(_) => Step::AuthSource,
                DraftAuth::OAuth { .. } => Step::AuthClientId,
                _ => Step::Options,
            }),
            Step::AuthSource
            | Step::AuthClientId
            | Step::StartupTimeout
            | Step::CallTimeout
            | Step::Protocol
            | Step::ToolFilter
            | Step::Tools => Some(Step::Options),
            Step::Options | Step::Review => None,
        }
    }

    fn fields(step: Step) -> &'static [DraftField] {
        match step {
            Step::Name => &[DraftField::Name],
            // The transport picker owns no text field; the endpoint page of the
            // chosen transport validates its own command or URL. Validating
            // `Command` here blocked a new stdio server on an empty program.
            Step::Transport => &[],
            Step::Command => &[DraftField::Command],
            Step::Args => &[DraftField::Args],
            Step::Env => &[DraftField::Env],
            Step::Url => &[DraftField::Url],
            Step::Auth | Step::AuthSource | Step::AuthClientId => &[DraftField::Auth],
            Step::StartupTimeout => &[DraftField::StartupTimeout],
            Step::CallTimeout => &[DraftField::CallTimeout],
            Step::Protocol => &[DraftField::Protocol],
            Step::ToolFilter | Step::Tools => &[DraftField::AllowTools],
            Step::Options | Step::Review => &[],
        }
    }

    fn is_text_step(&self) -> bool {
        matches!(
            self.step,
            Step::Name
                | Step::Command
                | Step::Url
                | Step::StartupTimeout
                | Step::CallTimeout
                | Step::AuthSource
                | Step::AuthClientId
        )
    }
}

impl McpPanel {
    fn editor_go(&mut self, step: Step) {
        if let Some(editor) = &mut self.editor {
            editor.step = step;
            editor.enter_step();
        }
        self.status = None;
    }

    fn editor_back(&mut self) -> PanelOutcome {
        let Some(editor) = &self.editor else {
            self.pop();
            return PanelOutcome::Open;
        };
        let Some(previous) = editor.back_step() else {
            if editor.dirty {
                self.confirm(ConfirmAction::DiscardEditor);
            } else {
                self.editor = None;
                self.pop();
            }
            return PanelOutcome::Open;
        };
        self.editor_go(previous);
        PanelOutcome::Open
    }

    /// Copy the focused inline text field into the draft.
    fn editor_apply_text(&mut self) {
        let Some(editor) = &mut self.editor else {
            return;
        };
        let step = editor.step;
        let text = editor.input.value().to_owned();
        match step {
            Step::Name => editor.draft_mut().name = text.trim().to_owned(),
            Step::Command => editor.draft_mut().command = text,
            Step::Url => editor.draft_mut().url = text.trim().to_owned(),
            Step::StartupTimeout => editor.draft_mut().startup_timeout_ms = text.trim().to_owned(),
            Step::CallTimeout => editor.draft_mut().call_timeout_ms = text.trim().to_owned(),
            Step::AuthSource => {
                let source = text.trim().to_owned();
                editor.draft_mut().auth = if source.is_empty() {
                    DraftAuth::None
                } else {
                    DraftAuth::BearerEnv(source)
                };
            }
            Step::AuthClientId => {
                let client_id = text.trim().to_owned();
                if let DraftAuth::OAuth { client_id: current } = &mut editor.draft_mut().auth {
                    *current = client_id;
                }
            }
            _ => {}
        }
    }

    /// Validate the fields owned by `step`; false keeps the page with an error.
    fn editor_valid(&mut self, step: Step) -> bool {
        let Some(editor) = &self.editor else {
            return false;
        };
        let errors = self.backend.validate(&editor.session.draft);
        let fields = Editor::fields(step);
        if let Some(error) = errors
            .into_iter()
            .find(|error| fields.contains(&error.field))
        {
            self.set_error_status(error.message);
            return false;
        }
        true
    }

    fn editor_forward(&mut self) -> PanelOutcome {
        let Some(editor) = &self.editor else {
            return PanelOutcome::Open;
        };
        let step = editor.step;
        if editor.is_text_step() {
            self.editor_apply_text();
        }
        if !self.editor_valid(step) {
            return PanelOutcome::Open;
        }
        let Some(next) = self.editor.as_ref().and_then(|editor| editor.next_step()) else {
            return PanelOutcome::Open;
        };
        self.editor_go(next);
        PanelOutcome::Open
    }
}

impl McpPanel {
    fn handle_editor_key(&mut self, key: Key) -> PanelOutcome {
        let Some(editor) = &self.editor else {
            self.pop();
            return PanelOutcome::Open;
        };
        let (entry_input, text_step) = (editor.entry_input, editor.is_text_step());
        if entry_input {
            return self.handle_entry_key(key);
        }
        if text_step {
            return self.handle_text_key(key);
        }
        self.handle_list_step_key(key)
    }

    fn handle_text_key(&mut self, key: Key) -> PanelOutcome {
        if key == Key::CtrlD {
            return PanelOutcome::Exit;
        }
        let Some(editor) = &mut self.editor else {
            return PanelOutcome::Open;
        };
        match key {
            Key::Esc => return self.editor_back(),
            Key::Enter => return self.editor_forward(),
            Key::CtrlC => {
                if editor.input.is_empty() {
                    return PanelOutcome::Close;
                }
                editor.input.clear();
            }
            Key::CtrlA => editor.input.home(),
            other => {
                if let Some(changed) = provider::text_edit(&mut editor.input, other)
                    && changed
                {
                    self.status = None;
                }
            }
        }
        PanelOutcome::Open
    }

    fn handle_entry_key(&mut self, key: Key) -> PanelOutcome {
        if key == Key::CtrlD {
            return PanelOutcome::Exit;
        }
        match key {
            Key::Esc => {
                if let Some(editor) = &mut self.editor {
                    editor.entry_input = false;
                    editor.editing = None;
                    editor.input.clear();
                }
            }
            Key::Enter => self.commit_entry(),
            Key::CtrlC => {
                if let Some(editor) = &mut self.editor {
                    if editor.input.is_empty() {
                        editor.entry_input = false;
                        editor.editing = None;
                    } else {
                        editor.input.clear();
                    }
                }
            }
            Key::CtrlA => {
                if let Some(editor) = &mut self.editor {
                    editor.input.home();
                }
            }
            other => {
                if let Some(editor) = &mut self.editor
                    && let Some(changed) = provider::text_edit(&mut editor.input, other)
                    && changed
                {
                    self.status = None;
                }
            }
        }
        PanelOutcome::Open
    }
}

impl McpPanel {
    fn commit_entry(&mut self) {
        let mut error: Option<String> = None;
        if let Some(editor) = &mut self.editor {
            let text = editor.input.value().trim().to_owned();
            let step = editor.step;
            let target = editor.editing;
            match step {
                Step::Args => {
                    if !text.is_empty() {
                        let args = &mut editor.draft_mut().args;
                        match target {
                            Some(index) if index < args.len() => args[index] = text,
                            _ => args.push(text),
                        }
                    }
                }
                Step::Env => match text.split_once('=') {
                    Some((child, source))
                        if !child.trim().is_empty() && !source.trim().is_empty() =>
                    {
                        let pair = (child.trim().to_owned(), source.trim().to_owned());
                        let env = &mut editor.draft_mut().env;
                        match target {
                            Some(index) if index < env.len() => env[index] = pair,
                            _ => env.push(pair),
                        }
                    }
                    _ => error = Some("Enter CHILD=SOURCE".to_owned()),
                },
                Step::Tools if !text.is_empty() => {
                    let tools = &mut editor.draft_mut().allow_tools;
                    match target {
                        Some(index) if index < tools.len() => tools[index] = text,
                        _ if tools.contains(&text) => {}
                        _ => tools.push(text),
                    }
                }
                _ => {}
            }
            if error.is_none() {
                editor.entry_input = false;
                editor.editing = None;
                editor.input.clear();
                editor.rebuild_rows();
            }
        }
        match error {
            Some(message) => self.set_error_status(message),
            None => self.status = None,
        }
    }
}

const EDIT_VISIBLE: usize = 8;

impl McpPanel {
    fn handle_list_step_key(&mut self, key: Key) -> PanelOutcome {
        if key == Key::CtrlD {
            return PanelOutcome::Exit;
        }
        let Some(step) = self.editor.as_ref().map(|editor| editor.step) else {
            return PanelOutcome::Open;
        };
        if self.nav_editor_list(key) {
            return PanelOutcome::Open;
        }
        match key {
            Key::Esc => self.editor_back(),
            Key::Enter => self.activate_step(step),
            Key::Delete => {
                self.delete_entry();
                PanelOutcome::Open
            }
            Key::Click { row, .. } => {
                if let Some(index) = self.click_row(row)
                    && let Some(editor) = &mut self.editor
                    && index < editor.list.len()
                {
                    editor.list.click(index, EDIT_VISIBLE);
                }
                PanelOutcome::Open
            }
            _ => PanelOutcome::Open,
        }
    }

    fn nav_editor_list(&mut self, key: Key) -> bool {
        let Some(editor) = &mut self.editor else {
            return false;
        };
        match key {
            Key::Up | Key::MouseWheelUp => editor.list.up(EDIT_VISIBLE),
            Key::Down | Key::MouseWheelDown => editor.list.down(EDIT_VISIBLE),
            Key::Home => editor.list.home(),
            Key::End => editor.list.end(EDIT_VISIBLE),
            Key::PageUp => editor.list.page(-1, EDIT_VISIBLE),
            Key::PageDown => editor.list.page(1, EDIT_VISIBLE),
            _ => return false,
        }
        true
    }

    fn start_entry(&mut self, index: Option<usize>) {
        let Some(editor) = &mut self.editor else {
            return;
        };
        let value = match editor.step {
            Step::Args => index.and_then(|i| editor.session.draft.args.get(i).cloned()),
            Step::Env => index.and_then(|i| {
                editor
                    .session
                    .draft
                    .env
                    .get(i)
                    .map(|(child, source)| format!("{child}={source}"))
            }),
            Step::Tools => index.and_then(|i| editor.session.draft.allow_tools.get(i).cloned()),
            _ => None,
        };
        match value {
            Some(value) => editor.input.set(value),
            None => editor.input.clear(),
        }
        editor.entry_input = true;
        editor.editing = index;
        self.status = None;
    }

    fn delete_entry(&mut self) {
        let Some(editor) = &mut self.editor else {
            return;
        };
        let index = editor.list.selected;
        if index + 2 >= editor.list.len() {
            return;
        }
        match editor.step {
            Step::Args if index < editor.session.draft.args.len() => {
                editor.draft_mut().args.remove(index);
            }
            Step::Env if index < editor.session.draft.env.len() => {
                editor.draft_mut().env.remove(index);
            }
            Step::Tools if index < editor.session.draft.allow_tools.len() => {
                editor.draft_mut().allow_tools.remove(index);
            }
            _ => return,
        }
        editor.rebuild_rows();
        let max = editor.list.len().saturating_sub(1);
        editor.list.selected = index.min(max);
    }
}

impl McpPanel {
    fn activate_step(&mut self, step: Step) -> PanelOutcome {
        let Some(editor) = &self.editor else {
            return PanelOutcome::Open;
        };
        let selected = editor.list.selected;
        let draft = editor.session.draft.clone();
        let dirty = editor.dirty;
        match step {
            Step::Transport => {
                let target = if selected == 0 {
                    Transport::Stdio
                } else {
                    Transport::Http
                };
                if target == draft.transport {
                    return self.editor_forward();
                }
                let incompatible = match target {
                    Transport::Http => {
                        !draft.command.is_empty() || !draft.args.is_empty() || !draft.env.is_empty()
                    }
                    Transport::Stdio => {
                        !draft.url.is_empty() || !matches!(draft.auth, DraftAuth::None)
                    }
                };
                if incompatible {
                    self.confirm(ConfirmAction::SwitchTransport(target));
                    return PanelOutcome::Open;
                }
                if let Some(editor) = &mut self.editor {
                    editor.draft_mut().clear_for(target);
                    editor.step = match target {
                        Transport::Stdio => Step::Command,
                        Transport::Http => Step::Url,
                    };
                    editor.enter_step();
                }
                PanelOutcome::Open
            }
            Step::Auth => match selected {
                0 => {
                    if let Some(editor) = &mut self.editor {
                        editor.draft_mut().auth = DraftAuth::None;
                    }
                    self.editor_forward()
                }
                1 => {
                    if let Some(editor) = &mut self.editor
                        && !matches!(editor.session.draft.auth, DraftAuth::BearerEnv(_))
                    {
                        editor.draft_mut().auth = DraftAuth::BearerEnv(String::new());
                    }
                    self.editor_go(Step::AuthSource);
                    PanelOutcome::Open
                }
                2 => {
                    if let Some(editor) = &mut self.editor {
                        editor.draft_mut().auth = DraftAuth::Stored;
                    }
                    self.editor_forward()
                }
                _ => {
                    if let Some(editor) = &mut self.editor
                        && !matches!(editor.session.draft.auth, DraftAuth::OAuth { .. })
                    {
                        editor.draft_mut().auth = DraftAuth::OAuth {
                            client_id: String::new(),
                        };
                    }
                    self.editor_go(Step::AuthClientId);
                    PanelOutcome::Open
                }
            },
            Step::Protocol => {
                let protocol = Protocol::ALL[selected.min(Protocol::ALL.len() - 1)];
                if let Some(editor) = &mut self.editor {
                    editor.draft_mut().protocol = protocol;
                }
                self.editor_go(Step::Options);
                PanelOutcome::Open
            }
            Step::ToolFilter => {
                let all = selected == 0;
                if let Some(editor) = &mut self.editor {
                    editor.draft_mut().allow_all_tools = all;
                }
                self.editor_go(if all { Step::Options } else { Step::Tools });
                PanelOutcome::Open
            }
            Step::Options => {
                match selected {
                    0 => {
                        if let Some(editor) = &mut self.editor {
                            let enabled = editor.session.draft.enabled;
                            editor.draft_mut().enabled = !enabled;
                            editor.enter_step();
                        }
                    }
                    1 => self.editor_go(Step::Protocol),
                    2 => self.editor_go(Step::StartupTimeout),
                    3 => self.editor_go(Step::CallTimeout),
                    4 => self.editor_go(Step::ToolFilter),
                    5 => self.editor_go(Step::Review),
                    _ => {}
                }
                PanelOutcome::Open
            }
            Step::Args | Step::Env | Step::Tools => {
                let add = editor.list.len().saturating_sub(2);
                if selected < add {
                    self.start_entry(Some(selected));
                } else if selected == add {
                    self.start_entry(None);
                } else {
                    return self.editor_forward();
                }
                PanelOutcome::Open
            }
            Step::Review => {
                if selected == 0 {
                    self.save_editor();
                } else if dirty {
                    self.confirm(ConfirmAction::DiscardEditor);
                } else {
                    self.editor = None;
                    self.pop();
                }
                PanelOutcome::Open
            }
            _ => self.editor_forward(),
        }
    }
}

impl McpPanel {
    fn save_editor(&mut self) {
        if self.worker.is_some() {
            self.status = Some("Wait for the current operation to finish.".to_owned());
            return;
        }
        let Some(editor) = &self.editor else {
            return;
        };
        let draft = editor.session.draft.clone();
        let errors = self.backend.validate(&draft);
        if let Some(error) = errors.into_iter().next() {
            self.set_error_status(error.message);
            self.editor_jump(error.field);
            return;
        }
        let session = editor.session.clone();
        self.spawn_save(session);
    }

    fn editor_jump(&mut self, field: DraftField) {
        let step = match field {
            DraftField::Name => Step::Name,
            DraftField::Command => Step::Command,
            DraftField::Args => Step::Args,
            DraftField::Env => Step::Env,
            DraftField::Url => Step::Url,
            DraftField::Auth => Step::Auth,
            DraftField::Protocol => Step::Protocol,
            DraftField::StartupTimeout => Step::StartupTimeout,
            DraftField::CallTimeout => Step::CallTimeout,
            DraftField::AllowTools => Step::ToolFilter,
            DraftField::Enabled => Step::Options,
        };
        self.editor_go(step);
    }

    /// Re-read the draft after a conflict or a reload; local edits are dropped.
    fn reload_editor(&mut self) {
        let Some(editor) = &self.editor else {
            return;
        };
        let name = editor.session.draft.name.clone();
        let existing = editor.session.existing;
        let step = editor.step;
        let fresh = self.backend.draft(existing.then_some(name.as_str()));
        match fresh {
            Ok(session) => {
                if let Some(editor) = &mut self.editor {
                    editor.session = session;
                    editor.dirty = false;
                    editor.step = step;
                    editor.enter_step();
                }
                self.status = None;
            }
            Err(message) => self.set_error_status(clean(&message).replace('\n', " ")),
        }
    }

    fn refresh_only(&mut self) {
        self.revision = self.backend.revision();
        self.servers = self.backend.servers();
        self.rebuild_list();
        if matches!(self.pages.last(), Some(Page::Actions)) {
            self.rebuild_actions();
        }
        self.rebuild_login_rows();
    }

    /// Keep the `@stored` child picker notes in sync with saved credentials.
    fn rebuild_login_rows(&mut self) {
        let Some((name, children, previous)) = (match &self.login {
            Some(LoginPage::ChooseChild {
                name,
                children,
                list,
                ..
            }) => Some((
                name.clone(),
                children.clone(),
                list.selected_row().map(|row| row.label.clone()),
            )),
            _ => None,
        }) else {
            return;
        };
        let rows = self.child_login_rows(&name, &children);
        if let Some(LoginPage::ChooseChild { list, .. }) = &mut self.login {
            *list = Select::new(rows);
            if let Some(label) = previous
                && let Some(index) = list.rows.iter().position(|row| row.label == label)
            {
                list.selected = index;
            }
        }
    }
}

impl McpPanel {
    fn apply_done(&mut self, done: TaskDone) {
        match done {
            TaskDone::Saved {
                name,
                draft,
                result,
            } => match result {
                Ok(()) => {
                    self.editor = None;
                    self.pages.truncate(1);
                    self.changed();
                    if draft.login_mode().needs_login() {
                        self.open_actions(&name);
                        if let Some(index) = self
                            .actions
                            .rows
                            .iter()
                            .position(|row| row.label.starts_with("Sign in"))
                        {
                            self.actions.selected = index;
                        }
                        self.status = Some(match draft.login_mode() {
                            LoginMode::OAuth { .. } => format!(
                                "Saved {name} · Next: Sign in through the browser, or /mcp login {name}"
                            ),
                            LoginMode::StoredChildren(_) => format!(
                                "Saved {name} · Next: Sign in to store the secrets, or /mcp login {name}"
                            ),
                            _ => {
                                format!("Saved {name} · Next: Sign in, or /mcp login {name}")
                            }
                        });
                    } else {
                        self.status = Some(format!("Saved {name}"));
                    }
                }
                Err(SaveError::Conflict) => self.confirm(ConfirmAction::Conflict),
                Err(SaveError::Invalid(errors)) => {
                    if let Some(error) = errors.into_iter().next() {
                        self.set_error_status(error.message);
                        self.editor_jump(error.field);
                    } else {
                        self.set_error_status("Invalid draft");
                    }
                }
                Err(SaveError::Failed(message)) => {
                    self.set_error_status(clean(&message).replace('\n', " "));
                }
            },
            TaskDone::Enabled {
                name,
                enabled,
                result,
            } => {
                let verb = if enabled { "Enabled" } else { "Disabled" };
                match result {
                    Ok(()) => {
                        self.status = Some(format!("{verb} {name}"));
                        if matches!(&self.confirm, Some(ConfirmAction::Disable(target)) if *target == name)
                        {
                            self.close_confirm();
                        }
                        self.changed();
                        if matches!(self.pages.last(), Some(Page::Actions)) {
                            self.rebuild_actions();
                        }
                    }
                    Err(message) => self.set_error_status(clean(&message).replace('\n', " ")),
                }
            }
            TaskDone::Removed { name, result } => match result {
                Ok(()) => {
                    self.status = Some(format!("Removed {name}"));
                    if matches!(&self.confirm, Some(ConfirmAction::Remove(target)) if *target == name)
                    {
                        self.close_confirm();
                    }
                    self.pages.truncate(1);
                    self.changed();
                }
                Err(message) => self.set_error_status(clean(&message).replace('\n', " ")),
            },
            TaskDone::Reloaded(result) => {
                self.report(result, "Reloaded mcp.toml");
                self.changed();
            }
            TaskDone::Connected { name, result } => {
                let ok = result.is_ok();
                self.report(result, &format!("Connected {name}"));
                if ok
                    && matches!(&self.confirm, Some(ConfirmAction::Connect(target)) if *target == name)
                {
                    self.close_confirm();
                }
                self.refresh_only();
            }
            TaskDone::Tested { name, result } => {
                let ok = result.is_ok();
                self.report(result, &format!("Tested {name}"));
                if ok
                    && matches!(&self.confirm, Some(ConfirmAction::Test(target)) if *target == name)
                {
                    self.close_confirm();
                }
                self.refresh_only();
            }

            TaskDone::LoggedIn { name, result } => {
                self.report(result, &format!("Signed in to {name}"));
                self.refresh_only();
            }
            TaskDone::ChildLoggedIn {
                name,
                child,
                result,
            } => match result {
                Ok(()) => {
                    self.refresh_only();
                    let all_present = self
                        .servers
                        .iter()
                        .find(|server| server.name == name)
                        .is_some_and(|server| {
                            !server.children.is_empty()
                                && server.children.iter().all(|(_, present)| *present)
                        });
                    let mode = match &self.login {
                        Some(
                            LoginPage::ChildToken { reviewed, .. }
                            | LoginPage::ChooseChild { reviewed, .. },
                        ) => Some(reviewed.login_mode()),
                        _ => None,
                    };
                    let next = match mode {
                        Some(LoginMode::StoredChildren(children)) if !all_present => Some(children),
                        _ => None,
                    };
                    let reviewed = match &self.login {
                        Some(
                            LoginPage::ChildToken { reviewed, .. }
                            | LoginPage::ChooseChild { reviewed, .. },
                        ) => Some(reviewed.clone()),
                        _ => None,
                    };
                    if let (Some(children), Some(reviewed)) = (next, reviewed) {
                        self.open_child_login(&name, reviewed, children, true);
                        self.status = Some(format!("Saved credential for {child} on {name}"));
                    } else {
                        if matches!(self.pages.last(), Some(Page::Login)) {
                            self.login = None;
                            self.pop();
                        }
                        self.status = Some(format!("Signed in to {name}"));
                    }
                }
                Err(message) => self.set_error_status(clean(&message).replace('\n', " ")),
            },
            TaskDone::LoggedOut { name, result } => {
                let signed_out = match &result {
                    Ok(()) => true,
                    Err(message) => message.starts_with("signed out locally;"),
                };
                match &result {
                    Ok(()) => self.status = Some(format!("Signed out of {name}")),
                    Err(message) => self.set_error_status(clean(message).replace('\n', " ")),
                }
                if signed_out
                    && matches!(&self.confirm, Some(ConfirmAction::Logout(target)) if *target == name)
                {
                    self.close_confirm();
                }
                self.refresh_only();
            }
        }
    }
}

/// One rendered frame: styled lines, the focused line (for scrolling) and the
/// selectable rows mapped to their content line index.
struct Frame {
    lines: Vec<String>,
    focus: usize,
    rows: Vec<(usize, usize)>,
    hint: String,
}

impl Frame {
    fn new() -> Self {
        Self {
            lines: Vec::new(),
            focus: 0,
            rows: Vec::new(),
            hint: String::new(),
        }
    }
}
impl McpPanel {
    fn window_limit(&self) -> usize {
        match self.max_height {
            Some(limit) => limit.max(1),
            None => (self.rows.saturating_mul(3) / 5).max(1),
        }
    }
    fn window_offset(&self, frame: &Frame) -> usize {
        let limit = self.window_limit();
        let len = frame.lines.len();
        if len <= limit {
            return 0;
        }
        let start = if frame.focus >= limit {
            frame.focus + 1 - limit
        } else {
            0
        };
        start.min(len - limit)
    }

    pub fn desired_height_at(&self, width: usize) -> usize {
        self.frame(width).lines.len()
    }

    pub fn lines(&self, width: usize) -> Vec<String> {
        let frame = self.frame(width);
        let limit = self.window_limit();
        if frame.lines.len() <= limit {
            return frame.lines;
        }
        let start = self.window_offset(&frame);
        frame.lines.into_iter().skip(start).take(limit).collect()
    }

    pub fn scrollbar(&self, width: usize, _height: usize) -> PanelScrollbar {
        let frame = self.frame(width);
        let limit = self.window_limit().min(frame.lines.len().max(1));
        PanelScrollbar {
            top: self.window_offset(&frame),
            total: frame.lines.len().max(limit),
            start_row: 0,
            visible: limit,
        }
    }
}

/// Safe, secret-free review lines for an existing or draft server.
fn review_details(draft: &McpDraft) -> Vec<String> {
    let mut lines = vec![format!("Transport: {}", draft.transport.label())];
    match draft.transport {
        Transport::Stdio => {
            lines.push(format!(
                "Program: {}",
                if draft.command.is_empty() {
                    "(none)"
                } else {
                    &draft.command
                }
            ));
            lines.push(format!(
                "Arguments: {}",
                if draft.args.is_empty() {
                    "(none)".to_owned()
                } else {
                    draft.args.join(" ")
                }
            ));
            for (child, source) in &draft.env {
                if crate::mcp::store::is_stored_env_source(source) {
                    lines.push(format!("Environment: {child} ← stored credential"));
                } else {
                    lines.push(format!("Environment: {child} ← {source}"));
                }
            }
        }
        Transport::Http => {
            lines.push(format!(
                "Endpoint: {}",
                if draft.url.is_empty() {
                    "(none)"
                } else {
                    &draft.url
                }
            ));
            lines.push(format!("Authentication: {}", draft.auth.label()));
        }
    }
    lines.push(format!(
        "Enabled: {}",
        if draft.enabled { "on" } else { "off" }
    ));
    lines.push(format!("Protocol: {}", draft.protocol.label()));
    lines.push(format!(
        "Timeouts: {} ms startup, {} ms call",
        draft.startup_timeout_ms, draft.call_timeout_ms
    ));
    lines.push(format!(
        "Tool filter: {}",
        if draft.allow_all_tools {
            "all eligible tools".to_owned()
        } else if draft.allow_tools.is_empty() {
            "no tools".to_owned()
        } else {
            draft.allow_tools.join(", ")
        }
    ));
    lines
}

/// Clear next steps for entries that need a native sign-in after saving.
fn next_step_hint(draft: &McpDraft) -> Option<String> {
    let label = if draft.name.is_empty() {
        "NAME"
    } else {
        draft.name.as_str()
    };
    match draft.login_mode() {
        LoginMode::StoredToken => Some(format!(
            "Next: save, then run /mcp login {label} or choose Sign in."
        )),
        LoginMode::OAuth { .. } => Some(format!(
            "Next: save, then run /mcp login {label} to sign in through the browser."
        )),
        LoginMode::StoredChildren(children) => Some(format!(
            "Next: save, then run /mcp login {label} to store secrets for {}.",
            children.join(", ")
        )),
        LoginMode::NotAvailable => None,
    }
}

/// Footer line naming the exact file written on save. The filename stays
/// visible even when the full path is wider than the panel.
fn writes_summary(config_path: &str, width: usize) -> String {
    let path = clean(config_path).replace('\n', " ");
    let full = format!("Writes to {path}");
    if 2 + full.chars().count() <= width {
        return full;
    }
    let mut parts: Vec<&str> = path.rsplit('/').take(2).collect();
    parts.reverse();
    let tail = parts.join("/");
    let name = path.rsplit('/').next().unwrap_or(&path);
    for candidate in [
        format!("Writes to …/{tail}"),
        format!("Writes to …/{name}"),
        format!("Writes: {name}"),
    ] {
        if 2 + candidate.chars().count() <= width {
            return candidate;
        }
    }
    let max = width.saturating_sub(2);
    if max == 0 {
        return String::new();
    }
    let chars: Vec<char> = format!("Writes: {name}").chars().collect();
    chars[chars.len().saturating_sub(max)..].iter().collect()
}

impl McpPanel {
    fn frame(&self, width: usize) -> Frame {
        let mut frame = match self.pages.last().copied().unwrap_or(Page::List) {
            Page::List => self.frame_list(width),
            Page::Actions => self.frame_actions(width),
            Page::Editor => self.frame_editor(width),
            Page::Confirm => self.frame_confirm(width),
            Page::Login => self.frame_login(width),
        };
        let limit = self.window_limit();
        if limit >= 10 {
            frame.lines.push(String::new());
        }
        if let Some(status) = &self.status {
            let message = format!("  {}", clean(status).replace('\n', " "));
            let line = if self.status_is_error() {
                styled(&message, width, DANGER)
            } else {
                muted(&message, width)
            };
            frame.lines.push(line);
            if limit >= 10 {
                frame.lines.push(String::new());
            }
        }
        frame.lines.push(muted(&format!("  {}", frame.hint), width));
        frame
    }

    fn frame_list(&self, width: usize) -> Frame {
        let limit = self.window_limit();
        let compact_head = limit < 6;
        let mut frame = Frame::new();
        frame.lines.push(styled("  MCP servers", width, TITLE));
        if !compact_head {
            frame.lines.push(String::new());
        }
        if let Some(error) = self.backend.config_error() {
            let message = clean(&error).replace('\n', " ");
            frame
                .lines
                .push(styled(&format!("  {message}"), width, DANGER));
            frame
                .lines
                .push(muted("  Fix mcp.toml, then reload.", width));
            if !compact_head {
                frame.lines.push(String::new());
            }
        }
        if self.servers.is_empty() && self.backend.config_error().is_none() {
            frame
                .lines
                .push(muted("  No MCP servers configured.", width));
            if !compact_head {
                frame.lines.push(String::new());
            }
        }
        // Keep the footer (status and hint) inside the window: rows yield
        // space to the status message at short heights instead of scrolling
        // the failure feedback off the bottom.
        let footer = if limit >= 10 {
            2 + if self.status.is_some() { 2 } else { 0 }
        } else {
            1 + usize::from(self.status.is_some())
        };
        let available = limit.saturating_sub(frame.lines.len() + footer);
        let visible = LIST_VISIBLE.min(available);
        for (index, row) in self.list.view_indexed(visible) {
            let line = frame.lines.len();
            if row.marker {
                frame.focus = line;
            }
            frame.rows.push((line, index));
            frame.lines.push(super::row_line(&row, width));
        }
        frame.hint = "↑↓ select    enter open    esc close".to_owned();
        frame
    }
}

impl McpPanel {
    fn frame_actions(&self, width: usize) -> Frame {
        let mut frame = Frame::new();
        let name = self.detail.clone().unwrap_or_default();
        frame
            .lines
            .push(styled(&format!("  MCP servers / {name}"), width, TITLE));
        frame.lines.push(String::new());
        if let Some(server) = self.servers.iter().find(|server| server.name == name) {
            let summary = clean(&format!(
                "{} · {} · {}",
                server.transport.label(),
                server.row_note(),
                server.auth
            ))
            .replace('\n', " ");
            frame.lines.push(muted(&format!("  {summary}"), width));
            if let Some(reason) = server.login.reason() {
                frame.lines.push(muted(
                    &format!("  {}", clean(reason).replace('\n', " ")),
                    width,
                ));
            }
            frame.lines.push(String::new());
        }
        for (index, row) in self.actions.view_indexed(ACTION_VISIBLE) {
            let line = frame.lines.len();
            if row.marker {
                frame.focus = line;
            }
            frame.rows.push((line, index));
            frame.lines.push(super::row_line(&row, width));
        }
        frame.hint = "↑↓ select    enter open    esc back".to_owned();
        frame
    }

    fn frame_confirm(&self, width: usize) -> Frame {
        let mut frame = Frame::new();
        // Very short windows drop the blank lines and details so the title,
        // prompt and both choices stay visible together.
        let limit = self.window_limit();
        let compact = limit < 8;
        frame
            .lines
            .push(styled("  Confirm MCP action", width, TITLE));
        if !compact {
            frame.lines.push(String::new());
        }
        let Some(action) = &self.confirm else {
            frame.hint = "esc back".to_owned();
            return frame;
        };
        let destructive = matches!(
            action,
            ConfirmAction::Remove(_)
                | ConfirmAction::Disable(_)
                | ConfirmAction::Logout(_)
                | ConfirmAction::DiscardEditor
        );
        let prompt = format!("  {}", action.prompt());
        let prompt = if destructive {
            styled(&prompt, width, DANGER)
        } else {
            styled(&prompt, width, TITLE)
        };
        frame.lines.push(prompt);
        if !compact && !self.confirm_details.is_empty() {
            // Keep the prompt and both choices inside the short scroll window:
            // every extra detail line pushes the selected row down, and once
            // the focus leaves the window the title and prompt scroll away.
            // Title, blank, prompt, blank, Cancel and the action use 6 lines,
            // and one row of slack keeps both rows inside the window when the
            // action is selected.
            let budget = limit.saturating_sub(7);
            if budget > 0 {
                if self.confirm_details.len() <= budget {
                    for detail in &self.confirm_details {
                        // Argv and URLs come from the file: never render raw
                        // control sequences, even before the user confirms.
                        frame.lines.push(muted(
                            &format!("  {}", clean(detail).replace('\n', " ")),
                            width,
                        ));
                    }
                } else {
                    for detail in self.confirm_details.iter().take(budget - 1) {
                        frame.lines.push(muted(
                            &format!("  {}", clean(detail).replace('\n', " ")),
                            width,
                        ));
                    }
                    let hidden = self.confirm_details.len() - (budget - 1);
                    frame
                        .lines
                        .push(muted(&format!("  … {hidden} more"), width));
                }
            }
        }
        if !compact {
            frame.lines.push(String::new());
        }
        let labels = ["Cancel", action.confirm_label()];
        let selected = self.confirm_select.selected();
        for (index, label) in labels.iter().enumerate() {
            let view = super::components::RowView {
                marker: index == selected,
                checkbox: None,
                label: (*label).to_owned(),
                note: String::new(),
            };
            let line = frame.lines.len();
            if index == selected {
                frame.focus = line;
            }
            frame.rows.push((line, index));
            frame.lines.push(super::row_line(&view, width));
        }
        frame.hint = "↑↓ select    enter confirm    esc cancel".to_owned();
        frame
    }

    fn frame_login(&self, width: usize) -> Frame {
        let mut frame = Frame::new();
        let Some(page) = &self.login else {
            frame.lines.push(styled("  MCP servers", width, TITLE));
            frame.hint = "esc back".to_owned();
            return frame;
        };
        match page {
            LoginPage::Token {
                name,
                reviewed,
                secret,
            } => {
                frame.lines.push(styled(
                    &format!("  MCP servers / {name} / Sign in"),
                    width,
                    TITLE,
                ));
                frame.lines.push(String::new());
                frame.lines.push(muted("  Enter token", width));
                let line = frame.lines.len();
                frame.lines.push(styled(
                    &format!("  {}▏", secret_caret(secret)),
                    width,
                    ACCENT,
                ));
                frame.focus = line;
                let details: Vec<String> = review_details(reviewed)
                    .into_iter()
                    .filter(|detail| {
                        detail.starts_with("Endpoint:") || detail.starts_with("Authentication:")
                    })
                    .collect();
                if !details.is_empty() {
                    frame.lines.push(String::new());
                    for detail in details {
                        frame.lines.push(muted(
                            &format!("  {}", clean(&detail).replace('\n', " ")),
                            width,
                        ));
                    }
                }
                frame.hint = "enter save    esc cancel".to_owned();
            }
            LoginPage::ChildToken {
                name,
                reviewed,
                child,
                secret,
            } => {
                frame.lines.push(styled(
                    &format!("  MCP servers / {name} / Sign in"),
                    width,
                    TITLE,
                ));
                frame.lines.push(String::new());
                frame
                    .lines
                    .push(muted(&format!("  Token for {child}"), width));
                let line = frame.lines.len();
                frame.lines.push(styled(
                    &format!("  {}▏", secret_caret(secret)),
                    width,
                    ACCENT,
                ));
                frame.focus = line;
                let details: Vec<String> = review_details(reviewed)
                    .into_iter()
                    .filter(|detail| {
                        detail.starts_with("Program:") || detail.starts_with("Environment:")
                    })
                    .collect();
                if !details.is_empty() {
                    frame.lines.push(String::new());
                    for detail in details {
                        frame.lines.push(muted(
                            &format!("  {}", clean(&detail).replace('\n', " ")),
                            width,
                        ));
                    }
                }
                let multi = matches!(
                    reviewed.login_mode(),
                    LoginMode::StoredChildren(children) if children.len() > 1
                );
                frame.hint = if multi {
                    "enter save    esc back".to_owned()
                } else {
                    "enter save    esc cancel".to_owned()
                };
            }
            LoginPage::ChooseChild { name, list, .. } => {
                frame.lines.push(styled(
                    &format!("  MCP servers / {name} / Sign in"),
                    width,
                    TITLE,
                ));
                frame.lines.push(String::new());
                frame.lines.push(muted("  Select stored variable", width));
                for (index, row) in list.view_indexed(LOGIN_VISIBLE) {
                    let line = frame.lines.len();
                    if row.marker {
                        frame.focus = line;
                    }
                    frame.rows.push((line, index));
                    frame.lines.push(super::row_line(&row, width));
                }
                frame.hint = "↑↓ select    enter continue    esc cancel".to_owned();
            }
            LoginPage::OAuth {
                name,
                url,
                lines,
                started,
                ..
            } => {
                frame.lines.push(styled(
                    &format!("  MCP servers / {name} / Sign in"),
                    width,
                    TITLE,
                ));
                let heading = if *started {
                    "Waiting for browser sign-in…"
                } else {
                    "Starting sign-in…"
                };
                frame.lines.push(muted(&format!("  {heading}"), width));
                if let Some(url) = url {
                    frame
                        .lines
                        .push(muted("  Open this URL in your browser:", width));
                    let line = frame.lines.len();
                    frame.lines.push(muted(&format!("  {}", clean(url)), width));
                    frame.focus = line;
                }
                // The standalone authorize URL is rendered above; keep the
                // Resource/Issuer/Scopes and progress lines as details. Lines
                // are filtered by shape, not by substring, so a labelled
                // endpoint URL elsewhere never suppresses useful context.
                let extra: Vec<&String> = lines
                    .iter()
                    .filter(|line| {
                        let text = line.trim();
                        text != "Waiting for browser sign-in…"
                            && !text.starts_with("http://")
                            && !text.starts_with("https://")
                    })
                    .collect();
                if !extra.is_empty() {
                    for line in extra {
                        frame.lines.push(muted(
                            &format!("  {}", clean(line).replace('\n', " ")),
                            width,
                        ));
                    }
                }
                frame.hint = "esc cancel".to_owned();
            }
        }
        frame
    }

    fn click_row(&self, row: usize) -> Option<usize> {
        let local = row.checked_sub(self.top)?;
        if local == 0 || local > self.viewport_height {
            return None;
        }
        let content_line = (local - 1).saturating_add(self.scroll);
        let frame = self.frame(self.last_width);
        frame
            .rows
            .iter()
            .find(|(line, _)| *line == content_line)
            .map(|(_, row)| *row)
    }
}

impl McpPanel {
    fn frame_editor(&self, width: usize) -> Frame {
        let mut frame = Frame::new();
        let Some(editor) = &self.editor else {
            frame.lines.push(styled("  MCP server", width, TITLE));
            frame.hint = "esc back".to_owned();
            return frame;
        };
        let action = if editor.session.existing {
            "Edit server"
        } else {
            "Add server"
        };
        let step_label = editor.step.label();
        let full_title = format!("  MCP servers / {action} / {step_label}");
        let compact_title = format!("  {action} / {step_label}");
        let mut title = if full_title.chars().count() + 8 <= width {
            full_title
        } else if compact_title.chars().count() + 8 <= width {
            compact_title
        } else {
            format!("  {step_label}")
        };
        if let Some((position, total)) = editor.position() {
            title = super::pad_column(&title, &format!("{position}/{total}"), 0, width);
        }
        let compact_layout = self.window_limit() < 12;
        frame.lines.push(styled(&title, width, TITLE));
        if !compact_layout {
            frame.lines.push(String::new());
        }
        if editor.is_text_step() && !editor.entry_input {
            let label = match editor.step {
                Step::Name => "Server name",
                Step::Command => "Program",
                Step::Url => "URL",
                Step::StartupTimeout => "Startup timeout (ms)",
                Step::CallTimeout => "Call timeout (ms)",
                Step::AuthSource => "Environment variable name",
                Step::AuthClientId => "OAuth client ID (optional)",
                _ => "",
            };
            frame.lines.push(muted(&format!("  {label}"), width));
            let line = frame.lines.len();
            frame.lines.push(styled(
                &format!("  {}▏", editor.input.value()),
                width,
                ACCENT,
            ));
            frame.focus = line;
            if editor.step == Step::Name && !self.status_is_error() {
                frame
                    .lines
                    .push(muted("  Server names match [a-z][a-z0-9_-]{0,31}", width));
            } else if editor.step == Step::AuthClientId {
                frame.lines.push(muted(
                    "  Leave blank to register a client automatically",
                    width,
                ));
            }
        } else {
            let config_path = self.backend.config_path();
            let limit = self.window_limit();
            editor_body(
                editor,
                &mut frame,
                width,
                &config_path,
                limit,
                self.status.is_some(),
                compact_layout,
            );
        }
        frame.hint = editor_hint(editor);
        frame
    }
}

fn editor_hint(editor: &Editor) -> String {
    if editor.entry_input {
        return "enter save    esc cancel".to_owned();
    }
    match editor.step {
        Step::Name
        | Step::Transport
        | Step::Command
        | Step::Url
        | Step::Auth
        | Step::AuthSource
        | Step::AuthClientId
        | Step::StartupTimeout
        | Step::CallTimeout
        | Step::Protocol
        | Step::ToolFilter => "↑↓ select    enter continue    esc back".to_owned(),
        Step::Args | Step::Env | Step::Tools => {
            "↑↓ select    enter edit    delete remove    esc back".to_owned()
        }
        Step::Options => "↑↓ select    enter change    esc back".to_owned(),
        Step::Review => "↑↓ select    enter confirm    esc back".to_owned(),
    }
}

fn editor_body(
    editor: &Editor,
    frame: &mut Frame,
    width: usize,
    config_path: &str,
    limit: usize,
    has_status: bool,
    compact_layout: bool,
) {
    let label = match editor.step {
        Step::Transport => Some("Select transport"),
        Step::Auth => Some("Select authentication"),
        Step::Protocol => Some("Select protocol version"),
        Step::ToolFilter => Some("Select tool filter"),
        Step::Options => Some("Server options"),
        Step::Args => Some("Arguments"),
        Step::Env => Some("Environment mappings"),
        Step::Tools => Some("Allowed tools"),
        Step::Review => Some("Review and save"),
        _ => None,
    };
    if let Some(label) = label {
        frame.lines.push(muted(&format!("  {label}"), width));
        if !compact_layout {
            frame.lines.push(String::new());
        }
    }
    if editor.entry_input {
        let entry_label = match editor.step {
            Step::Args => {
                if editor.editing.is_some() {
                    "Edit argument"
                } else {
                    "New argument"
                }
            }
            Step::Env => "Mapping (CHILD=SOURCE or @stored)",
            Step::Tools => "Tool name",
            _ => "Entry",
        };
        frame.lines.push(muted(&format!("  {entry_label}"), width));
        let line = frame.lines.len();
        frame.lines.push(styled(
            &format!("  {}▏", editor.input.value()),
            width,
            ACCENT,
        ));
        frame.focus = line;
        frame.lines.push(String::new());
    }
    if editor.step == Step::Review {
        let draft = &editor.session.draft;
        let details: Vec<String> = review_details(draft)
            .into_iter()
            .map(|detail| format!("  {}", clean(&detail)))
            .collect();
        let warning: Vec<String> = if matches!(draft.login_mode(), LoginMode::StoredChildren(_)) {
            vec![
                "  Stored secrets are bound to the program, arguments and environment;".to_owned(),
                "  changing them requires signing in again.".to_owned(),
            ]
        } else {
            Vec::new()
        };
        let next_hint = next_step_hint(draft).map(|hint| format!("  {hint}"));
        let writes = format!("  {}", writes_summary(config_path, width));
        // Reserve the review action rows and the footer/hint lines added by
        // `frame()` so short windows never scroll the breadcrumb or hint away.
        let editor_rows = editor.list.rows.len().min(EDIT_VISIBLE);
        let trailing = 2 + if has_status { 2 } else { 0 } + editor_rows;
        let full_len = details.len()
            + if warning.is_empty() {
                0
            } else {
                warning.len() + 1
            }
            + if next_hint.is_some() { 2 } else { 0 }
            + 3;
        if frame.lines.len() + full_len + trailing <= limit {
            for detail in &details {
                frame.lines.push(muted(detail, width));
            }
            if !warning.is_empty() {
                frame.lines.push(String::new());
                for line in &warning {
                    frame.lines.push(muted(line, width));
                }
            }
            if let Some(hint) = &next_hint {
                frame.lines.push(String::new());
                frame.lines.push(muted(hint, width));
            }
            frame.lines.push(String::new());
            frame.lines.push(muted(&writes, width));
            frame.lines.push(String::new());
        } else {
            // Short windows keep the breadcrumb, heading and hint together:
            // reserve the footer lines first, then fit as many details as the
            // remaining budget allows with an explicit overflow marker.
            let budget = limit.saturating_sub(frame.lines.len() + trailing);
            let mut left = budget;
            let mut take_writes = false;
            let mut take_hint = false;
            let mut take_warning = 0;
            if left >= 1 {
                take_writes = true;
                left -= 1;
            }
            if left >= 1 && next_hint.is_some() {
                take_hint = true;
                left -= 1;
            }
            if left >= 1 && !warning.is_empty() {
                take_warning = 1;
                left -= 1;
            }
            if left >= 1 && warning.len() > 1 {
                take_warning = 2;
                left -= 1;
            }
            let mut lines: Vec<String> = Vec::new();
            if details.len() <= left {
                lines.extend(details.iter().cloned());
            } else if left >= 2 {
                let show = left - 1;
                lines.extend(details.iter().take(show).cloned());
                lines.push(format!("  … {} more", details.len() - show));
            } else if left == 1 && !details.is_empty() {
                lines.push(details[0].clone());
            }
            lines.extend(warning.into_iter().take(take_warning));
            if take_hint && let Some(hint) = next_hint {
                lines.push(hint);
            }
            if take_writes {
                lines.push(writes);
            }
            for line in lines {
                frame.lines.push(muted(&line, width));
            }
        }
    }
    for (index, row) in editor.list.view_indexed(EDIT_VISIBLE) {
        let line = frame.lines.len();
        if row.marker && !editor.entry_input {
            frame.focus = line;
        }
        frame.rows.push((line, index));
        frame.lines.push(super::row_line(&row, width));
    }
}

/// Single-use MCP tool approval view. It shows the exact reviewed destination,
/// tool and arguments; timeout, revocation or loss of the view denies it.
pub struct ApprovalPanel {
    backend: McpHandle,
    view: ApprovalView,
    parser: KeyParser,
    confirm: Confirm,
    decided: bool,
    gone: bool,
    last_remaining: u64,
    rows: usize,
    max_height: Option<usize>,
    top: usize,
    viewport_height: usize,
    scroll: usize,
    last_width: usize,
}

impl fmt::Debug for ApprovalPanel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ApprovalPanel")
            .field("id", &self.view.id)
            .field("server", &self.view.server)
            .field("tool", &self.view.tool)
            .finish_non_exhaustive()
    }
}

impl ApprovalPanel {
    pub fn new(backend: McpHandle, view: ApprovalView) -> Self {
        let last_remaining = view.remaining_secs(Instant::now());
        Self {
            backend,
            view,
            parser: KeyParser::new(),
            confirm: Confirm::new(),
            decided: false,
            gone: false,
            last_remaining,
            rows: UNBOUNDED_ROWS,
            max_height: None,
            top: 0,
            viewport_height: usize::MAX,
            scroll: 0,
            last_width: DEFAULT_WIDTH,
        }
    }

    pub fn id(&self) -> u64 {
        self.view.id
    }

    pub fn set_backspace_is_bs(&mut self, value: bool) {
        self.parser.set_backspace_is_bs(value);
    }

    pub fn set_rows(&mut self, rows: usize) {
        self.rows = rows.max(1);
        self.max_height = None;
    }

    pub fn set_max_height(&mut self, max_height: usize) {
        self.max_height = Some(max_height.max(1));
    }

    pub fn set_bounds(&mut self, top: usize, height: usize, scroll: usize, width: usize) {
        self.top = top;
        self.viewport_height = height;
        self.scroll = scroll;
        self.last_width = width;
    }

    /// Re-read the pending head; true when the view or countdown changed.
    pub fn refresh(&mut self) -> bool {
        let mut redraw = false;
        match self.backend.approval() {
            Some(head) if head.id == self.view.id => {
                if head != self.view {
                    self.view = head;
                    redraw = true;
                }
                self.gone = false;
            }
            _ => {
                if !self.gone {
                    self.gone = true;
                    redraw = true;
                }
            }
        }
        let remaining = self.view.remaining_secs(Instant::now());
        if remaining != self.last_remaining {
            self.last_remaining = remaining;
            redraw = true;
        }
        redraw
    }

    /// True when this view is no longer the backend's pending head.
    pub fn gone(&self) -> bool {
        self.gone
            || self
                .backend
                .approval()
                .is_none_or(|head| head.id != self.view.id)
            || self.view.remaining_secs(Instant::now()) == 0
    }

    pub fn poll(&mut self) -> bool {
        self.refresh()
    }

    pub fn busy(&self) -> bool {
        false
    }

    pub fn escape_pending(&self) -> bool {
        self.parser.escape_pending()
    }
}

impl ApprovalPanel {
    pub fn input_bytes(&mut self, bytes: &[u8]) -> (PanelOutcome, usize) {
        for (index, byte) in bytes.iter().enumerate() {
            let keys = self.parser.push(std::slice::from_ref(byte));
            let outcome = self.handle_keys(&keys);
            if outcome != PanelOutcome::Open {
                return (outcome, index + 1);
            }
        }
        (PanelOutcome::Open, bytes.len())
    }

    pub fn expire_escape(&mut self) -> (PanelOutcome, bool) {
        if !self.parser.escape_pending() {
            return (PanelOutcome::Open, false);
        }
        let keys = self.parser.flush();
        (self.handle_keys(&keys), !keys.is_empty())
    }

    fn handle_keys(&mut self, keys: &[Key]) -> PanelOutcome {
        for &key in keys {
            match key {
                Key::Up | Key::Down | Key::MouseWheelUp | Key::MouseWheelDown => {
                    self.confirm.up();
                }
                Key::Click { row, .. } => {
                    if let Some(index) = self.click_row(row)
                        && index < 2
                    {
                        self.confirm.selected = index;
                    }
                }
                Key::Enter => {
                    let approve = !self.confirm.is_cancel();
                    self.decide(approve);
                    return PanelOutcome::Close;
                }
                Key::Esc | Key::CtrlC => {
                    self.decide(false);
                    return PanelOutcome::Close;
                }
                Key::CtrlD => {
                    self.decide(false);
                    return PanelOutcome::Exit;
                }
                _ => {}
            }
        }
        PanelOutcome::Open
    }
    /// Single-use: only the first decision reaches the backend. A view that is
    /// no longer pending (expired, revoked or replaced) can never approve, so
    /// a late key press only ever records a deny.
    fn decide(&mut self, approve: bool) {
        if self.decided {
            return;
        }
        self.decided = true;
        let approve = approve && !self.gone();
        self.backend.decide(self.view.id, approve);
    }
}

impl ApprovalPanel {
    fn frame(&self, width: usize) -> Frame {
        let mut frame = Frame::new();
        frame
            .lines
            .push(styled("  MCP tool approval", width, TITLE));
        frame.lines.push(String::new());
        for detail in [
            format!("Server: {}", clean(&self.view.server)),
            format!("Tool: {}", clean(&self.view.tool)),
            format!("Alias: {}", clean(&self.view.alias)),
            format!("Destination: {}", clean(&self.view.destination)),
            format!("Generation: {}", self.view.generation),
        ] {
            frame
                .lines
                .push(muted(&format!("  {}", detail.replace('\n', " ")), width));
        }
        let remaining = self.view.remaining_secs(Instant::now());
        frame
            .lines
            .push(muted(&format!("  Expires in {remaining}s"), width));
        frame.lines.push(String::new());
        frame.lines.push(muted("  Arguments", width));
        let arguments = clean(&self.view.arguments);
        if arguments.trim().is_empty() {
            frame.lines.push(muted("    (none)", width));
        } else {
            for (count, line) in arguments.lines().enumerate() {
                if count == 8 {
                    frame.lines.push(muted("    …", width));
                    break;
                }
                frame.lines.push(muted(&format!("    {line}"), width));
            }
        }
        frame.lines.push(String::new());
        let labels = ["Deny", "Approve"];
        let selected = self.confirm.selected();
        for (index, label) in labels.iter().enumerate() {
            let view = super::components::RowView {
                marker: index == selected,
                checkbox: None,
                label: (*label).to_owned(),
                note: String::new(),
            };
            let line = frame.lines.len();
            if index == selected {
                frame.focus = line;
            }
            frame.rows.push((line, index));
            frame.lines.push(super::row_line(&view, width));
        }
        frame.hint = "↑↓ select    enter confirm    esc deny".to_owned();
        frame
    }

    fn window_limit(&self) -> usize {
        match self.max_height {
            Some(limit) => limit.max(1),
            None => (self.rows.saturating_mul(3) / 5).max(1),
        }
    }

    fn window_offset(&self, frame: &Frame) -> usize {
        let limit = self.window_limit();
        let len = frame.lines.len();
        if len <= limit {
            return 0;
        }
        let start = if frame.focus >= limit {
            frame.focus + 1 - limit
        } else {
            0
        };
        start.min(len - limit)
    }

    pub fn desired_height_at(&self, width: usize) -> usize {
        self.frame(width).lines.len()
    }

    pub fn lines(&self, width: usize) -> Vec<String> {
        let frame = self.frame(width);
        let limit = self.window_limit();
        if frame.lines.len() <= limit {
            return frame.lines;
        }
        let start = self.window_offset(&frame);
        frame.lines.into_iter().skip(start).take(limit).collect()
    }

    pub fn scrollbar(&self, width: usize, _height: usize) -> PanelScrollbar {
        let frame = self.frame(width);
        let limit = self.window_limit().min(frame.lines.len().max(1));
        PanelScrollbar {
            top: self.window_offset(&frame),
            total: frame.lines.len().max(limit),
            start_row: 0,
            visible: limit,
        }
    }

    fn click_row(&self, row: usize) -> Option<usize> {
        let local = row.checked_sub(self.top)?;
        if local == 0 || local > self.viewport_height {
            return None;
        }
        let content_line = (local - 1).saturating_add(self.scroll);
        let frame = self.frame(self.last_width);
        frame
            .rows
            .iter()
            .find(|(line, _)| *line == content_line)
            .map(|(_, row)| *row)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chat::mcp::DraftFieldError;
    use crate::chat::mcp::LoginState;
    use crate::chat::mcp::ServerState;
    use crate::chat::mcp::tests::FakeMcp;
    use std::sync::Arc;
    use std::time::Duration;

    fn open(backend: &Arc<FakeMcp>, link: DeepLink) -> McpPanel {
        McpPanel::open(backend.clone(), link)
    }

    fn text(panel: &McpPanel, width: usize) -> String {
        panel.lines(width).join("\n")
    }

    fn keys(panel: &mut McpPanel, bytes: &[u8]) -> PanelOutcome {
        panel.input_bytes(bytes).0
    }

    fn wait(panel: &mut McpPanel) {
        for _ in 0..2000 {
            panel.poll();
            if panel.worker.is_none() {
                return;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        panic!("background task did not complete");
    }

    fn draft(name: &str) -> McpDraft {
        let mut draft = McpDraft::new(name);
        draft.command = "/bin/docs-mcp".to_owned();
        draft
    }

    fn approval_view(id: u64, deadline: Instant) -> ApprovalView {
        ApprovalView {
            id,
            server: "docs".into(),
            tool: "search".into(),
            alias: "mcp__docs__abc".into(),
            destination: "https://docs.example.org/mcp".into(),
            generation: 3,
            arguments: "{\"q\":\"x\"}".into(),
            deadline,
        }
    }

    #[test]
    fn list_shows_states_actions_and_config_errors() {
        let backend = FakeMcp::new()
            .with_server("docs", Transport::Http, ServerState::Ready { tools: 2 })
            .with_server("local", Transport::Stdio, ServerState::Untrusted)
            .with_server(
                "broken",
                Transport::Stdio,
                ServerState::Failed {
                    reason: "boom".into(),
                },
            );
        let panel = open(&backend, DeepLink::List);
        let screen = text(&panel, 80);
        for needle in [
            "MCP servers",
            "docs",
            "ready · 2 tools",
            "local",
            "untrusted",
            "broken",
            "failed · boom",
            "Add server",
            "Reload configuration",
            "mcp.toml",
        ] {
            assert!(screen.contains(needle), "{needle}\n{screen}");
        }
        backend.state.lock().unwrap().config_error = Some("mcp.toml line 2: bad value".into());
        let panel = open(&backend, DeepLink::List);
        let screen = text(&panel, 80);
        assert!(screen.contains("mcp.toml line 2: bad value"), "{screen}");
        assert!(
            screen.contains("No MCP servers") || screen.contains("docs"),
            "{screen}"
        );
    }

    #[test]
    fn list_opens_server_actions_and_escape_closes() {
        let backend = FakeMcp::new()
            .with_server("docs", Transport::Http, ServerState::Ready { tools: 1 })
            .with_draft(draft("docs"));
        let mut panel = open(&backend, DeepLink::List);
        assert_eq!(keys(&mut panel, b"\r"), PanelOutcome::Open);
        let screen = text(&panel, 80);
        for needle in [
            "MCP servers / docs",
            "Connect",
            "Test configuration",
            "Edit",
            "Edit authentication",
            "Disable",
            "Remove",
            "Back",
        ] {
            assert!(screen.contains(needle), "{needle}\n{screen}");
        }
        assert_eq!(keys(&mut panel, b"\x1b"), PanelOutcome::Open);
        panel.expire_escape();
        assert_eq!(panel.pages.last(), Some(&Page::List));
        assert_eq!(keys(&mut panel, b"\x1b"), PanelOutcome::Open);
        let (outcome, handled) = panel.expire_escape();
        assert!(handled);
        assert_eq!(outcome, PanelOutcome::Close);
    }

    #[test]
    fn remove_requires_named_confirmation_defaulting_to_cancel() {
        let backend = FakeMcp::new()
            .with_server("docs", Transport::Stdio, ServerState::Untrusted)
            .with_draft(draft("docs"));
        let mut panel = open(&backend, DeepLink::Remove("docs".into()));
        let screen = text(&panel, 80);
        assert!(screen.contains("Remove server \"docs\"?"), "{screen}");
        assert!(screen.contains("Cancel"), "{screen}");
        assert_eq!(keys(&mut panel, b"\r"), PanelOutcome::Open);
        assert!(backend.state.lock().unwrap().removed.is_empty());
        assert!(!panel.take_mcp_change());
        let mut panel = open(&backend, DeepLink::Remove("docs".into()));
        keys(&mut panel, b"\x1b[B");
        keys(&mut panel, b"\r");
        wait(&mut panel);
        assert_eq!(backend.state.lock().unwrap().removed, ["docs"]);
        assert!(panel.take_mcp_change());
        assert_eq!(panel.pages.last(), Some(&Page::List));
    }

    #[test]
    fn stale_remove_keeps_confirmation_open_with_the_message() {
        let backend = FakeMcp::new()
            .with_server("docs", Transport::Stdio, ServerState::Untrusted)
            .with_draft(draft("docs"));
        backend.state.lock().unwrap().fail_remove =
            Some("configuration changed on disk; reload and retry".into());
        let mut panel = open(&backend, DeepLink::Remove("docs".into()));
        keys(&mut panel, b"\x1b[B");
        keys(&mut panel, b"\r");
        wait(&mut panel);
        assert_eq!(panel.pages.last(), Some(&Page::Confirm));
        assert!(
            panel
                .status
                .as_deref()
                .unwrap_or("")
                .contains("configuration changed"),
            "{:?}",
            panel.status
        );
        assert!(!panel.take_mcp_change());
    }

    #[test]
    fn disable_requires_confirmation_and_enable_applies_directly() {
        let backend = FakeMcp::new()
            .with_server("docs", Transport::Stdio, ServerState::Untrusted)
            .with_draft(draft("docs"));
        let mut panel = open(&backend, DeepLink::Disable("docs".into()));
        let screen = text(&panel, 80);
        assert!(screen.contains("Disable server \"docs\"?"), "{screen}");
        keys(&mut panel, b"\r");
        assert!(backend.state.lock().unwrap().enabled_calls.is_empty());

        let mut panel = open(&backend, DeepLink::Disable("docs".into()));
        keys(&mut panel, b"\x1b[B");
        keys(&mut panel, b"\r");
        wait(&mut panel);
        assert_eq!(
            backend.state.lock().unwrap().enabled_calls,
            [("docs".to_owned(), false)]
        );
        assert!(panel.take_mcp_change());

        let mut panel = open(&backend, DeepLink::Enable("docs".into()));
        wait(&mut panel);
        assert_eq!(
            backend.state.lock().unwrap().enabled_calls.last(),
            Some(&("docs".to_owned(), true))
        );
        assert!(panel.take_mcp_change());
    }

    #[test]
    fn test_review_shows_program_argv_and_env_reference_before_running() {
        let mut reviewed = draft("docs");
        reviewed.args = vec!["--read-only".into()];
        reviewed.env = vec![("APP_KEY".into(), "LOCAL_MCP_KEY".into())];
        let backend = FakeMcp::new().with_draft(reviewed);
        let mut panel = open(&backend, DeepLink::Test("docs".into()));
        let screen = text(&panel, 80);
        for needle in [
            "Test server \"docs\"?",
            "Program: /bin/docs-mcp",
            "Arguments: --read-only",
            "Environment: APP_KEY ← LOCAL_MCP_KEY",
            "Cancel",
        ] {
            assert!(screen.contains(needle), "{needle}\n{screen}");
        }
        keys(&mut panel, b"\r");
        assert!(backend.state.lock().unwrap().tests.is_empty());
        assert_eq!(panel.pages.last(), Some(&Page::List));

        let mut panel = open(&backend, DeepLink::Test("docs".into()));
        keys(&mut panel, b"\x1b[B");
        keys(&mut panel, b"\r");
        wait(&mut panel);
        assert_eq!(backend.state.lock().unwrap().tests, ["docs"]);
        assert!(!panel.take_mcp_change());
    }

    #[test]
    fn connect_review_shows_endpoint_and_auth_reference_only() {
        let mut expected = McpDraft::new("remote");
        expected.clear_for(Transport::Http);
        expected.url = "https://docs.example.org/mcp".into();
        expected.auth = DraftAuth::BearerEnv("DOCS_TOKEN".into());
        let backend = FakeMcp::new()
            .with_server("remote", Transport::Http, ServerState::Untrusted)
            .with_draft(expected);
        let mut panel = open(&backend, DeepLink::Test("remote".into()));
        let screen = text(&panel, 80);
        for needle in [
            "Test server \"remote\"?",
            "Endpoint: https://docs.example.org/mcp",
            "Authentication: Bearer token from DOCS_TOKEN",
        ] {
            assert!(screen.contains(needle), "{needle}\n{screen}");
        }
        assert!(!screen.contains("DOCS_TOKEN="), "{screen}");
        keys(&mut panel, b"\r");
        assert!(backend.state.lock().unwrap().tests.is_empty());

        let mut panel = open(&backend, DeepLink::List);
        keys(&mut panel, b"\r");
        assert_eq!(panel.pages.last(), Some(&Page::Actions));
        assert!(text(&panel, 80).contains("Edit authentication"));
        keys(&mut panel, b"\r");
        let screen = text(&panel, 80);
        for needle in [
            "Connect and trust server \"remote\"?",
            "Endpoint: https://docs.example.org/mcp",
            "Authentication: Bearer token from DOCS_TOKEN",
            "Cancel",
        ] {
            assert!(screen.contains(needle), "{needle}\n{screen}");
        }
        keys(&mut panel, b"\r");
        assert!(backend.state.lock().unwrap().connects.is_empty());
        assert_eq!(panel.pages.last(), Some(&Page::Actions));
        keys(&mut panel, b"\r");
        keys(&mut panel, b"\x1b[B");
        keys(&mut panel, b"\r");
        wait(&mut panel);
        assert_eq!(backend.state.lock().unwrap().connects, ["remote"]);
        assert!(!panel.take_mcp_change());
    }

    #[test]
    fn add_editor_validates_edits_and_saves_the_draft() {
        let backend = FakeMcp::new();
        let mut panel = open(&backend, DeepLink::Add { name: None });
        assert!(text(&panel, 80).contains("Add server / Name"));
        keys(&mut panel, b"Bad Name");
        keys(&mut panel, b"\r");
        assert_eq!(panel.editor.as_ref().unwrap().step, Step::Name);
        assert!(
            panel
                .status
                .as_deref()
                .unwrap_or("")
                .contains("Server names"),
            "{:?}",
            panel.status
        );
        let screen = text(&panel, 80);
        assert!(screen.contains("\x1b[31m"), "{screen}");
        assert_eq!(screen.matches("Server names").count(), 1, "{screen}");
        keys(&mut panel, b"\x03");
        assert!(panel.editor.as_ref().unwrap().input.is_empty());
        keys(&mut panel, b"docs");
        keys(&mut panel, b"\r");
        assert_eq!(panel.editor.as_ref().unwrap().step, Step::Transport);
        keys(&mut panel, b"\r");
        assert_eq!(panel.editor.as_ref().unwrap().step, Step::Command);
        keys(&mut panel, b"/bin/docs-mcp");
        keys(&mut panel, b"\r");
        assert_eq!(panel.editor.as_ref().unwrap().step, Step::Args);
        keys(&mut panel, b"\r");
        assert!(panel.editor.as_ref().unwrap().entry_input);
        keys(&mut panel, b"--read-only");
        keys(&mut panel, b"\r");
        assert_eq!(
            panel.editor.as_ref().unwrap().session.draft.args,
            ["--read-only"]
        );
        keys(&mut panel, b"\x1b[F");
        keys(&mut panel, b"\r");
        assert_eq!(panel.editor.as_ref().unwrap().step, Step::Env);
        keys(&mut panel, b"\x1b[H");
        keys(&mut panel, b"\r");
        keys(&mut panel, b"APP_KEY=LOCAL_MCP_KEY");
        keys(&mut panel, b"\r");
        assert_eq!(
            panel.editor.as_ref().unwrap().session.draft.env,
            [("APP_KEY".to_owned(), "LOCAL_MCP_KEY".to_owned())]
        );
        keys(&mut panel, b"\x1b[F");
        keys(&mut panel, b"\r");
        assert_eq!(panel.editor.as_ref().unwrap().step, Step::Options);
        // The Options page opens on its first row, not on a carried-over
        // `Continue`; End selects `Continue` explicitly.
        assert_eq!(
            panel
                .editor
                .as_ref()
                .unwrap()
                .list
                .selected_row()
                .unwrap()
                .label,
            "Enabled"
        );
        keys(&mut panel, b"\x1b[F");
        keys(&mut panel, b"\r");
        assert_eq!(panel.editor.as_ref().unwrap().step, Step::Review);
        assert!(panel.editor.as_ref().unwrap().session.draft.enabled);
        let screen = text(&panel, 80);
        for needle in [
            "Review and save",
            "Program: /bin/docs-mcp",
            "Arguments: --read-only",
            "Environment: APP_KEY ← LOCAL_MCP_KEY",
            "Writes to ~/.config/nexi-agent/mcp.toml",
            "Save server",
        ] {
            assert!(screen.contains(needle), "{needle}\n{screen}");
        }
        keys(&mut panel, b"\r");
        wait(&mut panel);
        let saved = backend.state.lock().unwrap().saved.clone();
        assert_eq!(saved.len(), 1);
        let entry = &saved[0];
        assert_eq!(entry.name, "docs");
        assert_eq!(entry.transport, Transport::Stdio);
        assert_eq!(entry.command, "/bin/docs-mcp");
        assert_eq!(entry.args, ["--read-only"]);
        assert_eq!(
            entry.env,
            [("APP_KEY".to_owned(), "LOCAL_MCP_KEY".to_owned())]
        );
        assert!(entry.enabled);
        assert!(panel.editor.is_none());
        assert_eq!(panel.pages.last(), Some(&Page::List));
        assert_eq!(panel.status.as_deref(), Some("Saved docs"));
        assert!(panel.take_mcp_change());
    }

    #[test]
    fn conflict_retains_the_draft_and_offers_reload_or_cancel() {
        let backend = FakeMcp::new().with_draft(draft("docs")).set_conflict(true);
        let mut panel = open(&backend, DeepLink::Edit("docs".into()));
        {
            let editor = panel.editor.as_mut().unwrap();
            editor.step = Step::Review;
            editor.enter_step();
            editor.dirty = true;
        }
        keys(&mut panel, b"\r");
        wait(&mut panel);
        assert_eq!(panel.pages.last(), Some(&Page::Confirm));
        let screen = text(&panel, 80);
        for needle in ["changed on disk", "Reload from file", "Cancel"] {
            assert!(screen.contains(needle), "{needle}\n{screen}");
        }
        assert!(panel.editor.is_some());
        assert!(backend.state.lock().unwrap().saved.is_empty());
        keys(&mut panel, b"\x1b");
        panel.expire_escape();
        assert_eq!(panel.pages.last(), Some(&Page::Editor));
        assert!(panel.editor.as_ref().unwrap().dirty);

        backend.set_conflict(false);
        keys(&mut panel, b"\r");
        wait(&mut panel);
        assert!(panel.editor.is_none());
        assert_eq!(backend.state.lock().unwrap().saved.len(), 1);
        assert_eq!(panel.status.as_deref(), Some("Saved docs"));
    }

    #[test]
    fn switching_transport_confirms_before_clearing_other_fields() {
        let mut existing = draft("docs");
        existing.args = vec!["--x".into()];
        let backend = FakeMcp::new().with_draft(existing);
        let mut panel = open(&backend, DeepLink::Edit("docs".into()));
        keys(&mut panel, b"\r");
        assert_eq!(panel.editor.as_ref().unwrap().step, Step::Transport);
        keys(&mut panel, b"\x1b[B");
        keys(&mut panel, b"\r");
        assert_eq!(panel.pages.last(), Some(&Page::Confirm));
        let screen = text(&panel, 80);
        assert!(screen.contains("Switch to http?"), "{screen}");
        keys(&mut panel, b"\r");
        assert_eq!(panel.pages.last(), Some(&Page::Editor));
        assert_eq!(
            panel.editor.as_ref().unwrap().session.draft.transport,
            Transport::Stdio
        );
        keys(&mut panel, b"\r");
        assert_eq!(panel.pages.last(), Some(&Page::Confirm));
        keys(&mut panel, b"\x1b[B");
        keys(&mut panel, b"\r");
        let draft = &panel.editor.as_ref().unwrap().session.draft;
        assert_eq!(draft.transport, Transport::Http);
        assert!(draft.args.is_empty() && draft.command.is_empty());
    }

    #[test]
    fn approval_view_shows_review_details_and_denies_by_default() {
        let backend = FakeMcp::new();
        let view = approval_view(7, Instant::now() + Duration::from_secs(30));
        backend.set_approval(Some(view.clone()));
        let mut panel = ApprovalPanel::new(backend.clone(), view);
        assert_eq!(panel.id(), 7);
        assert!(!panel.gone());
        let screen = panel.lines(80).join("\n");
        for needle in [
            "MCP tool approval",
            "Server: docs",
            "Tool: search",
            "Alias: mcp__docs__abc",
            "Destination: https://docs.example.org/mcp",
            "Generation: 3",
            "{\"q\":\"x\"}",
            "Deny",
            "Approve",
            "Expires in",
        ] {
            assert!(screen.contains(needle), "{needle}\n{screen}");
        }
        let (outcome, _) = panel.input_bytes(b"\r");
        assert_eq!(outcome, PanelOutcome::Close);
        assert_eq!(backend.state.lock().unwrap().decisions, [(7, false)]);
        let _ = panel.input_bytes(b"\r");
        assert_eq!(backend.state.lock().unwrap().decisions.len(), 1);
    }

    #[test]
    fn approval_enter_after_down_approves_and_deferred_escape_denies() {
        let backend = FakeMcp::new();
        let view = approval_view(9, Instant::now() + Duration::from_secs(30));
        backend.set_approval(Some(view.clone()));
        let mut panel = ApprovalPanel::new(backend.clone(), view);
        let (outcome, _) = panel.input_bytes(b"\x1b[B\r");
        assert_eq!(outcome, PanelOutcome::Close);
        assert_eq!(backend.state.lock().unwrap().decisions, [(9, true)]);

        let view = approval_view(10, Instant::now() + Duration::from_secs(30));
        backend.set_approval(Some(view.clone()));
        let mut panel = ApprovalPanel::new(backend.clone(), view);
        let (outcome, _) = panel.input_bytes(b"\x1b");
        assert_eq!(outcome, PanelOutcome::Open);
        assert!(panel.escape_pending());
        let (outcome, handled) = panel.expire_escape();
        assert!(handled);
        assert_eq!(outcome, PanelOutcome::Close);
        assert_eq!(
            backend.state.lock().unwrap().decisions.last(),
            Some(&(10, false))
        );
    }

    #[test]
    fn approval_view_closes_when_the_head_is_replaced_or_removed() {
        let backend = FakeMcp::new();
        let view = approval_view(7, Instant::now() + Duration::from_secs(30));
        backend.set_approval(Some(view.clone()));
        let mut panel = ApprovalPanel::new(backend.clone(), view);
        assert!(!panel.gone());
        assert!(!panel.refresh());
        backend.set_approval(Some(approval_view(
            8,
            Instant::now() + Duration::from_secs(30),
        )));
        assert!(panel.gone());
        assert!(panel.refresh());
        assert!(!panel.refresh());
        assert!(backend.state.lock().unwrap().decisions.is_empty());

        let view = approval_view(11, Instant::now() + Duration::from_secs(0));
        let panel = ApprovalPanel::new(backend.clone(), view);
        assert!(panel.gone());
    }

    #[test]
    fn panels_render_at_narrow_widths_without_panicking() {
        let backend = FakeMcp::new()
            .with_server("docs", Transport::Http, ServerState::Ready { tools: 2 })
            .with_draft(draft("docs"));
        for link in [
            DeepLink::List,
            DeepLink::Remove("docs".into()),
            DeepLink::Test("docs".into()),
            DeepLink::Edit("docs".into()),
        ] {
            let panel = open(&backend, link);
            for width in [0, 1, 2, 8, 20, 40] {
                let _ = panel.lines(width);
                let _ = panel.desired_height_at(width);
            }
        }
        let view = approval_view(12, Instant::now() + Duration::from_secs(30));
        backend.set_approval(Some(view.clone()));
        let panel = ApprovalPanel::new(backend.clone(), view);
        for width in [0, 1, 2, 8, 20, 40] {
            let _ = panel.lines(width);
            let _ = panel.desired_height_at(width);
        }
    }

    #[test]
    fn confirmation_is_dismissed_when_the_reviewed_server_changes() {
        let backend = FakeMcp::new()
            .with_server("docs", Transport::Stdio, ServerState::Untrusted)
            .with_draft(draft("docs"));
        for link in [
            DeepLink::Remove("docs".into()),
            DeepLink::Disable("docs".into()),
            DeepLink::Test("docs".into()),
        ] {
            let mut panel = open(&backend, link);
            assert_eq!(panel.pages.last(), Some(&Page::Confirm));
            let mut changed = draft("docs");
            changed.args = vec!["--changed-on-disk".into()];
            backend.with_draft(changed);
            backend.bump();
            keys(&mut panel, b"\x1b[B\r");
            wait(&mut panel);
            assert!(
                backend.state.lock().unwrap().removed.is_empty(),
                "no removal after an external change"
            );
            assert!(
                backend.state.lock().unwrap().enabled_calls.is_empty(),
                "no enable/disable after an external change"
            );
            assert!(
                backend.state.lock().unwrap().tests.is_empty(),
                "no probe after an external change"
            );
            assert_eq!(panel.pages.last(), Some(&Page::List));
            assert!(
                panel
                    .status
                    .as_deref()
                    .unwrap_or("")
                    .contains("changed on disk"),
                "{:?}",
                panel.status
            );
            assert!(!panel.take_mcp_change());
            backend.with_draft(draft("docs"));
        }
    }

    #[test]
    fn confirmations_never_render_raw_control_sequences() {
        let mut hostile = draft("docs");
        hostile.args = vec!["\u{1b}[31mred".into(), "bell\u{7}".into()];
        let backend = FakeMcp::new()
            .with_server("docs", Transport::Stdio, ServerState::Untrusted)
            .with_draft(hostile);
        let panel = open(&backend, DeepLink::Remove("docs".into()));
        let screen = text(&panel, 80);
        // The escape byte is stripped; the leftover text stays inert.
        assert!(screen.contains("Arguments: [31mred bell"), "{screen:?}");
        assert!(!screen.contains("\u{1b}[31mred"), "{screen:?}");
        assert!(!screen.contains('\u{7}'), "{screen:?}");
    }

    #[test]
    fn backend_validation_errors_keep_the_editor_on_the_owning_page() {
        let backend = FakeMcp::new().set_invalid(vec![DraftFieldError {
            field: DraftField::Command,
            message: "program must not be empty".into(),
        }]);
        let mut panel = open(&backend, DeepLink::Add { name: None });
        keys(&mut panel, b"docs\r");
        assert_eq!(panel.editor.as_ref().unwrap().step, Step::Transport);
        // The transport picker owns no text field: a program error must not
        // trap a new server there.
        keys(&mut panel, b"\r");
        assert_eq!(panel.editor.as_ref().unwrap().step, Step::Command);
        keys(&mut panel, b"/bin/docs-mcp\r");
        assert_eq!(panel.editor.as_ref().unwrap().step, Step::Command);
        assert_eq!(panel.status.as_deref(), Some("program must not be empty"));
        assert!(backend.state.lock().unwrap().saved.is_empty());
        assert!(!panel.take_mcp_change());
    }

    #[test]
    fn busy_backend_keeps_the_list_navigable_and_redraws_once() {
        let backend = FakeMcp::new().with_server("docs", Transport::Stdio, ServerState::Untrusted);
        let mut panel = open(&backend, DeepLink::List);
        assert!(!panel.busy());
        backend.set_busy(true);
        assert!(panel.busy());
        assert!(panel.poll());
        assert!(!panel.poll());
        assert!(text(&panel, 80).contains("docs"));
        keys(&mut panel, b"\x1b");
        let (outcome, handled) = panel.expire_escape();
        assert!(handled);
        assert_eq!(outcome, PanelOutcome::Close);
        backend.set_busy(false);
        assert!(!panel.busy());
    }

    #[test]
    fn external_revision_changes_refresh_the_server_list() {
        let backend = FakeMcp::new().with_server("docs", Transport::Stdio, ServerState::Untrusted);
        let mut panel = open(&backend, DeepLink::List);
        assert!(!text(&panel, 80).contains("beta"));
        backend.with_server("beta", Transport::Http, ServerState::Untrusted);
        assert!(!panel.poll(), "no redraw before the backend revision moves");
        backend.bump();
        assert!(panel.poll());
        assert!(text(&panel, 80).contains("beta"));
    }

    #[test]
    fn an_expired_or_replaced_approval_can_never_be_approved() {
        let backend = FakeMcp::new();
        let view = approval_view(21, Instant::now() + Duration::from_secs(30));
        backend.set_approval(Some(view.clone()));
        let mut panel = ApprovalPanel::new(backend.clone(), view);
        // The head is revoked and replaced before the user confirms.
        backend.set_approval(Some(approval_view(
            22,
            Instant::now() + Duration::from_secs(30),
        )));
        let (outcome, _) = panel.input_bytes(b"\x1b[B\r");
        assert_eq!(outcome, PanelOutcome::Close);
        assert_eq!(backend.state.lock().unwrap().decisions, [(21, false)]);

        let expired = approval_view(23, Instant::now());
        backend.set_approval(Some(expired.clone()));
        let mut panel = ApprovalPanel::new(backend.clone(), expired);
        let (outcome, _) = panel.input_bytes(b"\x1b[B\r");
        assert_eq!(outcome, PanelOutcome::Close);
        assert_eq!(
            backend.state.lock().unwrap().decisions.last(),
            Some(&(23, false))
        );
    }

    #[test]
    fn entering_a_list_step_starts_at_its_first_row() {
        let backend = FakeMcp::new();
        let mut panel = open(&backend, DeepLink::Add { name: None });
        keys(&mut panel, b"docs\r\r/bin/docs-mcp\r");
        assert_eq!(panel.editor.as_ref().unwrap().step, Step::Args);
        keys(&mut panel, b"\r--legacy\r");
        assert_eq!(
            panel.editor.as_ref().unwrap().session.draft.args,
            ["--legacy"]
        );
        keys(&mut panel, b"\x1b[F\r");
        assert_eq!(panel.editor.as_ref().unwrap().step, Step::Env);
        let editor = panel.editor.as_ref().unwrap();
        assert_eq!(editor.list.selected, 0);
        assert_eq!(editor.list.selected_row().unwrap().label, "+ Add mapping");
    }

    fn http_draft(name: &str, auth: DraftAuth) -> McpDraft {
        let mut draft = McpDraft::new(name);
        draft.clear_for(Transport::Http);
        draft.url = "https://docs.example.org/mcp".to_owned();
        draft.auth = auth;
        draft
    }

    impl McpPanel {
        fn login_secret_len(&self) -> usize {
            match &self.login {
                Some(LoginPage::Token { secret, .. } | LoginPage::ChildToken { secret, .. }) => {
                    secret.masked().chars().count()
                }
                _ => 0,
            }
        }
    }

    #[test]
    fn auth_picker_offers_saved_and_oauth_and_offers_login_after_save() {
        let backend = FakeMcp::new()
            .with_server("docs", Transport::Http, ServerState::Untrusted)
            .with_draft(http_draft("docs", DraftAuth::None))
            .with_login(
                "docs",
                LoginMode::OAuth { client_id: None },
                LoginState::NotSignedIn,
            );
        let mut panel = open(&backend, DeepLink::Auth("docs".into()));
        let screen = text(&panel, 80);
        for needle in [
            "Select authentication",
            "No authentication",
            "Bearer token from environment",
            "Saved token (OS keyring)",
            "OAuth (browser)",
            "Sign in with a token kept in the OS keyring",
        ] {
            assert!(screen.contains(needle), "{needle}\n{screen}");
        }
        // Saved token advances straight to Options without a text page.
        keys(&mut panel, b"\x1b[B\x1b[B\r");
        assert_eq!(panel.editor.as_ref().unwrap().step, Step::Options);
        assert_eq!(
            panel.editor.as_ref().unwrap().session.draft.auth,
            DraftAuth::Stored
        );

        let mut panel = open(&backend, DeepLink::Auth("docs".into()));
        keys(&mut panel, b"\x1b[B\x1b[B\x1b[B\r");
        assert_eq!(panel.editor.as_ref().unwrap().step, Step::AuthClientId);
        let screen = text(&panel, 80);
        assert!(screen.contains("OAuth client ID (optional)"), "{screen}");
        assert!(
            screen.contains("Leave blank to register a client automatically"),
            "{screen}"
        );
        // A rejected client id keeps the page and names the rule.
        backend.state.lock().unwrap().invalid = vec![DraftFieldError {
            field: DraftField::Auth,
            message: "client_id must be 1 to 512 printable ASCII characters without spaces".into(),
        }];
        keys(&mut panel, b"has space\r");
        assert_eq!(panel.editor.as_ref().unwrap().step, Step::AuthClientId);
        assert!(
            panel.status.as_deref().unwrap_or("").contains("client_id"),
            "{:?}",
            panel.status
        );
        backend.state.lock().unwrap().invalid.clear();
        keys(&mut panel, b"\x03nexi-client\r");
        assert_eq!(panel.editor.as_ref().unwrap().step, Step::Options);
        assert_eq!(
            panel.editor.as_ref().unwrap().session.draft.auth,
            DraftAuth::OAuth {
                client_id: "nexi-client".into()
            }
        );
        // Review names the next step, and saving offers sign-in directly.
        keys(&mut panel, b"\x1b[F\r");
        assert_eq!(panel.editor.as_ref().unwrap().step, Step::Review);
        let screen = text(&panel, 80);
        for needle in [
            "Authentication: OAuth (browser), client nexi-client",
            "Next: save, then run /mcp login docs to sign in through the browser.",
        ] {
            assert!(screen.contains(needle), "{needle}\n{screen}");
        }
        keys(&mut panel, b"\r");
        wait(&mut panel);
        assert_eq!(panel.pages.last(), Some(&Page::Actions));
        assert_eq!(
            panel.actions.selected_row().map(|row| row.label.as_str()),
            Some("Sign in")
        );
        let screen = text(&panel, 80);
        assert!(screen.contains("Saved docs"), "{screen}");
        assert!(screen.contains("/mcp login docs"), "{screen}");
    }

    #[test]
    fn saved_token_login_masks_input_and_never_leaks_the_token() {
        let backend = FakeMcp::new()
            .with_server("docs", Transport::Http, ServerState::Untrusted)
            .with_draft(http_draft("docs", DraftAuth::Stored))
            .with_login("docs", LoginMode::StoredToken, LoginState::NotSignedIn);
        let mut panel = open(&backend, DeepLink::Login("docs".into()));
        assert_eq!(panel.pages.last(), Some(&Page::Login));
        let screen = text(&panel, 80);
        for needle in [
            "MCP servers / docs / Sign in",
            "Enter token",
            "Endpoint: https://docs.example.org/mcp",
            "Authentication: Saved token (OS keyring)",
            "enter save    esc cancel",
        ] {
            assert!(screen.contains(needle), "{needle}\n{screen}");
        }
        assert!(screen.contains("█▏"), "{screen}");
        // Empty submission is rejected locally without touching the backend.
        keys(&mut panel, b"\r");
        assert_eq!(panel.status.as_deref(), Some("Enter a token"));
        assert_eq!(panel.pages.last(), Some(&Page::Login));

        let canary = "sk-canary-4242";
        keys(&mut panel, canary.as_bytes());
        let screen = text(&panel, 80);
        assert!(screen.contains('•'), "{screen}");
        assert!(!screen.contains(canary), "{screen}");
        assert!(!screen.contains("sk-"), "{screen}");
        assert_eq!(panel.login_secret_len(), canary.len());
        assert!(!format!("{:?}", panel.login).contains(canary));
        assert!(!format!("{:?}", panel).contains(canary));
        assert!(backend.state.lock().unwrap().stored_tokens.is_empty());
        // Ctrl+C clears the masked field; a second Ctrl+C closes the panel.
        keys(&mut panel, b"\x03");
        assert_eq!(panel.login_secret_len(), 0);
        assert_eq!(panel.pages.last(), Some(&Page::Login));
        keys(&mut panel, canary.as_bytes());
        // Enter saves and leaves the token out of every rendered surface.
        keys(&mut panel, b"\r");
        wait(&mut panel);
        assert_eq!(
            backend.state.lock().unwrap().stored_tokens,
            [("docs".to_owned(), canary.to_owned())]
        );
        assert_eq!(panel.status.as_deref(), Some("Signed in to docs"));
        assert_eq!(panel.pages.last(), Some(&Page::List));
        let screen = text(&panel, 80);
        assert!(!screen.contains(canary), "{screen}");
        assert!(!screen.contains("sk-"), "{screen}");
        assert_eq!(
            backend
                .state
                .lock()
                .unwrap()
                .servers
                .iter()
                .find(|server| server.name == "docs")
                .unwrap()
                .login,
            LoginState::SignedIn { expires_at: None }
        );
        // A failed sign-in shows only the backend's safe message.
        backend.state.lock().unwrap().fail_login = Some("token rejected by server".into());
        let mut panel = open(&backend, DeepLink::Login("docs".into()));
        keys(&mut panel, canary.as_bytes());
        keys(&mut panel, b"\r");
        wait(&mut panel);
        assert_eq!(panel.status.as_deref(), Some("token rejected by server"));
        assert!(!text(&panel, 80).contains(canary));
        // A failed sign-in returns to the list with the safe error; it never
        // leaves a stray confirmation page open.
        assert_eq!(panel.pages.last(), Some(&Page::List));
        // A configuration change while typing dismisses the stale entry.
        backend.state.lock().unwrap().fail_login = None;
        let mut panel = open(&backend, DeepLink::Login("docs".into()));
        keys(&mut panel, canary.as_bytes());
        backend.with_draft({
            let mut changed = http_draft("docs", DraftAuth::Stored);
            changed.url = "https://other.example.org/mcp".into();
            changed
        });
        keys(&mut panel, b"\r");
        assert_eq!(
            panel.status.as_deref(),
            Some("Server configuration changed on disk; review it again.")
        );
        assert_eq!(panel.pages.last(), Some(&Page::List));
        assert_eq!(backend.state.lock().unwrap().stored_tokens.len(), 1);
    }

    #[test]
    fn masked_entry_handles_terminal_key_variants() {
        let backend = FakeMcp::new()
            .with_server("docs", Transport::Http, ServerState::Untrusted)
            .with_draft(http_draft("docs", DraftAuth::Stored))
            .with_login("docs", LoginMode::StoredToken, LoginState::NotSignedIn);
        let mut panel = open(&backend, DeepLink::Login("docs".into()));
        keys(&mut panel, b"abc");
        assert_eq!(panel.login_secret_len(), 3);
        keys(&mut panel, b"\x7f");
        assert_eq!(panel.login_secret_len(), 2);
        // Default terminal: raw 0x08 deletes the word, not one character.
        keys(&mut panel, b"\x08");
        assert_eq!(panel.login_secret_len(), 0);
        keys(&mut panel, b"hello world");
        keys(&mut panel, b"\x17");
        // Ctrl+W deletes the last word, leaving the trailing space behind.
        assert_eq!(panel.login_secret_len(), 6);
        keys(&mut panel, b"\x03");
        assert_eq!(panel.login_secret_len(), 0);
        // TERM=bs style: raw 0x08 is a single-character backspace.
        panel.set_backspace_is_bs(true);
        keys(&mut panel, b"abcd\x08");
        assert_eq!(panel.login_secret_len(), 3);
        // CSI and Kitty arrow variants move the cursor in the masked field.
        keys(&mut panel, b"\x1b[D\x1b[57351uZ");
        assert_eq!(panel.login_secret_len(), 4);
        // Kitty Enter (CSI u) submits like a plain CR.
        keys(&mut panel, b"\x1b[13u");
        wait(&mut panel);
        assert_eq!(backend.state.lock().unwrap().stored_tokens.len(), 1);
        // xterm modifyOtherKeys Enter submits the same way on a fresh page.
        let mut panel = open(&backend, DeepLink::Login("docs".into()));
        keys(&mut panel, b"second-token");
        keys(&mut panel, b"\x1b[27;1;13~");
        wait(&mut panel);
        assert_eq!(backend.state.lock().unwrap().stored_tokens.len(), 2);
        // Esc cancels the masked page; Ctrl+D exits the composer only.
        let mut panel = open(&backend, DeepLink::Login("docs".into()));
        keys(&mut panel, b"\x1b");
        assert!(panel.escape_pending());
        panel.expire_escape();
        assert_eq!(panel.pages.last(), Some(&Page::List));
        assert_eq!(panel.status.as_deref(), Some("Sign-in cancelled for docs"));
        let mut panel = open(&backend, DeepLink::Login("docs".into()));
        assert_eq!(keys(&mut panel, b"\x04"), PanelOutcome::Exit);
    }

    #[test]
    fn login_without_saved_auth_explains_the_next_step() {
        let backend = FakeMcp::new()
            .with_server("beta", Transport::Http, ServerState::Untrusted)
            .with_draft(http_draft(
                "beta",
                DraftAuth::BearerEnv("BETA_TOKEN".into()),
            ));
        let panel = open(&backend, DeepLink::Login("beta".into()));
        assert_eq!(panel.pages.last(), Some(&Page::List));
        assert!(
            panel
                .status
                .as_deref()
                .unwrap_or("")
                .contains("does not use a saved sign-in"),
            "{:?}",
            panel.status
        );
        let backend = FakeMcp::new()
            .with_server("local", Transport::Stdio, ServerState::Untrusted)
            .with_draft(draft("local"));
        let panel = open(&backend, DeepLink::Login("local".into()));
        assert_eq!(panel.pages.last(), Some(&Page::List));
        assert!(
            panel.status.as_deref().unwrap_or("").contains("@stored"),
            "{:?}",
            panel.status
        );
        let panel = open(&backend, DeepLink::Logout("local".into()));
        assert_eq!(panel.pages.last(), Some(&Page::List));
        assert!(
            panel
                .status
                .as_deref()
                .unwrap_or("")
                .contains("does not use a saved sign-in"),
            "{:?}",
            panel.status
        );
    }

    #[test]
    fn oauth_login_confirms_then_shows_url_fallback_and_cancels() {
        let backend = FakeMcp::new()
            .with_server("docs", Transport::Http, ServerState::Untrusted)
            .with_draft(http_draft(
                "docs",
                DraftAuth::OAuth {
                    client_id: String::new(),
                },
            ))
            .with_login(
                "docs",
                LoginMode::OAuth { client_id: None },
                LoginState::NotSignedIn,
            );
        let mut panel = open(&backend, DeepLink::Login("docs".into()));
        assert_eq!(panel.pages.last(), Some(&Page::Confirm));
        let screen = text(&panel, 80);
        for needle in [
            "Sign in to \"docs\" through the browser?",
            "Endpoint: https://docs.example.org/mcp",
            "Authentication: OAuth (browser)",
        ] {
            assert!(screen.contains(needle), "{needle}\n{screen}");
        }
        // Confirmations default to Cancel; Down selects browser sign-in.
        assert_eq!(panel.confirm_select.selected(), 0);
        keys(&mut panel, b"\r");
        assert!(backend.state.lock().unwrap().oauth_starts.is_empty());
        assert_eq!(panel.pages.last(), Some(&Page::List));
        let mut panel = open(&backend, DeepLink::Login("docs".into()));
        keys(&mut panel, b"\x1b[B\r");
        assert_eq!(backend.state.lock().unwrap().oauth_starts, ["docs"]);
        assert_eq!(panel.pages.last(), Some(&Page::Login));
        // Only the standalone URL line becomes the fallback link; the
        // Resource and Issuer lines also contain URLs but are details.
        assert!(matches!(
            panel.login.as_ref(),
            Some(LoginPage::OAuth { url: Some(url), .. })
                if url == "https://auth.example.org/authorize?state=abc"
        ));
        let screen = text(&panel, 80);
        for needle in [
            "MCP servers / docs / Sign in",
            "Waiting for browser sign-in…",
            "Open this URL in your browser:",
            "https://auth.example.org/authorize?state=abc",
            "Resource: https://docs.example.org/mcp",
            "Issuer: https://issuer.example.org",
            "Scopes: openid profile",
            "esc cancel",
        ] {
            assert!(screen.contains(needle), "{needle}\n{screen}");
        }
        // Progress updates replace the URL fallback in place.
        backend.set_oauth_progress(
            "docs",
            Some("https://auth.example.org/authorize?state=two".into()),
        );
        panel.poll();
        let screen = text(&panel, 80);
        assert!(screen.contains("state=two"), "{screen}");
        assert!(!screen.contains("state=abc"), "{screen}");
        // Esc cancels the background run and leaves a clear status line.
        keys(&mut panel, b"\x1b");
        panel.expire_escape();
        assert_eq!(backend.state.lock().unwrap().oauth_cancels, ["docs"]);
        assert_eq!(panel.pages.last(), Some(&Page::List));
        assert_eq!(panel.status.as_deref(), Some("Sign-in cancelled for docs"));
        // A late completion for the closed view changes nothing.
        backend.finish_oauth("docs", Ok(()));
        panel.poll();
        assert_eq!(panel.status.as_deref(), Some("Sign-in cancelled for docs"));
        assert_eq!(panel.pages.last(), Some(&Page::List));

        // Success surfaces once and consumes the run.
        let mut panel = open(&backend, DeepLink::Login("docs".into()));
        keys(&mut panel, b"\x1b[B\r");
        backend.finish_oauth("docs", Ok(()));
        panel.poll();
        assert_eq!(panel.status.as_deref(), Some("Signed in to docs"));
        assert_eq!(panel.pages.last(), Some(&Page::List));
        assert!(panel.backend.oauth_view("docs").is_none());

        // Failure shows only the sanitized reason.
        let mut panel = open(&backend, DeepLink::Login("docs".into()));
        keys(&mut panel, b"\x1b[B\r");
        backend.finish_oauth("docs", Err("authorization was denied".into()));
        panel.poll();
        assert_eq!(panel.status.as_deref(), Some("authorization was denied"));
        assert_eq!(panel.pages.last(), Some(&Page::List));

        // Ctrl+C on the waiting page cancels and closes the panel.
        let mut panel = open(&backend, DeepLink::Login("docs".into()));
        keys(&mut panel, b"\x1b[B\r");
        let outcome = keys(&mut panel, b"\x03");
        assert_eq!(outcome, PanelOutcome::Close);
        // Dropping the panel while waiting also cancels the background run.
        let before = backend.state.lock().unwrap().oauth_cancels.len();
        let mut panel = open(&backend, DeepLink::Login("docs".into()));
        keys(&mut panel, b"\x1b[B\r");
        drop(panel);
        assert_eq!(
            backend.state.lock().unwrap().oauth_cancels.len(),
            before + 1
        );
    }

    #[test]
    fn logout_confirms_defaults_to_cancel_and_reports_the_outcome() {
        let backend = FakeMcp::new()
            .with_server("docs", Transport::Http, ServerState::Untrusted)
            .with_draft(http_draft("docs", DraftAuth::Stored))
            .with_login(
                "docs",
                LoginMode::StoredToken,
                LoginState::SignedIn { expires_at: None },
            );
        let mut panel = open(&backend, DeepLink::Logout("docs".into()));
        assert_eq!(panel.pages.last(), Some(&Page::Confirm));
        let screen = text(&panel, 80);
        for needle in [
            "Sign out of \"docs\"? Saved credentials for this server will be removed.",
            "Cancel",
            "Sign out",
            "Endpoint: https://docs.example.org/mcp",
            "Authentication: Saved token (OS keyring)",
        ] {
            assert!(screen.contains(needle), "{needle}\n{screen}");
        }
        // Default selection is Cancel.
        keys(&mut panel, b"\r");
        assert!(backend.state.lock().unwrap().logouts.is_empty());
        assert_eq!(panel.pages.last(), Some(&Page::List));
        let mut panel = open(&backend, DeepLink::Logout("docs".into()));
        keys(&mut panel, b"\x1b[B\r");
        wait(&mut panel);
        assert_eq!(backend.state.lock().unwrap().logouts, ["docs"]);
        assert_eq!(panel.status.as_deref(), Some("Signed out of docs"));
        assert_eq!(panel.pages.last(), Some(&Page::List));

        // Actions offer Sign out only while a credential is saved.
        let mut panel = open(&backend, DeepLink::List);
        keys(&mut panel, b"\r");
        let screen = text(&panel, 80);
        assert!(screen.contains("Sign in"), "{screen}");
        assert!(screen.contains("not signed in · saved token"), "{screen}");
        assert!(!screen.contains("Sign out"), "{screen}");
        backend.set_login_state("docs", LoginState::SignedIn { expires_at: None });
        panel.poll();
        let screen = text(&panel, 80);
        assert!(screen.contains("Sign in again"), "{screen}");
        assert!(screen.contains("signed in · saved token"), "{screen}");
        assert!(screen.contains("Sign out"), "{screen}");
        // The selected destructive row uses the danger style.
        for _ in 0..5 {
            keys(&mut panel, b"\x1b[B");
        }
        assert_eq!(
            panel.actions.selected_row().map(|row| row.label.as_str()),
            Some("Sign out")
        );
        let raw = panel.lines(80).join("\n");
        assert!(raw.contains("\x1b[31m"), "{raw:?}");
        // Partial remote revocation is reported as a warning and still closes.
        backend.state.lock().unwrap().fail_logout =
            Some("signed out locally; this authorization server has no revocation endpoint".into());
        let mut panel = open(&backend, DeepLink::Logout("docs".into()));
        keys(&mut panel, b"\x1b[B\r");
        wait(&mut panel);
        assert_eq!(
            panel.status.as_deref(),
            Some("signed out locally; this authorization server has no revocation endpoint")
        );
        assert_eq!(panel.pages.last(), Some(&Page::List));
    }

    #[test]
    fn stdio_stored_secrets_prompt_per_child_and_show_review_warning() {
        let mut local = draft("local");
        local.env = vec![
            ("APP_KEY".into(), "@stored".into()),
            ("API_TOKEN".into(), "@stored".into()),
        ];
        let backend = FakeMcp::new()
            .with_server("local", Transport::Stdio, ServerState::Untrusted)
            .with_draft(local.clone())
            .with_login(
                "local",
                LoginMode::StoredChildren(vec!["APP_KEY".into(), "API_TOKEN".into()]),
                LoginState::NotSignedIn,
            );
        let mut panel = open(&backend, DeepLink::Login("local".into()));
        assert_eq!(panel.pages.last(), Some(&Page::Login));
        let screen = text(&panel, 80);
        for needle in [
            "MCP servers / local / Sign in",
            "Select stored variable",
            "APP_KEY",
            "API_TOKEN",
            "missing",
        ] {
            assert!(screen.contains(needle), "{needle}\n{screen}");
        }
        keys(&mut panel, b"\x1b[B\r");
        assert_eq!(panel.pages.last(), Some(&Page::Login));
        let screen = text(&panel, 80);
        assert!(screen.contains("Token for API_TOKEN"), "{screen}");
        assert!(!screen.contains("API_TOKEN="), "{screen}");
        // Esc returns to the child picker without cancelling the flow.
        keys(&mut panel, b"\x1b");
        panel.expire_escape();
        let screen = text(&panel, 80);
        assert!(screen.contains("Select stored variable"), "{screen}");
        // Save the second child; the picker remains for the first.
        keys(&mut panel, b"\x1b[B\r");
        keys(&mut panel, b"api-secret-canary");
        let screen = text(&panel, 80);
        assert!(!screen.contains("api-secret-canary"), "{screen}");
        assert!(screen.contains('•'), "{screen}");
        keys(&mut panel, b"\r");
        wait(&mut panel);
        assert_eq!(
            backend.state.lock().unwrap().child_tokens,
            [(
                "local".to_owned(),
                "API_TOKEN".to_owned(),
                "api-secret-canary".to_owned()
            )]
        );
        assert_eq!(
            panel.status.as_deref(),
            Some("Saved credential for API_TOKEN on local")
        );
        let screen = text(&panel, 80);
        assert!(screen.contains("Select stored variable"), "{screen}");
        assert!(screen.contains("stored"), "{screen}");
        assert!(!screen.contains("api-secret-canary"), "{screen}");
        assert_eq!(backend.state.lock().unwrap().drafts["local"].env, local.env);
        // The picker reopens on the first remaining variable.
        keys(&mut panel, b"\r");
        keys(&mut panel, b"app-secret-canary\r");
        wait(&mut panel);
        assert_eq!(backend.state.lock().unwrap().child_tokens.len(), 2);
        assert_eq!(panel.status.as_deref(), Some("Signed in to local"));
        assert_eq!(panel.pages.last(), Some(&Page::List));

        // The stored binding is a reference in review lines, never a value.
        let details = review_details(&local);
        assert!(details.iter().any(|line| line == "Program: /bin/docs-mcp"));
        assert_eq!(
            details
                .iter()
                .filter(|line| line.contains("stored credential"))
                .count(),
            2,
            "{details:?}"
        );
        assert!(
            next_step_hint(&local)
                .unwrap_or_default()
                .contains("/mcp login local")
        );
        // `/mcp auth` on stdio opens the environment page with @stored rows.
        let mut panel = open(&backend, DeepLink::Auth("local".into()));
        assert_eq!(panel.editor.as_ref().unwrap().step, Step::Env);
        let screen = text(&panel, 80);
        assert!(screen.contains("APP_KEY ← stored credential"), "{screen}");
        assert!(screen.contains("CHILD=SOURCE or CHILD=@stored"), "{screen}");
        keys(&mut panel, b"\x1b[F\x1b[A\r");
        keys(&mut panel, b"NEW_SECRET=@stored\r");
        assert!(
            panel
                .editor
                .as_ref()
                .unwrap()
                .session
                .draft
                .env
                .contains(&("NEW_SECRET".into(), "@stored".into()))
        );
        let screen = text(&panel, 80);
        assert!(
            screen.contains("NEW_SECRET ← stored credential"),
            "{screen}"
        );
        // Review warns that stored secrets are bound to the reviewed entry.
        keys(&mut panel, b"\x1b[F\r\x1b[F\r");
        let screen = text(&panel, 100);
        assert!(screen.contains("Stored secrets are bound"), "{screen}");
        // A single @stored child opens its masked page directly.
        let mut single = draft("local");
        single.env = vec![("APP_KEY".into(), "@stored".into())];
        let backend = FakeMcp::new()
            .with_server("local", Transport::Stdio, ServerState::Untrusted)
            .with_draft(single)
            .with_login(
                "local",
                LoginMode::StoredChildren(vec!["APP_KEY".into()]),
                LoginState::NotSignedIn,
            );
        let mut panel = open(&backend, DeepLink::Login("local".into()));
        let screen = text(&panel, 80);
        assert!(screen.contains("Token for APP_KEY"), "{screen}");
        keys(&mut panel, b"\x1b");
        panel.expire_escape();
        assert_eq!(panel.status.as_deref(), Some("Sign-in cancelled for local"));
        assert_eq!(panel.pages.last(), Some(&Page::List));
    }

    #[test]
    fn confirmation_prompt_and_choices_stay_visible_at_narrow_heights() {
        let mut local = draft("local");
        local.env = (0..12)
            .map(|index| (format!("KEY_{index}"), format!("SOURCE_{index}")))
            .collect();
        let backend = FakeMcp::new()
            .with_server("local", Transport::Stdio, ServerState::Untrusted)
            .with_draft(local);
        for (rows, width) in [(30, 100usize), (20, 60), (15, 40), (10, 30), (8, 20)] {
            let mut panel = open(&backend, DeepLink::Remove("local".into()));
            panel.set_rows(rows);
            let screen = text(&panel, width);
            for needle in ["Confirm MCP action", "Remove server", "Cancel", "Remove"] {
                assert!(
                    screen.contains(needle),
                    "rows={rows} width={width}\n{screen}"
                );
            }
        }
        // Selecting the action keeps the prompt on screen too.
        let mut panel = open(&backend, DeepLink::Remove("local".into()));
        panel.set_rows(8);
        keys(&mut panel, b"\x1b[B");
        let screen = text(&panel, 20);
        assert!(screen.contains("Remove server"), "{screen}");
        assert!(screen.contains("Remove"), "{screen}");
        // The sign-out prompt and its URL-like endpoint stay visible as well.
        let backend = FakeMcp::new()
            .with_server("docs", Transport::Http, ServerState::Untrusted)
            .with_draft(http_draft("docs", DraftAuth::Stored))
            .with_login(
                "docs",
                LoginMode::StoredToken,
                LoginState::SignedIn { expires_at: None },
            );
        let mut panel = open(&backend, DeepLink::Logout("docs".into()));
        panel.set_rows(8);
        let screen = text(&panel, 20);
        assert!(screen.contains("Sign out of"), "{screen}");
        assert!(screen.contains("Cancel"), "{screen}");
    }

    #[test]
    fn review_fits_narrow_windows_and_keeps_the_config_filename_visible() {
        let mut local = draft("local");
        local.args = vec!["--verbose".into()];
        local.env = vec![("APP_KEY".into(), "LOCAL_MCP_KEY".into())];
        let backend = FakeMcp::new()
            .with_server("local", Transport::Stdio, ServerState::Untrusted)
            .with_draft(local);
        for (rows, width) in [(30, 100usize), (20, 60), (15, 40)] {
            let mut panel = open(&backend, DeepLink::Edit("local".into()));
            {
                let editor = panel.editor.as_mut().unwrap();
                editor.step = Step::Review;
                editor.enter_step();
            }
            panel.set_rows(rows);
            let screen = text(&panel, width);
            for needle in [
                "Review and save",
                "Edit server / Review",
                "7/7",
                "Writes",
                "mcp.toml",
                "enter confirm",
            ] {
                assert!(
                    screen.contains(needle),
                    "rows={rows} width={width}\n{screen}"
                );
            }
            assert!(
                screen.lines().count() <= rows * 3 / 5,
                "rows={rows}\n{screen}"
            );
        }
        // Long config paths keep the filename readable at narrow widths.
        assert_eq!(
            writes_summary("/home/example/.config/nexi-agent/mcp.toml", 80),
            "Writes to /home/example/.config/nexi-agent/mcp.toml"
        );
        assert_eq!(
            writes_summary("/home/example/.config/nexi-agent/mcp.toml", 30),
            "Writes to …/mcp.toml"
        );
        assert_eq!(
            writes_summary("/home/example/.config/nexi-agent/mcp.toml", 20),
            "Writes: mcp.toml"
        );
    }

    #[test]
    fn unavailable_credentials_stay_short_in_rows_and_detail_on_actions() {
        let reason = "OS credential store is unavailable: secret-tool lookup failed";
        let backend = FakeMcp::new()
            .with_server("docs", Transport::Http, ServerState::Untrusted)
            .with_draft(http_draft("docs", DraftAuth::Stored))
            .with_login(
                "docs",
                LoginMode::StoredToken,
                LoginState::Unavailable {
                    reason: reason.to_owned(),
                },
            );
        let mut panel = open(&backend, DeepLink::List);
        let screen = text(&panel, 80);
        assert!(screen.contains("credentials unavailable"), "{screen}");
        assert!(!screen.contains("secret-tool"), "{screen}");
        keys(&mut panel, b"\r");
        assert_eq!(panel.pages.last(), Some(&Page::Actions));
        let screen = text(&panel, 100);
        assert!(screen.contains(reason), "{screen}");
    }

    #[test]
    fn oauth_pending_page_keeps_the_url_visible_at_narrow_heights() {
        let backend = FakeMcp::new()
            .with_server("docs", Transport::Http, ServerState::Untrusted)
            .with_draft(http_draft(
                "docs",
                DraftAuth::OAuth {
                    client_id: String::new(),
                },
            ))
            .with_login(
                "docs",
                LoginMode::OAuth { client_id: None },
                LoginState::NotSignedIn,
            );
        let mut panel = open(&backend, DeepLink::Login("docs".into()));
        keys(&mut panel, b"\x1b[B\r");
        assert_eq!(panel.pages.last(), Some(&Page::Login));
        for (rows, width) in [(30, 100usize), (20, 60), (15, 40), (10, 30), (8, 20)] {
            panel.set_rows(rows);
            let screen = text(&panel, width);
            assert!(
                screen.contains("Open this URL"),
                "rows={rows} width={width}\n{screen}"
            );
            assert!(
                screen.contains("https://auth"),
                "rows={rows} width={width}\n{screen}"
            );
            if width >= 30 {
                assert!(
                    screen.contains("https://auth.example.org"),
                    "rows={rows} width={width}\n{screen}"
                );
            }
            if width >= 60 {
                assert!(
                    screen.contains("state=abc"),
                    "rows={rows} width={width}\n{screen}"
                );
            }
        }
    }

    #[test]
    fn list_status_and_hint_stay_visible_at_short_heights() {
        let mut backend = FakeMcp::new()
            .with_server("beta", Transport::Http, ServerState::Untrusted)
            .with_draft(http_draft(
                "beta",
                DraftAuth::BearerEnv("BETA_TOKEN".into()),
            ));
        for name in ["alpha", "gamma", "delta", "epsilon", "zeta", "eta"] {
            backend = backend.with_server(name, Transport::Http, ServerState::Untrusted);
        }
        let mut panel = open(&backend, DeepLink::Login("beta".into()));
        assert_eq!(panel.pages.last(), Some(&Page::List));
        for (rows, width) in [(20, 60usize), (15, 40), (10, 30), (8, 20)] {
            panel.set_rows(rows);
            let screen = text(&panel, width);
            assert!(
                screen.contains("does not use"),
                "rows={rows} width={width}\n{screen}"
            );
            assert!(
                screen.contains("↑↓ select"),
                "rows={rows} width={width}\n{screen}"
            );
            assert!(
                screen.lines().count() <= rows * 3 / 5,
                "rows={rows}\n{screen}"
            );
        }
    }
}
