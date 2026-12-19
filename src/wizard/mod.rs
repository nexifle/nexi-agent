//! `/provider` interactive configuration wizard.
//!
//! The wizard owns everything that is rendered inside the composer area while
//! it is open: a stack of pages, the raw-byte key decoder and the per-page
//! selection/scroll state. It never touches the chat history; the host only
//! asks for `lines`/`hints`/`breadcrumb` and feeds raw terminal bytes.
//!
//! Module layout (see `/tmp/nexi-lead-plan.md`):
//! - `mod.rs` — page stack, input routing, root menu, rendering glue.
//! - `components.rs` — reusable widgets (`Select`, `TextInput`, …).
//! - `provider.rs` — provider pages (owned by the provider-flow behaviour).
//!
//! Wiring status: every page of the ticket's navigation map is implemented as
//! a [`Page`] variant. The provider flow (add/manage/delete) lives in
//! `provider.rs` and pages are reached with [`Wizard::push`] /
//! [`Wizard::pop`].

mod components;
mod config;
mod mcp;
mod provider;

pub use components::Key;
pub(crate) use components::fit;
pub use mcp::{ApprovalPanel, McpPanel};
// The `/models` parser and the "fill only unset fields" merge are pure, so the
// acceptance tests drive them without a terminal. They stay crate visible: the
// CLI is the only consumer.
#[allow(unused_imports, reason = "re-exported for the parser and merge tests")]
pub(crate) use provider::{
    ModelEntry, ModelMetadata, apply as apply_metadata, parse_metadata, parse_models,
    refresh_status,
};

use crate::config::{Config, SettingContext};
use components::{KeyParser, Row, RowView, Select, pad_column, pad_column_parts};
use config::ConfigPanel;
use provider::{ManageFlow, ModelFlow, ProviderFlow};
use std::fmt;
use std::path::PathBuf;

use crate::view::{ACCENT, MUTED};
// Restore foreground and intensity without clearing the composer's tint.
const RESET: &str = "\x1b[22;39m";

/// Raw `ESC` byte; used by standalone test helper [`Wizard::input`] to resolve
/// a lone escape press without waiting on an idle timeout.
#[cfg(test)]
const ESC_BYTE: u8 = 0x1b;

/// Root menu row budget. The root never scrolls, so every row is visible.
const VISIBLE: usize = 8;

/// Height budget before the renderer reports the terminal size. Effectively
/// unlimited, so nothing is clamped until `set_rows` is called.
const UNBOUNDED_ROWS: usize = usize::MAX;

/// One page of the wizard.
///
/// `Root` has no payload: its retained state (selection/scroll) lives in
/// `Wizard::root`. Keep variants additive so `push`/`pop` stay valid.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Page {
    /// The `/provider` root menu.
    Root,
    /// `Manage provider`: searchable list of the configured providers.
    Manage,
    /// Provider detail settings list; payload is the provider map key.
    Detail(String),
    /// Detail sub-page: edit the display name.
    DetailName(String),
    /// Detail sub-page: pick the API protocol.
    DetailProtocol(String),
    /// Detail sub-page: edit the base URL.
    DetailBaseUrl(String),
    /// Detail sub-page: authentication kind + the replace/env/remove actions.
    DetailAuth(String),
    /// Detail sub-page: masked inline API key entry.
    DetailApiKey(String),
    /// Detail sub-page: environment variable name entry.
    DetailEnvVar(String),
    /// Detail sub-page: custom header list with an `+ Add header` action.
    DetailHeaders(String),
    /// Header name entry; `index` addresses an existing header, `None` is new.
    DetailHeaderName { id: String, index: Option<usize> },
    /// Header value entry; `name` is the (already persisted) header name.
    DetailHeaderValue { id: String, name: String },
    /// Root `Delete provider`: the provider selection list.
    DeletePick,
    /// Delete confirmation, defaulting to `Cancel`; payload is the map key.
    DeleteConfirm { id: String },
    /// Model management submenu; payload is the provider map key. Rows are
    /// `View models`, `Fetch available models`, `Add model manually`,
    /// `Remove models`, `Refresh metadata` followed by the registered models
    /// themselves, so a model is always one `Enter` away.
    Models(String),
    /// Read-only model list behind `View models`; payload is the provider key.
    ViewModels(String),
    /// `Fetch available models` for an existing provider: async loading,
    /// success (multi-select) and failure share this page.
    ModelFetch(String),
    /// Comma/space separated model ids; payload is the provider key.
    ModelManual(String),
    /// Multi-select of the registered models; payload is the provider key.
    ModelRemove(String),
    /// `Delete model(s)?` confirmation, defaulting to `Cancel`.
    ModelRemoveConfirm(String),
    /// Multi-select of registered models whose server metadata is newer than
    /// the unset fields of their settings; payload is the provider key.
    ModelRefresh(String),
    /// Model detail settings list; payload is `(provider key, model id)`.
    ModelDetail { id: String, model: String },
    /// Token limits of a model.
    ModelLimits { id: String, model: String },
    /// Thinking support, efforts, mapping, format and budget.
    ModelThinking { id: String, model: String },
    /// Multi-select of the supported reasoning efforts.
    ModelEfforts { id: String, model: String },
    /// One row per supported effort: the wire value it maps to.
    ModelMapping { id: String, model: String },
    /// Two-section modality picker (`Input`, `Output`).
    ModelModalities { id: String, model: String },
    /// Six tristate capability rows.
    ModelCapabilities { id: String, model: String },
    /// USD price per million tokens.
    ModelPricing { id: String, model: String },
    /// Sampling, retries, timeout and the nested editors.
    ModelAdvanced { id: String, model: String },
    /// Custom request headers of a model.
    ModelHeaders { id: String, model: String },
    /// Extra request body parameters of a model.
    ModelParams { id: String, model: String },
    /// Protocol compatibility switches.
    ModelCompatibility { id: String, model: String },
    /// `Delete model` confirmation, defaulting to `Cancel`.
    ModelDelete { id: String, model: String },
    /// Add flow, step 1: pick the API protocol.
    AddProtocol,
    /// Add flow, step 2: provider display name.
    AddName,
    /// Add flow, step 3: base URL.
    AddBaseUrl,
    /// Add flow, step 4: authentication kind (API key / env var / none).
    AddAuth,
    /// Add flow, step 4a: masked inline API key entry.
    AddKey,
    /// Add flow, step 4b: environment variable name entry.
    AddEnvVar,
    /// Add flow, step 5: fetch / manual / skip.
    AddModels,
    /// Add flow, step 5a: comma/space separated model ids.
    AddModelsManual,
    /// Add flow, step 5b: `GET {base_url}/models` (loading / success / failure
    /// share this page; the state lives in `ProviderFlow::fetch_state`).
    AddFetch,
    /// Add flow, step 6: review and save.
    AddReview,
    /// Confirmation shown when leaving a modified add flow.
    UnsavedChanges,
}

/// Root menu actions, in display order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Action {
    Add,
    Manage,
    Delete,
}
impl Action {
    fn label(self, providers: usize) -> Row {
        match self {
            Action::Add => Row::new("Add provider"),
            Action::Manage => Row::new("Manage provider").with_note(format!("({providers})")),
            Action::Delete => Row::new("Delete provider"),
        }
    }
}

/// Interactive `/provider` wizard.
pub struct Wizard {
    parser: KeyParser,
    /// Page stack; always non-empty and always rooted at `Page::Root`.
    pages: Vec<Page>,
    /// Retained root-menu state.
    root: Select,
    /// Retained state of the add-provider flow (survives push/pop).
    add: ProviderFlow,
    /// Retained state of the manage-provider pages.
    manage: ManageFlow,
    /// Retained state of the model detail pages.
    model: ModelFlow,
    config: Config,
    /// Configuration this wizard started from, i.e. what the file held before the
    /// edits made here. Saves diff against it so concurrent changes to other
    /// settings keep their saved value.
    baseline: Config,
    path: PathBuf,
    saved: Option<Config>,
    status: Option<String>,
    /// Deterministic animation clock for async spinners. Advanced by `input`
    /// and `poll` only, never by wall-clock time, so rendering stays testable.
    tick: u64,
    /// Terminal height the renderer last reported, used to clamp `lines`.
    rows: usize,
    /// Exact height budget reported by the renderer (accounts for footer and
    /// padding rows). Overrides `rows * 3 / 5` when set.
    max_height: Option<usize>,
    /// Zero-based divider row immediately above the rendered composer block,
    /// subtracted from 1-based terminal SGR mouse click rows.
    top: usize,
    /// Rendered block height in rows; clicks below this row are ignored.
    viewport_height: usize,
    /// First unclamped content row shown at the top of the viewport.
    scroll_offset: usize,
    /// Set once a page two levels below a root action was pushed (a provider
    /// detail's own sub-page, a model page, …): the root then reopens at the top
    /// of the menu instead of restoring the last action.
    root_deep: bool,
}

impl Wizard {
    /// Entry point for `/provider`.
    pub fn new(config: Config, path: PathBuf) -> Self {
        let mut wizard = Self {
            parser: KeyParser::new(),
            pages: vec![Page::Root],
            root: Select::default(),
            add: ProviderFlow::new(),
            manage: ManageFlow::default(),
            model: ModelFlow::default(),
            baseline: config.clone(),
            config,
            path,
            saved: None,
            status: None,
            tick: 0,
            rows: UNBOUNDED_ROWS,
            max_height: None,
            top: 0,
            viewport_height: usize::MAX,
            scroll_offset: 0,
            root_deep: false,
        };
        wizard.rebuild_root();
        wizard
    }

    pub(crate) fn set_backspace_is_bs(&mut self, value: bool) {
        self.parser.set_backspace_is_bs(value);
    }

    /// Feed raw terminal bytes, flushing a lone `ESC` immediately for
    /// standalone unit tests. The live TUI host calls [`Self::input_deferred`]
    /// plus [`Self::expire_escape`].
    #[cfg(test)]
    pub fn input(&mut self, bytes: &[u8]) -> bool {
        self.tick = self.tick.wrapping_add(1);
        let mut keys = self.parser.push(bytes);
        // A lone ESC arrives as its own read: resolve it so standalone direct
        // callers do not wait on a follow-up flush. The live TUI host calls
        // `input_deferred` + `expire_escape` so split sequences over SSH/tmux
        // never close prematurely.
        if keys.is_empty() && bytes == [ESC_BYTE] {
            keys = self.parser.flush();
        }
        self.handle_with_offset(&keys)
    }

    /// Feed raw terminal bytes without flushing a trailing lone `ESC`. Call
    /// [`Self::expire_escape`] once stdin stays idle to emit `Key::Esc`.
    pub(crate) fn input_deferred(&mut self, bytes: &[u8]) -> bool {
        self.tick = self.tick.wrapping_add(1);
        let keys = self.parser.push(bytes);
        self.handle_with_offset(&keys)
    }

    pub(crate) fn escape_pending(&self) -> bool {
        self.parser.escape_pending()
    }

    /// Flush a pending standalone `ESC`. Returns `(keep_open, handled)`.
    pub(crate) fn expire_escape(&mut self) -> (bool, bool) {
        if !self.parser.escape_pending() {
            return (true, false);
        }
        let keys = self.parser.flush();
        (self.handle_with_offset(&keys), !keys.is_empty())
    }

    /// Styled ANSI content lines, already truncated to `width` display cells.
    /// Background-free and deterministic; the renderer adds the composer
    /// background and `\x1b[K`.
    pub fn lines(&self, width: usize) -> Vec<String> {
        let content = self.content(width);
        self.window(content)
    }

    /// Report the terminal height so `lines` can clamp an over-tall page to a
    /// scrollable window (at most 60% of the rows). The renderer calls this
    /// before asking for `lines`/`desired_height`.
    pub fn set_rows(&mut self, rows: usize) {
        self.rows = rows.max(1);
        self.max_height = None;
    }

    /// Clamp the scrollable window to the exact row budget left after the
    /// footer, padding rows, and divider.
    pub(crate) fn set_max_height(&mut self, max_height: usize) {
        self.max_height = Some(max_height.max(1));
    }

    /// Record the rendered viewport position so SGR mouse clicks map into
    /// block-relative content rows.
    pub(crate) fn set_bounds(&mut self, top: usize, height: usize, scroll: usize) {
        self.top = top;
        self.viewport_height = height;
        self.scroll_offset = scroll;
    }

    /// Number of content lines the renderer may show.
    fn window_limit(&self) -> usize {
        match self.max_height {
            Some(limit) => limit.max(1),
            None => self.rows.saturating_mul(3) / 5,
        }
    }

    /// First content line shown by [`Self::lines`] when a page is taller than
    /// the terminal's window budget.
    pub fn window_start(&self, width: usize) -> usize {
        let content = self.content(width);
        self.window_offset(&content)
    }

    fn window_offset(&self, content: &[String]) -> usize {
        let limit = self.window_limit();
        if content.len() <= limit {
            return 0;
        }
        let focus = content.iter().rposition(|line| line.contains('›'));
        let start = match focus {
            Some(focus) if focus >= limit => focus + 1 - limit,
            _ => 0,
        };
        start.min(content.len() - limit)
    }

    /// Clamp the full frame to `window_limit`, scrolling so the focused row is
    /// always inside the window. The focused row is the one carrying the `›`
    /// marker; when a page has several (a search row above a selected item),
    /// the lowest one — the actual selection — wins.
    fn window(&self, content: Vec<String>) -> Vec<String> {
        let limit = self.window_limit();
        if content.len() <= limit {
            return content;
        }
        let start = self.window_offset(&content);
        content.into_iter().skip(start).take(limit).collect()
    }

    /// Unclamped frame: breadcrumb, body, status and hints.
    fn content(&self, width: usize) -> Vec<String> {
        let mut lines = Vec::new();
        let (title, body) = if let Some(frame) =
            provider::frame(self.current(), &self.add, &self.manage, &self.config)
        {
            let mut title = format!("  {}", frame.crumb);
            if let Some(step) = frame.step {
                title = pad_column(&title, step, 0, width);
            }
            let mut body = Vec::new();
            if let Some(label) = frame.label {
                body.push(muted(&format!("  {label}"), width));
                body.push(String::new());
            }
            body.extend(self.add_body(width));
            (title, body)
        } else {
            match self.current() {
                Page::Root => ("  Providers".to_owned(), self.root_lines(width)),
                _ => (String::new(), Vec::new()),
            }
        };
        lines.push(styled(&title, width, TITLE));
        lines.push(String::new());
        lines.extend(body);
        if let Some(status) = self.status() {
            lines.push(String::new());
            lines.push(muted(&format!("  {status}"), width));
        }
        lines.push(String::new());
        lines.push(muted(&format!("  {}", self.hints()), width));
        lines
    }

    /// Natural height at width 80 (kept for standalone wizard callers).
    #[cfg(test)]
    pub fn desired_height(&self) -> usize {
        self.desired_height_at(80)
    }

    /// Natural height = rendered line count at `width`.
    pub(crate) fn desired_height_at(&self, width: usize) -> usize {
        self.lines(width).len()
    }

    /// Unclamped line count of the current page at `width`. The renderer uses
    /// it to draw the scrollbar thumb of a page taller than the visible window.
    pub(crate) fn content_height_at(&self, width: usize) -> usize {
        self.content(width).len()
    }

    /// Breadcrumb of the current page, e.g. `Providers / Add`.
    pub fn breadcrumb(&self) -> String {
        if let Some(frame) = provider::frame(self.current(), &self.add, &self.manage, &self.config)
        {
            return frame.crumb;
        }
        match self.current() {
            Page::Root => "Providers".to_owned(),
            _ => "Providers".to_owned(),
        }
    }

    /// Contextual key hints for the current page (plain text).
    pub fn hints(&self) -> String {
        if let Some(frame) = provider::frame(self.current(), &self.add, &self.manage, &self.config)
        {
            return frame.hints.to_owned();
        }
        match self.current() {
            Page::Root => "↑↓ select    enter continue    esc close".to_owned(),
            _ => "esc back".to_owned(),
        }
    }

    /// Transient status (async errors, "Saved", …) shown above the hints.
    pub fn status(&self) -> Option<&str> {
        self.status.as_deref()
    }

    /// Poll async workers. Returns `true` whenever the rendered frame may have
    /// changed: a model-fetch reply landed, a connection test finished, or the
    /// loading spinner advanced.
    ///
    /// The escape buffer is deliberately left untouched here: the host polls
    /// before every read, so flushing would destroy a sequence split across
    /// two reads (`\x1b[` then `B`). A lone `ESC` is resolved by `input`.
    pub fn poll(&mut self) -> bool {
        self.tick = self.tick.wrapping_add(1);
        let mut redraw = false;
        if self.add.poll_fetch() {
            redraw = true;
        }
        if let Some(status) = self.manage.poll_test() {
            self.set_status(Some(status));
            redraw = true;
        }
        if self.manage.poll_fetch(&self.config) {
            redraw = true;
        }
        redraw
    }

    /// Whether background work (a model fetch or a connection test) is in
    /// flight. The host uses this to wake up and repaint without a keystroke.
    pub fn busy(&self) -> bool {
        self.add.busy() || self.manage.busy()
    }

    /// Config as last saved, when a save happened this session.
    pub fn saved(&self) -> Option<&Config> {
        self.saved.as_ref()
    }

    /// Take the freshly saved config out; the host copies it into the live app.
    pub fn take_saved(&mut self) -> Option<Config> {
        self.saved.take()
    }

    // -- page stack -------------------------------------------------------

    /// Push a page, keeping the current one (and its retained state) below it.
    pub(crate) fn push(&mut self, page: Page) {
        // `root`, an action page and one level below it keep the root cursor;
        // anything deeper means the user walked away from the action itself.
        if self.pages.len() >= 3 {
            self.root_deep = true;
        }
        self.pages.push(page);
    }

    /// Pop the current page. Returns `false` when already at the root (the
    /// caller then decides whether to close the wizard).
    pub(crate) fn pop(&mut self) -> bool {
        if self.pages.len() <= 1 {
            return false;
        }
        let left = self.pages.pop();
        // The root remembers the action the user left it through, so `Esc` from
        // `Manage provider` returns to the same row. Coming back from a deeper
        // page (provider detail, a model page, the add flow) restarts at the top
        // of the menu: the menu then always opens predictably.
        if self.pages.len() == 1 {
            let keep =
                !self.root_deep && matches!(left, Some(Page::Manage) | Some(Page::DeletePick));
            self.root_deep = false;
            if !keep {
                self.root.click(0, VISIBLE);
            }
        }
        true
    }

    /// Pop back until `page` is the current page (used by `Edit configuration`).
    pub(crate) fn pop_to(&mut self, page: &Page) {
        if let Some(index) = self.pages.iter().position(|candidate| candidate == page) {
            self.pages.truncate(index + 1);
        }
    }

    /// Hand a freshly written config to the host and refresh the root menu.
    pub(crate) fn apply_saved(&mut self, config: Config) {
        // Publishing an unchanged config would make the host reload it for
        // nothing, so only re-publish when it actually differs.
        let changed = self.saved() != Some(&config);
        self.config = config.clone();
        // The saved configuration is now both the editor's state and the file
        // content, so the next save diffs against it.
        self.baseline = config.clone();
        if changed {
            self.saved = Some(config);
        }
        self.rebuild_root();
    }

    /// Current page (never panics: the stack is never empty).
    pub(crate) fn current(&self) -> &Page {
        self.pages.last().unwrap_or(&Page::Root)
    }

    /// Replace the transient status line (`None` clears it).
    pub(crate) fn set_status(&mut self, status: Option<String>) {
        self.status = status;
    }

    /// Rewrite the root menu after the provider set changed, preserving the
    /// selected action where it still exists.
    pub(crate) fn rebuild_root(&mut self) {
        let previous = self.root.selected;
        let mut actions = vec![Action::Add];
        if !self.config.providers.is_empty() {
            actions.push(Action::Manage);
            actions.push(Action::Delete);
        }
        let count = self.config.providers.len();
        let rows: Vec<Row> = actions.iter().map(|action| action.label(count)).collect();
        let selected = previous.min(rows.len().saturating_sub(1));
        self.root = Select::new(rows);
        self.root
            .click(selected.min(self.root.len().saturating_sub(1)), VISIBLE);
    }

    // -- input ------------------------------------------------------------

    fn handle_with_offset(&mut self, keys: &[Key]) -> bool {
        for &key in keys {
            let key = match key {
                Key::Click { col, row } => {
                    let Some(local) = row.checked_sub(self.top) else {
                        continue;
                    };
                    if local == 0 || local > self.viewport_height {
                        continue;
                    }
                    Key::Click {
                        col,
                        row: local.saturating_add(self.scroll_offset),
                    }
                }
                other => other,
            };
            if !self.handle_key(key) {
                return false;
            }
        }
        true
    }

    fn handle_key(&mut self, key: Key) -> bool {
        match self.current() {
            Page::Root => self.handle_root(key),
            Page::Manage
            | Page::Detail(_)
            | Page::DetailName(_)
            | Page::DetailProtocol(_)
            | Page::DetailBaseUrl(_)
            | Page::DetailAuth(_)
            | Page::DetailApiKey(_)
            | Page::DetailEnvVar(_)
            | Page::DetailHeaders(_)
            | Page::DetailHeaderName { .. }
            | Page::DetailHeaderValue { .. }
            | Page::Models(_)
            | Page::ViewModels(_)
            | Page::ModelFetch(_)
            | Page::ModelManual(_)
            | Page::ModelRemove(_)
            | Page::ModelRemoveConfirm(_)
            | Page::ModelRefresh(_) => self.handle_manage(key),
            Page::ModelDetail { .. }
            | Page::ModelLimits { .. }
            | Page::ModelThinking { .. }
            | Page::ModelEfforts { .. }
            | Page::ModelMapping { .. }
            | Page::ModelModalities { .. }
            | Page::ModelCapabilities { .. }
            | Page::ModelPricing { .. }
            | Page::ModelAdvanced { .. }
            | Page::ModelHeaders { .. }
            | Page::ModelParams { .. }
            | Page::ModelCompatibility { .. }
            | Page::ModelDelete { .. } => self.handle_model(key),
            Page::DeletePick | Page::DeleteConfirm { .. } => self.handle_delete(key),
            _ => self.handle_add(key),
        }
    }

    fn handle_root(&mut self, key: Key) -> bool {
        match key {
            Key::Up | Key::MouseWheelUp => self.root.up(VISIBLE),
            Key::Down | Key::MouseWheelDown => self.root.down(VISIBLE),
            Key::Home => self.root.home(),
            Key::End => self.root.end(VISIBLE),
            Key::PageUp => self.root.page(-1, VISIBLE),
            Key::PageDown => self.root.page(1, VISIBLE),
            Key::Enter => {
                if let Some(action) = self.root_action() {
                    match action {
                        Action::Add => self.push(Page::AddProtocol),
                        Action::Manage => {
                            self.rebuild_manage();
                            self.push(Page::Manage);
                        }
                        Action::Delete => {
                            self.rebuild_delete();
                            self.push(Page::DeletePick);
                        }
                    }
                }
            }
            // Terminal coordinates: `row` is 1-based inside the rendered
            // block. Title + blank line occupy rows 1-2, so items start at 3.
            Key::Click { row, .. } => {
                let row = row.max(1);
                if let Some(index) = row.checked_sub(3)
                    && index < self.root.len()
                {
                    self.root.click(index, VISIBLE);
                }
            }
            // Closing the wizard abandons any add draft, so ask first when
            // the flow was modified (Cancel returns to the root menu).
            Key::Esc | Key::CtrlC => {
                if self.add.dirty() {
                    self.push(Page::UnsavedChanges);
                } else {
                    return false;
                }
            }
            _ => {}
        }
        true
    }

    fn root_action(&self) -> Option<Action> {
        let has_providers = !self.config.providers.is_empty();
        match self.root.selected {
            0 => Some(Action::Add),
            1 if has_providers => Some(Action::Manage),
            2 if has_providers => Some(Action::Delete),
            _ => None,
        }
    }

    // -- rendering --------------------------------------------------------

    fn root_lines(&self, width: usize) -> Vec<String> {
        self.root
            .view(VISIBLE)
            .iter()
            .map(|view| render_row(view, width, None))
            .collect()
    }
}

impl fmt::Debug for Wizard {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Wizard")
            .field("pages", &self.pages.len())
            .field("breadcrumb", &self.breadcrumb())
            .finish_non_exhaustive()
    }
}

/// Configuration saved by a composer-swapping panel.
pub(crate) struct PanelSave {
    pub(crate) config: Config,
    pub(crate) affects_client: bool,
}

/// Outcome of routing input through a composer-swapping panel.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PanelOutcome {
    Open,
    Close,
    Exit,
}

/// Scrollbar geometry for a composer-swapping panel.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PanelScrollbar {
    pub top: usize,
    pub total: usize,
    pub start_row: usize,
    pub visible: usize,
}

/// Active section replacing the composer block in-place. Using one enum ensures
/// mutually exclusive ownership of the composer area.
#[derive(Debug)]
pub enum ComposerPanel {
    Provider(Box<Wizard>),
    Config(Box<ConfigPanel>),
    Mcp(Box<McpPanel>),
    Approval(Box<ApprovalPanel>),
}

impl ComposerPanel {
    pub fn provider(config: Config, path: PathBuf) -> Self {
        Self::Provider(Box::new(Wizard::new(config, path)))
    }

    pub fn config(config: Config, path: PathBuf, context: SettingContext) -> Self {
        Self::Config(Box::new(ConfigPanel::new(config, path, context)))
    }

    /// `/mcp` server management panel.
    pub fn mcp(panel: McpPanel) -> Self {
        Self::Mcp(Box::new(panel))
    }

    /// Single-use MCP tool approval view.
    pub fn approval(panel: ApprovalPanel) -> Self {
        Self::Approval(Box::new(panel))
    }

    pub(crate) fn set_context(&mut self, context: SettingContext) {
        match self {
            Self::Provider(_) | Self::Mcp(_) | Self::Approval(_) => {}
            Self::Config(panel) => panel.set_context(context),
        }
    }

    pub(crate) fn set_query(&mut self, query: &str) {
        match self {
            Self::Provider(_) | Self::Mcp(_) | Self::Approval(_) => {}
            Self::Config(panel) => panel.set_query(query),
        }
    }

    pub(crate) fn set_backspace_is_bs(&mut self, value: bool) {
        match self {
            Self::Provider(wizard) => wizard.set_backspace_is_bs(value),
            Self::Config(panel) => panel.set_backspace_is_bs(value),
            Self::Mcp(panel) => panel.set_backspace_is_bs(value),
            Self::Approval(panel) => panel.set_backspace_is_bs(value),
        }
    }

    pub(crate) fn set_rows(&mut self, rows: usize) {
        match self {
            Self::Provider(wizard) => wizard.set_rows(rows),
            Self::Config(panel) => panel.set_rows(rows),
            Self::Mcp(panel) => panel.set_rows(rows),
            Self::Approval(panel) => panel.set_rows(rows),
        }
    }

    pub(crate) fn set_max_height(&mut self, max_height: usize) {
        match self {
            Self::Provider(wizard) => wizard.set_max_height(max_height),
            Self::Config(panel) => panel.set_max_height(max_height),
            Self::Mcp(panel) => panel.set_max_height(max_height),
            Self::Approval(panel) => panel.set_max_height(max_height),
        }
    }

    pub(crate) fn set_bounds(&mut self, top: usize, height: usize, scroll: usize, width: usize) {
        match self {
            Self::Provider(wizard) => wizard.set_bounds(top, height, scroll),
            Self::Config(panel) => panel.set_bounds(top, height, scroll, width),
            Self::Mcp(panel) => panel.set_bounds(top, height, scroll, width),
            Self::Approval(panel) => panel.set_bounds(top, height, scroll, width),
        }
    }

    pub(crate) fn desired_height_at(&self, width: usize) -> usize {
        match self {
            Self::Provider(wizard) => wizard.desired_height_at(width),
            Self::Config(panel) => panel.desired_height_at(width),
            Self::Mcp(panel) => panel.desired_height_at(width),
            Self::Approval(panel) => panel.desired_height_at(width),
        }
    }

    pub(crate) fn scrollbar(&self, width: usize, height: usize) -> PanelScrollbar {
        match self {
            Self::Provider(wizard) => PanelScrollbar {
                top: wizard.window_start(width),
                total: wizard.content_height_at(width).max(height),
                start_row: 0,
                visible: height,
            },
            Self::Config(panel) => panel.scrollbar(width),
            Self::Mcp(panel) => panel.scrollbar(width, height),
            Self::Approval(panel) => panel.scrollbar(width, height),
        }
    }

    pub(crate) fn lines(&self, width: usize) -> Vec<String> {
        match self {
            Self::Provider(wizard) => wizard.lines(width),
            Self::Config(panel) => panel.lines(width),
            Self::Mcp(panel) => panel.lines(width),
            Self::Approval(panel) => panel.lines(width),
        }
    }

    pub(crate) fn input_bytes(&mut self, bytes: &[u8]) -> (PanelOutcome, usize) {
        match self {
            Self::Provider(wizard) => {
                let outcome = if wizard.input_deferred(bytes) {
                    PanelOutcome::Open
                } else {
                    PanelOutcome::Close
                };
                (outcome, bytes.len())
            }
            Self::Config(panel) => panel.input_bytes(bytes),
            Self::Mcp(panel) => panel.input_bytes(bytes),
            Self::Approval(panel) => panel.input_bytes(bytes),
        }
    }

    pub(crate) fn escape_pending(&self) -> bool {
        match self {
            Self::Provider(wizard) => wizard.escape_pending(),
            Self::Config(panel) => panel.escape_pending(),
            Self::Mcp(panel) => panel.escape_pending(),
            Self::Approval(panel) => panel.escape_pending(),
        }
    }

    pub(crate) fn expire_escape(&mut self) -> (PanelOutcome, bool) {
        match self {
            Self::Provider(wizard) => {
                let (keep_open, handled) = wizard.expire_escape();
                let outcome = if keep_open {
                    PanelOutcome::Open
                } else {
                    PanelOutcome::Close
                };
                (outcome, handled)
            }
            Self::Config(panel) => panel.expire_escape(),
            Self::Mcp(panel) => panel.expire_escape(),
            Self::Approval(panel) => panel.expire_escape(),
        }
    }

    pub(crate) fn poll(&mut self) -> bool {
        match self {
            Self::Provider(wizard) => wizard.poll(),
            Self::Config(_) => false,
            Self::Mcp(panel) => panel.poll(),
            Self::Approval(panel) => panel.poll(),
        }
    }

    pub(crate) fn busy(&self) -> bool {
        match self {
            Self::Provider(wizard) => wizard.busy(),
            Self::Config(_) => false,
            Self::Mcp(panel) => panel.busy(),
            Self::Approval(panel) => panel.busy(),
        }
    }

    /// Setting that asked for the shared model or effort selector.
    pub(crate) fn take_pick_request(&mut self) -> Option<crate::config::SettingId> {
        match self {
            Self::Provider(_) | Self::Mcp(_) | Self::Approval(_) => None,
            Self::Config(panel) => panel.take_pick_request(),
        }
    }

    /// Applies a row picked in the shared selector to this panel.
    pub(crate) fn apply_pick(&mut self, patch: crate::config::SettingPatch) {
        if let Self::Config(panel) = self {
            panel.apply_pick(patch);
        }
    }

    pub(crate) fn take_saved(&mut self) -> Option<PanelSave> {
        match self {
            Self::Provider(wizard) => wizard.take_saved().map(|config| PanelSave {
                config,
                affects_client: true,
            }),
            Self::Config(panel) => panel.take_saved(),
            Self::Mcp(_) | Self::Approval(_) => None,
        }
    }

    /// Committed MCP management change (save, enable/disable, remove, reload).
    /// Separate from the provider `Config` save path.
    pub(crate) fn take_mcp_change(&mut self) -> bool {
        match self {
            Self::Mcp(panel) => panel.take_mcp_change(),
            Self::Provider(_) | Self::Config(_) | Self::Approval(_) => false,
        }
    }

    /// An open management or approval view interrupts without touching the
    /// draft or attachments the user was composing.
    pub(crate) fn preserves_draft(&self) -> bool {
        matches!(self, Self::Mcp(_) | Self::Approval(_))
    }

    /// Pending approval id shown by an open approval view.
    pub(crate) fn approval_id(&self) -> Option<u64> {
        match self {
            Self::Approval(panel) => Some(panel.id()),
            _ => None,
        }
    }

    /// Re-read the pending approval for the open view; true on a redraw.
    pub(crate) fn refresh_approval(&mut self) -> bool {
        match self {
            Self::Approval(panel) => panel.refresh(),
            _ => false,
        }
    }

    /// True when the open approval view is no longer pending (expired,
    /// revoked or decided elsewhere) and must close without deciding again.
    pub(crate) fn approval_gone(&mut self) -> bool {
        match self {
            Self::Approval(panel) => panel.gone(),
            _ => false,
        }
    }

    pub(crate) fn restores_draft(&self) -> bool {
        match self {
            Self::Provider(_) => true,
            Self::Config(_) => false,
            Self::Mcp(_) => true,
            Self::Approval(_) => false,
        }
    }

    pub(crate) fn drains_immediately(&self) -> bool {
        match self {
            Self::Provider(_) => false,
            Self::Config(_) => true,
            Self::Mcp(_) | Self::Approval(_) => false,
        }
    }
}

const TITLE: &str = "\x1b[1;33m";
const DANGER: &str = "\x1b[31m";

fn styled(text: &str, width: usize, style: &str) -> String {
    let text = fit(text, width);
    if text.is_empty() {
        String::new()
    } else {
        format!("{style}{text}{RESET}")
    }
}

fn muted(text: &str, width: usize) -> String {
    styled(text, width, MUTED)
}

pub(crate) fn row_line(view: &RowView, width: usize) -> String {
    row_line_aligned(view, width, 0)
}

pub(crate) fn row_line_aligned(view: &RowView, width: usize, column: usize) -> String {
    render_row(view, width, Some(column))
}

// Size the plain text first so ANSI escapes never affect truncation or alignment.
// The root menu keeps its count inline. Other pages share a value column.
fn render_row(view: &RowView, width: usize, column: Option<usize>) -> String {
    if width <= 2 {
        return view.line_aligned(width, column.unwrap_or_default());
    }
    let (head, gap, value) = pad_column_parts(
        &view.head(),
        &view.note,
        column.unwrap_or_default(),
        width - 2,
    );
    let mut line = if view.marker && !head.is_empty() {
        let style = match view.label.as_str() {
            "Delete provider"
            | "Delete model"
            | "Delete models"
            | "Remove models"
            | "Remove authentication"
            | "Sign out"
            | "Discard" => DANGER,
            _ => ACCENT,
        };
        format!("{style}  {head}{RESET}")
    } else {
        format!("  {head}")
    };
    if !value.is_empty() {
        let gap = if column.is_some() { gap } else { gap.min(1) };
        line.push_str(&" ".repeat(gap));
        line.push_str(MUTED);
        line.push_str(&value);
        line.push_str(RESET);
    }
    line
}

#[cfg(test)]
mod tests;
