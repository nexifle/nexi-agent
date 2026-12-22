//! `/config` interactive global settings panel.
//!
//! Strictly driven from [`crate::config::SETTINGS`]: adding a global setting in
//! `src/config.rs` automatically renders, edits, validates, and saves it here
//! without duplicating keys, bounds, defaults, or parsers.
//!
//! Every rendered line is background-free and resets attributes using
//! [`super::RESET`] (`\x1b[22;39m`) rather than `\x1b[0m` so the composer's
//! surface tint stays intact.

use super::components::{
    COLUMN_GAP, Key, KeyParser, MAX_LABEL_COLUMN, TextInput, fit, pad_column_parts_with_gap,
    width_of,
};
use super::{
    DANGER, PanelOutcome, PanelSave, PanelScrollbar, RESET, TITLE, muted, provider, styled,
};
use crate::chat::clean;
use crate::config::{
    Config, EnumOption, SETTINGS, SettingContext, SettingId, SettingKind, SettingPatch,
    SettingSection, SettingSpec,
};
use crate::view::{ACCENT, MUTED};
use std::fmt;
use std::path::PathBuf;
use unicode_segmentation::UnicodeSegmentation;

/// Terminal-width breakpoints in inner cells (`width = cols - 4`).
const WIDE_WIDTH: usize = 64; // cols >= 68
const MEDIUM_WIDTH: usize = 36; // cols >= 40
const COMPACT_COLUMN_GAP: usize = 2;
const DEFAULT_WIDTH: usize = 80;
const UNBOUNDED_ROWS: usize = usize::MAX;

/// Highlighted foreground for customized (non-default) values.
const CUSTOM: &str = "\x1b[1;39m";
/// Subtle green foreground for confirmation status messages.
const SUCCESS: &str = "\x1b[32m";
const SEARCH_PLACEHOLDER: &str = "Filter settings…";
const EMPTY_SEARCH_DETAIL: &str = "Press Esc to clear the filter or / to refine.";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
    Browse,
    Search,
    Edit,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Status {
    Saved(&'static str),
    Error(String),
}

#[derive(Clone, Debug)]
struct BodyLine {
    text: String,
    setting: Option<usize>,
}

struct RenderedLayout {
    lines: Vec<String>,
    /// Setting index rendered on each visible line (for mouse hit-testing).
    line_settings: Vec<Option<usize>>,
    /// 0-based row offset of the sticky search bar when visible.
    search_row: Option<usize>,
    scroll: usize,
    /// 0-based row offset of the first scrollable body line inside `lines`.
    body_start: usize,
    /// Number of visible body lines rendered.
    body_visible: usize,
    /// Total number of body lines before scrolling.
    body_total: usize,
    /// Rendered rows per setting (`1` inline, `2` narrow stacked).
    rows_per_setting: usize,
}

struct DetailLines {
    primary: String,
    primary_muted: bool,
    secondary: Option<String>,
    secondary_is_error: bool,
    reserve_secondary: bool,
}

#[derive(Clone, Copy)]
struct Chrome {
    header: bool,
    top_gap: bool,
    search: bool,
    section_gaps: bool,
    bottom_gap: bool,
    divider: bool,
    desc: bool,
    note: bool,
    status: bool,
    hints: bool,
}

#[derive(Clone, Copy)]
struct ChromeInput {
    limit: usize,
    show_search: bool,
    has_status: bool,
    status_in_note: bool,
    rows_per_setting: usize,
    compact_body_len: usize,
    section_gap_count: usize,
    has_note: bool,
}

#[derive(Clone, Copy)]
struct InlineRow<'a> {
    head: &'a str,
    value: &'a str,
    placeholder: &'a str,
    enum_state: Option<(&'a [EnumOption], usize)>,
    focused: bool,
    editing: bool,
    is_default: bool,
}

#[derive(Clone, Copy)]
struct BodySpec<'a> {
    matches: &'a [usize],
    active: Option<usize>,
    width: usize,
    indent: &'a str,
    inner: usize,
    stacked: bool,
    section_gaps: bool,
}

#[derive(Clone, Copy)]
struct RowGrid<'a> {
    indent: &'a str,
    inner: usize,
    value_col: usize,
    min_gap: usize,
    wide: bool,
}

impl Chrome {
    fn non_body_rows(self) -> usize {
        usize::from(self.header)
            + usize::from(self.top_gap)
            + usize::from(self.search)
            + usize::from(self.bottom_gap)
            + usize::from(self.divider)
            + usize::from(self.desc)
            + usize::from(self.note)
            + usize::from(self.status)
            + usize::from(self.hints)
    }
}

/// Interactive `/config` composer-swapping panel.
pub struct ConfigPanel {
    pub(super) parser: KeyParser,
    config: Config,
    path: PathBuf,
    context: SettingContext,
    selected: usize,
    mode: Mode,
    /// `Model`/`Effort` row waiting for the shared chat selector to return.
    pick_request: Option<SettingId>,
    search: TextInput,
    edit: TextInput,
    status: Option<Status>,
    saved: Option<PanelSave>,
    rows: usize,
    max_height: Option<usize>,
    top: usize,
    viewport_height: usize,
    scroll: usize,
    last_width: usize,
}

impl fmt::Debug for ConfigPanel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ConfigPanel")
            .field("selected", &self.selected)
            .field("mode", &self.mode)
            .finish_non_exhaustive()
    }
}

impl ConfigPanel {
    pub fn new(config: Config, path: PathBuf, context: SettingContext) -> Self {
        Self {
            parser: KeyParser::new(),
            config,
            path,
            context,
            selected: 0,
            mode: Mode::Browse,
            pick_request: None,
            search: TextInput::new(),
            edit: TextInput::new(),
            status: None,
            saved: None,
            rows: UNBOUNDED_ROWS,
            max_height: None,
            top: 0,
            viewport_height: usize::MAX,
            scroll: 0,
            last_width: DEFAULT_WIDTH,
        }
    }

    pub(crate) fn set_context(&mut self, context: SettingContext) {
        self.context = context;
    }

    pub(crate) fn set_query(&mut self, query: &str) {
        let cleaned = clean(query).replace('\n', " ");
        let trimmed = cleaned.trim();
        if trimmed.is_empty() {
            self.search.clear();
        } else {
            self.search.set(trimmed);
        }
        self.sync_selection();
    }

    pub(crate) fn set_backspace_is_bs(&mut self, value: bool) {
        self.parser.set_backspace_is_bs(value);
    }

    pub(crate) fn set_rows(&mut self, rows: usize) {
        self.rows = rows.max(1);
        self.max_height = None;
    }

    pub(crate) fn set_max_height(&mut self, max_height: usize) {
        self.max_height = Some(max_height.max(1));
    }

    pub(crate) fn set_bounds(&mut self, top: usize, height: usize, scroll: usize, width: usize) {
        self.top = top;
        self.viewport_height = height;
        self.scroll = scroll;
        self.last_width = width;
    }

    pub(crate) fn desired_height_at(&self, width: usize) -> usize {
        self.layout(width).lines.len()
    }

    pub(crate) fn scrollbar(&self, width: usize) -> PanelScrollbar {
        let layout = self.layout(width);
        PanelScrollbar {
            top: layout.scroll,
            total: layout.body_total,
            start_row: layout.body_start,
            visible: layout.body_visible,
        }
    }

    pub(crate) fn lines(&self, width: usize) -> Vec<String> {
        self.layout(width).lines
    }

    pub(crate) fn escape_pending(&self) -> bool {
        self.parser.escape_pending()
    }

    pub(crate) fn take_saved(&mut self) -> Option<PanelSave> {
        self.saved.take()
    }

    #[cfg(test)]
    pub(crate) fn input_deferred(&mut self, bytes: &[u8]) -> PanelOutcome {
        self.input_bytes(bytes).0
    }

    /// Stop at a selector request so the next byte goes to the picker.
    pub(crate) fn input_bytes(&mut self, bytes: &[u8]) -> (PanelOutcome, usize) {
        for (i, byte) in bytes.iter().enumerate() {
            let keys = self.parser.push(std::slice::from_ref(byte));
            let outcome = self.handle_keys(&keys);
            if outcome != PanelOutcome::Open || self.pick_request.is_some() {
                return (outcome, i + 1);
            }
        }
        (PanelOutcome::Open, bytes.len())
    }

    pub(crate) fn expire_escape(&mut self) -> (PanelOutcome, bool) {
        if !self.parser.escape_pending() {
            return (PanelOutcome::Open, false);
        }
        let keys = self.parser.flush();
        (self.handle_keys(&keys), !keys.is_empty())
    }

    fn window_limit(&self) -> usize {
        match self.max_height {
            Some(limit) => limit.max(1),
            None => (self.rows.saturating_mul(3) / 5).max(1),
        }
    }

    fn page_step(&self) -> usize {
        let layout = self.layout(self.last_width);
        (layout.body_visible / layout.rows_per_setting)
            .saturating_sub(1)
            .max(1)
    }

    fn has_filter(&self) -> bool {
        !self.search.value().trim().is_empty()
    }

    fn filtered_indices(&self) -> Vec<usize> {
        let query = self.search.value();
        SETTINGS
            .iter()
            .enumerate()
            .filter_map(|(index, spec)| spec.matches_query(query).then_some(index))
            .collect()
    }

    fn active_selection(&self, matches: &[usize]) -> Option<usize> {
        if matches.contains(&self.selected) {
            Some(self.selected)
        } else {
            matches.first().copied()
        }
    }

    fn sync_selection(&mut self) {
        let matches = self.filtered_indices();
        if let Some(&first) = matches.first()
            && !matches.contains(&self.selected)
        {
            self.selected = first;
            self.scroll = 0;
        }
    }

    fn enter_search(&mut self) {
        self.mode = Mode::Search;
        self.search.end();
        self.status = None;
    }

    fn leave_search_keeping_filter(&mut self) {
        if self.search.value().trim().is_empty() {
            self.search.clear();
        }
        self.mode = Mode::Browse;
    }

    fn handle_keys(&mut self, keys: &[Key]) -> PanelOutcome {
        for &key in keys {
            let outcome = match self.mode {
                Mode::Browse => self.handle_browse_key(key),
                Mode::Search => self.handle_search_key(key),
                Mode::Edit => self.handle_edit_key(key),
            };
            if outcome != PanelOutcome::Open {
                return outcome;
            }
        }
        PanelOutcome::Open
    }

    fn handle_nav_key(&mut self, key: Key, allow_home_end: bool) -> bool {
        let is_nav = matches!(
            key,
            Key::Up
                | Key::Down
                | Key::MouseWheelUp
                | Key::MouseWheelDown
                | Key::PageUp
                | Key::PageDown
        ) || (allow_home_end && matches!(key, Key::Home | Key::End));
        if !is_nav {
            return false;
        }
        let matches = self.filtered_indices();
        let Some(last) = matches.len().checked_sub(1) else {
            return true;
        };
        let pos = matches
            .iter()
            .position(|&index| index == self.selected)
            .unwrap_or(0);
        let next_pos = match key {
            Key::Up => {
                if pos == 0 {
                    last
                } else {
                    pos - 1
                }
            }
            Key::Down => (pos + 1) % matches.len(),
            Key::MouseWheelUp => pos.saturating_sub(1),
            Key::MouseWheelDown => (pos + 1).min(last),
            Key::Home => 0,
            Key::End => last,
            Key::PageUp => pos.saturating_sub(self.page_step()),
            Key::PageDown => (pos + self.page_step()).min(last),
            _ => return false,
        };
        let next = matches[next_pos];
        if next != self.selected {
            self.selected = next;
            self.status = None;
        }
        true
    }

    fn handle_browse_key(&mut self, key: Key) -> PanelOutcome {
        if self.handle_nav_key(key, true) {
            return PanelOutcome::Open;
        }
        match key {
            Key::CtrlD => return PanelOutcome::Exit,
            Key::Esc | Key::CtrlC => {
                if self.has_filter() {
                    self.search.clear();
                    self.status = None;
                    self.sync_selection();
                } else {
                    return PanelOutcome::Close;
                }
            }
            Key::Char('/') | Key::CtrlF => self.enter_search(),
            Key::Char(ch) if !ch.is_control() && ch != ' ' => {
                self.enter_search();
                self.search.insert(ch);
                self.sync_selection();
            }
            Key::Backspace if self.has_filter() => {
                self.enter_search();
                self.search.backspace();
                self.sync_selection();
            }
            Key::CtrlW if self.has_filter() => {
                self.enter_search();
                self.search.delete_word();
                self.sync_selection();
            }
            Key::Enter => {
                let matches = self.filtered_indices();
                if let Some(index) = self.active_selection(&matches) {
                    self.selected = index;
                    let spec = &SETTINGS[index];
                    match spec.kind {
                        SettingKind::Enum(_) => {
                            if let Some(patch) = spec.id.cycle_value_for(&self.config, self.context)
                            {
                                self.save_patch(patch);
                            }
                        }
                        SettingKind::Model | SettingKind::Effort => self.request_pick(index),
                        _ => self.open_editor(index),
                    }
                }
            }
            Key::Space | Key::Right => {
                let matches = self.filtered_indices();
                if let Some(index) = self.active_selection(&matches) {
                    self.selected = index;
                    let spec = &SETTINGS[index];
                    if let Some(patch) = spec.id.step_value_for(&self.config, self.context, 1) {
                        self.save_patch(patch);
                    }
                }
            }
            Key::Left => {
                let matches = self.filtered_indices();
                if let Some(index) = self.active_selection(&matches) {
                    self.selected = index;
                    let spec = &SETTINGS[index];
                    if let Some(patch) = spec.id.step_value_for(&self.config, self.context, -1) {
                        self.save_patch(patch);
                    }
                }
            }
            Key::Click { row, .. } => self.handle_click(row),
            _ => {}
        }
        PanelOutcome::Open
    }

    fn handle_search_key(&mut self, key: Key) -> PanelOutcome {
        if key == Key::CtrlD {
            return PanelOutcome::Exit;
        }
        if key == Key::CtrlA {
            self.search.home();
            return PanelOutcome::Open;
        }
        if self.handle_nav_key(key, false) {
            return PanelOutcome::Open;
        }
        if let Some(changed) = provider::text_edit(&mut self.search, key) {
            if changed {
                self.status = None;
                self.sync_selection();
            }
            return PanelOutcome::Open;
        }
        match key {
            Key::Enter => self.leave_search_keeping_filter(),
            Key::Esc => {
                self.search.clear();
                self.mode = Mode::Browse;
                self.status = None;
                self.sync_selection();
            }
            Key::CtrlC => {
                if self.search.is_empty() {
                    self.mode = Mode::Browse;
                } else {
                    self.search.clear();
                    self.sync_selection();
                }
                self.status = None;
            }
            Key::Click { row, .. } => self.handle_click(row),
            _ => {}
        }
        PanelOutcome::Open
    }

    fn handle_edit_key(&mut self, key: Key) -> PanelOutcome {
        if key == Key::CtrlD {
            return PanelOutcome::Exit;
        }
        if key == Key::CtrlA {
            self.edit.home();
            return PanelOutcome::Open;
        }
        if let Some(changed) = provider::text_edit(&mut self.edit, key) {
            if changed {
                self.status = None;
            }
            return PanelOutcome::Open;
        }
        match key {
            Key::Enter => {
                let spec = &SETTINGS[self.selected];
                match spec.id.parse_input(self.edit.value()) {
                    Ok(patch) => {
                        if self.config.setting_matches_for(&patch, self.context) {
                            self.mode = Mode::Browse;
                            self.edit.clear();
                            self.status = None;
                        } else if self.save_patch(patch) {
                            self.mode = Mode::Browse;
                            self.edit.clear();
                        }
                    }
                    Err(error) => {
                        self.status = Some(Status::Error(error));
                    }
                }
            }
            Key::Esc => {
                self.mode = Mode::Browse;
                self.edit.clear();
                self.status = None;
            }
            Key::CtrlC => {
                if self.edit.is_empty() {
                    self.mode = Mode::Browse;
                } else {
                    self.edit.clear();
                }
                self.status = None;
            }
            _ => {}
        }
        PanelOutcome::Open
    }

    fn handle_click(&mut self, row: usize) {
        let Some(local) = row.checked_sub(self.top) else {
            return;
        };
        if local == 0 || local > self.viewport_height {
            return;
        }
        let line_idx = local - 1;
        let layout = self.layout(self.last_width);
        if layout.search_row == Some(line_idx) && self.mode != Mode::Edit {
            self.enter_search();
            return;
        }
        if let Some(Some(index)) = layout.line_settings.get(line_idx) {
            if self.mode == Mode::Search {
                self.leave_search_keeping_filter();
            }
            if *index == self.selected && self.mode != Mode::Edit {
                let spec = &SETTINGS[*index];
                if matches!(spec.kind, SettingKind::Model | SettingKind::Effort) {
                    self.request_pick(*index);
                    return;
                }
                if let Some(patch) = spec.id.step_value_for(&self.config, self.context, 1) {
                    self.save_patch(patch);
                    return;
                }
            }
            self.selected = *index;
            self.status = None;
        }
    }

    /// Asks the chat host for the shared `/models`-style selector of a
    /// `Model`/`Effort` row. The panel parks itself until the selector returns.
    fn request_pick(&mut self, index: usize) {
        let id = SETTINGS[index].id;
        if !matches!(id, SettingId::SubagentModel | SettingId::SubagentEffort) {
            return;
        }
        self.pick_request = Some(id);
        self.status = None;
    }

    /// Setting waiting for a selector result, taken by the chat host.
    pub(crate) fn take_pick_request(&mut self) -> Option<SettingId> {
        self.pick_request.take()
    }

    /// Applies the row picked in the shared selector.
    pub(crate) fn apply_pick(&mut self, patch: SettingPatch) {
        if self.config.setting_matches_for(&patch, self.context) {
            self.status = None;
            return;
        }
        self.save_patch(patch);
    }

    fn open_editor(&mut self, index: usize) {
        let spec = &SETTINGS[index];
        self.edit.set(self.config.format_setting_input(spec.id));
        self.mode = Mode::Edit;
        self.status = None;
    }

    fn save_patch(&mut self, patch: SettingPatch) -> bool {
        if let SettingPatch::SessionMemory(override_value) = patch {
            self.context.session_memory = override_value;
            let prev_affects = self.saved.as_ref().is_some_and(|s| s.affects_client);
            self.saved = Some(PanelSave {
                config: self.config.clone(),
                affects_client: prev_affects,
                session_memory: Some(override_value),
            });
            self.status = Some(Status::Saved(
                "Updated for this session · applies next turn",
            ));
            return true;
        }
        let affects_client = patch.affects_client();
        match Config::save_setting(&self.path, patch) {
            Ok(updated) => {
                self.config = updated.clone();
                let prev_affects = self.saved.as_ref().is_some_and(|s| s.affects_client);
                let prev_session_memory = self.saved.as_ref().and_then(|s| s.session_memory);
                self.saved = Some(PanelSave {
                    config: updated,
                    affects_client: prev_affects || affects_client,
                    session_memory: prev_session_memory,
                });
                self.status = Some(Status::Saved(if affects_client {
                    "Saved · applies next turn"
                } else {
                    "Saved"
                }));
                true
            }
            Err(error) => {
                self.status = Some(Status::Error(format!(
                    "Unable to save configuration: {error}"
                )));
                false
            }
        }
    }

    fn layout(&self, width: usize) -> RenderedLayout {
        let limit = self.window_limit().max(1);
        let indent = if width >= 12 { "  " } else { "" };
        let inner = width.saturating_sub(indent.len());
        let has_status = self.status.is_some();
        let narrow = width < MEDIUM_WIDTH;
        let filtered = self.has_filter();
        let show_search = self.mode == Mode::Search || filtered;
        let matches = self.filtered_indices();
        let active = self.active_selection(&matches);
        let sections = section_count(&matches);
        let section_gap_count = sections.saturating_sub(1);
        let stacked = narrow
            && !matches.is_empty()
            && limit >= 4 + usize::from(has_status) + usize::from(show_search);
        let rows_per_setting = 1 + usize::from(stacked);
        let compact_body_len = if matches.is_empty() {
            1
        } else {
            sections + matches.len() * rows_per_setting
        };

        let status_in_note =
            self.mode == Mode::Edit && matches!(self.status, Some(Status::Error(_)));
        let detail = self.detail_lines(active, inner);
        let chrome = choose_chrome(ChromeInput {
            limit,
            show_search,
            has_status,
            status_in_note,
            rows_per_setting,
            compact_body_len,
            section_gap_count,
            has_note: detail.reserve_secondary || detail.secondary.is_some(),
        });

        let body = self.build_body(BodySpec {
            matches: &matches,
            active,
            width,
            indent,
            inner,
            stacked,
            section_gaps: chrome.section_gaps,
        });
        let body_budget = limit.saturating_sub(chrome.non_body_rows()).max(1);
        let scroll = active
            .map(|selected| compute_scroll(self.scroll, &body, selected, body_budget))
            .unwrap_or(0);
        let body_visible = body.len().min(body_budget);
        let body_total = body.len();

        let mut lines = Vec::with_capacity(limit.min(chrome.non_body_rows() + body_visible));
        let mut line_settings = Vec::with_capacity(lines.capacity());
        let mut push = |text: String, setting: Option<usize>| -> usize {
            let row = lines.len();
            lines.push(text);
            line_settings.push(setting);
            row
        };

        if chrome.header {
            push(
                self.render_header(&matches, filtered, width, indent, inner),
                None,
            );
        }
        if chrome.top_gap {
            push(String::new(), None);
        }
        let search_row = chrome
            .search
            .then(|| push(self.render_search_bar(width, indent, inner), None));
        let body_start =
            usize::from(chrome.header) + usize::from(chrome.top_gap) + usize::from(chrome.search);
        let mut slice_end = scroll + body_visible;
        // Avoid leaving a section heading dangling alone on the last visible
        // row when further items sit scrolled off below it.
        if body.len() > body_budget
            && body_visible > 0
            && slice_end < body.len()
            && body[slice_end - 1].setting.is_none()
            && !body[slice_end - 1].text.is_empty()
        {
            slice_end -= 1;
        }
        for line in &body[scroll..slice_end] {
            push(line.text.clone(), line.setting);
        }
        for _ in slice_end..scroll + body_visible {
            push(String::new(), None);
        }
        if chrome.bottom_gap {
            push(String::new(), None);
        }
        if chrome.divider {
            let rule = if inner == 0 {
                String::new()
            } else {
                styled(&format!("{indent}{}", "─".repeat(inner)), width, MUTED)
            };
            push(rule, None);
        }
        if chrome.desc {
            let line = if detail.primary_muted {
                muted(&format!("{indent}{}", detail.primary), width)
            } else {
                fit(&format!("{indent}{}", detail.primary), width)
            };
            push(line, None);
        }
        if chrome.note {
            let line = match &detail.secondary {
                Some(text) if detail.secondary_is_error => {
                    styled(&format!("{indent}{text}"), width, DANGER)
                }
                Some(text) => styled(&format!("{indent}{text}"), width, MUTED),
                None => String::new(),
            };
            push(line, None);
        }
        if chrome.status
            && let Some(status) = &self.status
        {
            push(render_status(status, indent, width), None);
        }
        if chrome.hints {
            let control = active
                .and_then(|index| SETTINGS.get(index))
                .map_or(Control::Text, setting_control);
            let hints = select_hints(self.mode, filtered, control, inner);
            push(muted(&format!("{indent}{hints}"), width), None);
        }

        RenderedLayout {
            lines,
            line_settings,
            search_row,
            scroll,
            body_start,
            body_visible,
            body_total,
            rows_per_setting,
        }
    }

    fn detail_lines(&self, active: Option<usize>, inner: usize) -> DetailLines {
        let Some(spec) = active.and_then(|index| SETTINGS.get(index)) else {
            return DetailLines {
                primary: EMPTY_SEARCH_DETAIL.to_owned(),
                primary_muted: true,
                secondary: None,
                secondary_is_error: false,
                reserve_secondary: false,
            };
        };
        if self.mode == Mode::Edit {
            if let Some(Status::Error(message)) = &self.status {
                return DetailLines {
                    primary: spec.input_hint.to_owned(),
                    primary_muted: false,
                    secondary: Some(clean(message).replace('\n', " ")),
                    secondary_is_error: true,
                    reserve_secondary: true,
                };
            }
            let preview =
                self.config
                    .preview_setting_input(spec.id, self.edit.value(), self.context);
            return DetailLines {
                primary: spec.input_hint.to_owned(),
                primary_muted: false,
                secondary: preview.map(|p| p.text),
                secondary_is_error: false,
                reserve_secondary: true,
            };
        }
        let primary = match spec.kind {
            SettingKind::Enum(_) => self
                .config
                .selected_enum_description_for(spec.id, self.context)
                .map(|description| {
                    let label = self.config.format_setting_for(spec.id, self.context);
                    let prefixed = format!("{label} — {description}");
                    if width_of(&prefixed) <= inner {
                        prefixed
                    } else {
                        description.to_owned()
                    }
                })
                .unwrap_or_else(|| spec.description.to_owned()),
            _ => spec.description.to_owned(),
        };
        DetailLines {
            primary,
            primary_muted: false,
            secondary: Some(self.config.setting_detail_note(spec.id, self.context)),
            secondary_is_error: false,
            reserve_secondary: true,
        }
    }

    fn render_header(
        &self,
        matches: &[usize],
        filtered: bool,
        width: usize,
        indent: &str,
        inner: usize,
    ) -> String {
        let title = "Config";
        let total = SETTINGS.len();
        let (wide_counter, short_counter) = if !filtered {
            let counter = format!("{}/{}", (self.selected + 1).min(total), total);
            (counter.clone(), counter)
        } else if matches.is_empty() {
            let counter = format!("0/{total}");
            (counter.clone(), counter)
        } else {
            let pos = matches
                .iter()
                .position(|&index| index == self.selected)
                .unwrap_or(0)
                + 1;
            let short = format!("{pos}/{}", matches.len());
            let wide = format!("{short} of {total}");
            (wide, short)
        };
        let counter = if width >= 32 && title.len() + 2 + wide_counter.len() <= inner {
            wide_counter
        } else {
            short_counter
        };
        if width >= 16 && total > 0 && title.len() + 2 + counter.len() <= inner {
            let gap = inner - title.len() - counter.len();
            format!(
                "{indent}{TITLE}{title}{RESET}{}{MUTED}{counter}{RESET}",
                " ".repeat(gap)
            )
        } else {
            styled(&format!("{indent}{title}"), width, TITLE)
        }
    }

    fn render_search_bar(&self, width: usize, indent: &str, inner: usize) -> String {
        if width == 0 {
            return String::new();
        }
        if self.mode != Mode::Search {
            let prefix = if inner >= 2 { "/ " } else { "/" };
            return muted(&format!("{indent}{prefix}{}", self.search.value()), width);
        }
        if inner == 0 {
            return String::new();
        }
        if inner == 1 {
            return "█".to_owned();
        }
        let prefix = if inner >= 3 { "/ " } else { "/" };
        let budget = inner - prefix.len();
        let input = render_inline_input(
            self.search.value(),
            self.search.cursor,
            SEARCH_PLACEHOLDER,
            budget,
        );
        format!("{indent}{ACCENT}{prefix}{RESET}{input}")
    }

    fn build_body(&self, spec: BodySpec<'_>) -> Vec<BodyLine> {
        let BodySpec {
            matches,
            active,
            width,
            indent,
            inner,
            stacked,
            section_gaps,
        } = spec;
        if matches.is_empty() {
            let query = clean(self.search.value().trim()).replace('\n', " ");
            return vec![BodyLine {
                text: muted(&format!("{indent}No settings match \"{query}\""), width),
                setting: None,
            }];
        }
        let wide = width >= WIDE_WIDTH;
        let widest_label = SETTINGS
            .iter()
            .map(|spec| width_of(spec.label))
            .max()
            .unwrap_or(0);
        let gap = if wide { COLUMN_GAP } else { COMPACT_COLUMN_GAP };
        let value_col = (2 + widest_label).min(MAX_LABEL_COLUMN) + gap;
        let grid = RowGrid {
            indent,
            inner,
            value_col,
            min_gap: gap,
            wide,
        };

        let mut body = Vec::new();
        let mut prev_section: Option<SettingSection> = None;
        for &index in matches {
            let spec = &SETTINGS[index];
            if prev_section != Some(spec.section) {
                if prev_section.is_some() && section_gaps {
                    body.push(BodyLine {
                        text: String::new(),
                        setting: None,
                    });
                }
                body.push(BodyLine {
                    text: styled(&format!("{indent}{}", spec.section.title()), width, MUTED),
                    setting: None,
                });
                prev_section = Some(spec.section);
            }
            let focused = active == Some(index);
            let editing_here = focused && self.mode == Mode::Edit;
            let marker = if focused { "› " } else { "  " };
            let head = format!("{marker}{}", spec.label);
            let value = self.config.format_setting_for(spec.id, self.context);
            let is_default = self.config.setting_is_default_for(spec.id, self.context);
            let enum_state = match spec.kind {
                SettingKind::Enum(options) => self
                    .config
                    .selected_enum_index_for(spec.id, self.context)
                    .map(|selected| (options, selected)),
                _ => None,
            };

            if stacked {
                let label_text = fit(&head, inner);
                let label_line = if focused && !label_text.is_empty() {
                    format!("{indent}{ACCENT}{label_text}{RESET}")
                } else {
                    format!("{indent}{label_text}")
                };
                let val_pad = if width >= 12 { "    " } else { "  " };
                let val_budget = width.saturating_sub(val_pad.len());
                let val_line = if editing_here {
                    let editor = render_inline_input(
                        self.edit.value(),
                        self.edit.cursor,
                        spec.placeholder,
                        val_budget,
                    );
                    format!("{val_pad}{editor}")
                } else if let Some((options, selected)) = enum_state
                    && let Some((styled_enum, _)) =
                        render_enum_styled(options, selected, is_default, focused, val_budget)
                {
                    format!("{val_pad}{styled_enum}")
                } else {
                    let fitted = fit(&value, val_budget);
                    let style = value_style(is_default);
                    if fitted.is_empty() {
                        String::new()
                    } else {
                        format!("{val_pad}{style}{fitted}{RESET}")
                    }
                };
                body.push(BodyLine {
                    text: label_line,
                    setting: Some(index),
                });
                body.push(BodyLine {
                    text: val_line,
                    setting: Some(index),
                });
                continue;
            }

            let line = self.render_inline_row(
                grid,
                InlineRow {
                    head: &head,
                    value: &value,
                    placeholder: spec.placeholder,
                    enum_state,
                    focused,
                    editing: editing_here,
                    is_default,
                },
            );
            body.push(BodyLine {
                text: line,
                setting: Some(index),
            });
        }
        body
    }

    fn render_inline_row(&self, grid: RowGrid<'_>, row: InlineRow<'_>) -> String {
        let RowGrid {
            indent,
            inner,
            value_col,
            min_gap,
            wide,
        } = grid;
        let InlineRow {
            head,
            value,
            placeholder,
            enum_state,
            focused,
            editing: editing_here,
            is_default,
        } = row;
        if inner == 0 {
            return String::new();
        }
        if editing_here {
            let head_width = width_of(head);
            let min_gap = if wide { 2 } else { 1 };
            let target = value_col.max(head_width.saturating_add(min_gap));
            let (fitted_head, gap, editor_budget) = if target.saturating_add(6) <= inner {
                (head.to_owned(), target - head_width, inner - target)
            } else if head_width.saturating_add(1).saturating_add(4) <= inner {
                (head.to_owned(), 1, inner - head_width - 1)
            } else {
                let keep_editor = (inner / 2).max(1);
                let keep_head = inner.saturating_sub(keep_editor + 1);
                if keep_head == 0 {
                    (String::new(), 0, inner)
                } else {
                    let fitted = fit(head, keep_head);
                    let used = width_of(&fitted);
                    (fitted, 1, inner.saturating_sub(used + 1))
                }
            };
            let editor = render_inline_input(
                self.edit.value(),
                self.edit.cursor,
                placeholder,
                editor_budget,
            );
            let mut out = String::from(indent);
            if !fitted_head.is_empty() {
                out.push_str(ACCENT);
                out.push_str(&fitted_head);
                out.push_str(RESET);
            }
            if gap > 0 {
                out.push_str(&" ".repeat(gap));
            }
            if !editor.is_empty() {
                out.push_str(&editor);
            }
            return out;
        }

        if let Some((options, selected)) = enum_state {
            let head_width = width_of(head);
            let target = value_col.max(head_width.saturating_add(min_gap));
            if head_width <= inner
                && let Some((styled_enum, enum_width)) = render_enum_styled(
                    options,
                    selected,
                    is_default,
                    focused,
                    inner.saturating_sub(target),
                )
            {
                let gap = target - head_width;
                let mut out = String::from(indent);
                push_head(&mut out, head, focused);
                if gap > 0 {
                    out.push_str(&" ".repeat(gap));
                }
                out.push_str(&styled_enum);
                if wide && !is_default {
                    let tag = "  edited";
                    if target + enum_width + tag.len() <= inner {
                        out.push_str(ACCENT);
                        out.push_str(tag);
                        out.push_str(RESET);
                    }
                }
                return out;
            }
        }

        let (fitted_head, gap, fitted_value) =
            pad_column_parts_with_gap(head, value, value_col, inner, min_gap);
        let mut out = String::from(indent);
        push_head(&mut out, &fitted_head, focused);
        if gap > 0 {
            out.push_str(&" ".repeat(gap));
        }
        let style = value_style(is_default);
        if !fitted_value.is_empty() {
            out.push_str(style);
            out.push_str(&fitted_value);
            out.push_str(RESET);
        }
        if wide && !is_default && fitted_value == value {
            let used = width_of(&fitted_head) + gap + width_of(&fitted_value);
            let tag = "  edited";
            if used + tag.len() <= inner {
                out.push_str(ACCENT);
                out.push_str(tag);
                out.push_str(RESET);
            }
        }
        out
    }
}

fn push_head(out: &mut String, head: &str, focused: bool) {
    if head.is_empty() {
        return;
    }
    if focused {
        out.push_str(ACCENT);
        out.push_str(head);
        out.push_str(RESET);
    } else {
        out.push_str(head);
    }
}

/// Render an enum value as a segmented control (`● A  ○ B`) or stepper (`‹ A ›`)
/// when it fits within `budget` display cells; returns `None` so callers can fall
/// back to truncating the plain label cleanly.
fn render_enum_styled(
    options: &[EnumOption],
    selected: usize,
    is_default: bool,
    focused: bool,
    budget: usize,
) -> Option<(String, usize)> {
    let current = options.get(selected)?;
    let selected_bullet = width_of("● ");
    let idle_bullet = width_of("○ ");
    let segmented_width: usize = options
        .iter()
        .enumerate()
        .map(|(index, option)| {
            let sep = if index == 0 { 0 } else { 2 };
            let bullet = if index == selected {
                selected_bullet
            } else {
                idle_bullet
            };
            sep + bullet + width_of(option.label)
        })
        .sum();
    if options.len() >= 2 && segmented_width <= budget {
        let mut out = String::new();
        for (index, option) in options.iter().enumerate() {
            if index > 0 {
                out.push_str("  ");
            }
            if index == selected {
                out.push_str(ACCENT);
                out.push('●');
                out.push_str(RESET);
                out.push(' ');
                if is_default {
                    out.push_str(option.label);
                } else {
                    out.push_str(CUSTOM);
                    out.push_str(option.label);
                    out.push_str(RESET);
                }
            } else {
                out.push_str(MUTED);
                out.push_str("○ ");
                out.push_str(option.label);
                out.push_str(RESET);
            }
        }
        return Some((out, segmented_width));
    }

    let stepper_width = width_of("‹ ") + width_of(current.label) + width_of(" ›");
    if stepper_width <= budget {
        let out = if !is_default {
            format!(
                "{MUTED}‹ {RESET}{CUSTOM}{}{RESET}{MUTED} ›{RESET}",
                current.label
            )
        } else if focused {
            format!("{MUTED}‹ {RESET}{}{MUTED} ›{RESET}", current.label)
        } else {
            format!("{MUTED}‹ {} ›{RESET}", current.label)
        };
        return Some((out, stepper_width));
    }
    None
}

fn value_style(is_default: bool) -> &'static str {
    if is_default { MUTED } else { CUSTOM }
}

fn section_count(matches: &[usize]) -> usize {
    let mut prev: Option<SettingSection> = None;
    let mut count = 0;
    for &index in matches {
        let section = SETTINGS[index].section;
        if prev != Some(section) {
            count += 1;
            prev = Some(section);
        }
    }
    count
}

fn choose_chrome(input: ChromeInput) -> Chrome {
    let ChromeInput {
        limit,
        show_search,
        has_status,
        status_in_note,
        rows_per_setting,
        compact_body_len,
        section_gap_count,
        has_note,
    } = input;
    let mut chrome = Chrome {
        header: false,
        top_gap: false,
        search: false,
        section_gaps: false,
        bottom_gap: false,
        divider: false,
        desc: false,
        note: false,
        status: false,
        hints: false,
    };
    if limit <= 1 {
        return chrome;
    }
    if limit == 2 {
        chrome.status = has_status;
        chrome.hints = !has_status;
        return chrome;
    }
    chrome.header = true;
    chrome.search = show_search;
    if limit == 3 {
        if !show_search {
            chrome.status = has_status;
            chrome.hints = !has_status;
        }
        return chrome;
    }
    if limit == 4 && show_search {
        chrome.status = has_status;
        chrome.hints = !has_status;
        return chrome;
    }
    chrome.status = has_status;
    chrome.hints = true;

    let min_body = rows_per_setting;
    // Show the focused description (and secondary note/preview/error line) once
    // the focused row stays comfortably visible.
    if limit.saturating_sub(chrome.non_body_rows()) >= min_body + 2 {
        chrome.desc = true;
    }
    // While editing with a validation/save error, display it inside the note
    // slot directly beneath `input_hint` instead of adding an extra row.
    if status_in_note && chrome.desc {
        chrome.note = true;
        chrome.status = false;
    } else if has_note
        && chrome.desc
        && limit.saturating_sub(chrome.non_body_rows()) >= min_body + 3
    {
        chrome.note = true;
    }
    // Separate the list from the detail area with a subtle hairline when space
    // permits (including 80x24 where `limit == 14`), dropping it first on short
    // terminals before hiding `desc` or `hints`.
    if chrome.desc && limit.saturating_sub(chrome.non_body_rows()) >= min_body + 5 {
        chrome.divider = true;
    }

    // Add extra vertical breathing room only when it never introduces scrolling.
    let mut spare = limit.saturating_sub(chrome.non_body_rows() + compact_body_len);
    if section_gap_count > 0 && spare >= section_gap_count {
        chrome.section_gaps = true;
        spare -= section_gap_count;
    }
    if spare >= 1 {
        chrome.top_gap = true;
        spare -= 1;
    }
    if !chrome.divider && spare >= 1 {
        chrome.bottom_gap = true;
    }
    chrome
}

fn compute_scroll(current: usize, body: &[BodyLine], selected: usize, budget: usize) -> usize {
    if budget == 0 || body.len() <= budget {
        return 0;
    }
    let max_scroll = body.len() - budget;
    let first = body
        .iter()
        .position(|line| line.setting == Some(selected))
        .unwrap_or(0);
    let last = body
        .iter()
        .rposition(|line| line.setting == Some(selected))
        .unwrap_or(first);
    let mut scroll = current.min(max_scroll);
    if first < scroll {
        scroll = first;
    }
    if last >= scroll + budget {
        scroll = last + 1 - budget;
    }
    if first > 0
        && body[first - 1].setting.is_none()
        && !body[first - 1].text.is_empty()
        && first - 1 < scroll
        && last + 1 - (first - 1) <= budget
    {
        scroll = first - 1;
    }
    scroll.min(max_scroll)
}

fn render_status(status: &Status, indent: &str, width: usize) -> String {
    match status {
        Status::Saved(message) => styled(&format!("{indent}{message}"), width, SUCCESS),
        Status::Error(message) => {
            let cleaned = clean(message).replace('\n', " ");
            styled(&format!("{indent}{cleaned}"), width, DANGER)
        }
    }
}

/// How a setting row responds to browse-mode keys.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Control {
    /// Enter opens the inline editor; arrows do nothing.
    Text,
    /// Arrow keys, Space, and Enter switch between fixed options.
    Switch,
    /// Arrow keys and Space cycle values; Enter opens the shared chat picker.
    Pick,
}

fn setting_control(spec: &SettingSpec) -> Control {
    match spec.kind {
        SettingKind::Enum(_) => Control::Switch,
        SettingKind::Model | SettingKind::Effort => Control::Pick,
        _ => Control::Text,
    }
}

fn select_hints(mode: Mode, filtered: bool, control: Control, width: usize) -> &'static str {
    let options: &[&str] = match (mode, filtered, control) {
        (Mode::Edit, _, _) => &[
            "Enter save   Empty resets   Esc cancel",
            "Enter save  Empty resets  Esc cancel",
            "Enter save  Esc cancel",
            "Enter  Esc",
            "Esc",
        ],
        (Mode::Search, _, _) => &[
            "Type to filter   ↑↓ move   Enter select   Esc clear",
            "Type to filter  ↑↓  Enter select  Esc clear",
            "↑↓  Enter select  Esc clear",
            "Enter  Esc",
            "Esc",
        ],
        (Mode::Browse, true, Control::Switch) => &[
            "Type to filter   ↑↓   ←→/Space switch   Esc clear",
            "Type to filter  ←→/Space  Esc clear",
            "↑↓  ←→/Space  Esc clear",
            "←→  Esc",
            "Esc",
        ],
        (Mode::Browse, true, Control::Pick) => &[
            "Type to filter   ↑↓   Enter select   ←→ cycle   Esc clear",
            "Type to filter  Enter select  ←→  Esc clear",
            "↑↓  Enter select  ←→  Esc",
            "Enter Esc",
            "Esc",
        ],
        (Mode::Browse, true, Control::Text) => &[
            "Type to filter   ↑↓ move   Enter edit   Esc clear",
            "Type to filter  Enter edit  Esc clear",
            "↑↓  Enter edit  Esc clear",
            "Enter Esc",
            "Esc",
        ],
        (Mode::Browse, false, Control::Switch) => &[
            "Type to search   ↑↓   ←→/Space switch   Esc close",
            "Type to search  ←→/Space  Esc close",
            "↑↓  ←→/Space  Esc",
            "←→  Esc",
            "Esc",
        ],
        (Mode::Browse, false, Control::Pick) => &[
            "Type to search   ↑↓ move   Enter select   ←→ cycle   Esc close",
            "Type to search  Enter select  ←→  Esc close",
            "↑↓  Enter select  ←→  Esc",
            "Enter Esc",
            "Esc",
        ],
        (Mode::Browse, false, Control::Text) => &[
            "Type to search   ↑↓ move   Enter edit   Esc close",
            "Type to search  Enter edit  Esc close",
            "↑↓  Enter edit  Esc",
            "Enter Esc",
            "Esc",
        ],
    };
    options
        .iter()
        .copied()
        .find(|hint| width_of(hint) <= width)
        .unwrap_or("Esc")
}

/// Render an inline `TextInput` with a visible `█` caret, clipped horizontally
/// to at most `width` display cells on grapheme boundaries. When empty, shows
/// a muted ghost `placeholder` right after the caret when space permits.
fn render_inline_input(value: &str, cursor: usize, placeholder: &str, width: usize) -> String {
    if width == 0 {
        return String::new();
    }
    if width == 1 {
        return "█".to_owned();
    }
    if value.is_empty() {
        if placeholder.is_empty() || width < 4 {
            return "█".to_owned();
        }
        let hint = fit(placeholder, width - 2);
        if hint.is_empty() {
            return "█".to_owned();
        }
        return format!("█ {MUTED}{hint}{RESET}");
    }
    let cursor = cursor.min(value.len());
    let before = &value[..cursor];
    let after = &value[cursor..];
    if width_of(before) + 1 + width_of(after) <= width {
        return format!("{before}█{after}");
    }
    let after_budget = (width / 4).min(width_of(after));
    let before_budget = width - 1 - after_budget;
    let before_slice = tail_fit(before, before_budget);
    let remaining_after = width - 1 - width_of(&before_slice);
    let after_slice = fit(after, remaining_after);
    format!("{before_slice}█{after_slice}")
}

fn tail_fit(text: &str, width: usize) -> String {
    if width_of(text) <= width {
        return text.to_owned();
    }
    if width == 0 {
        return String::new();
    }
    let budget = width - 1;
    let mut start = text.len();
    let mut used = 0;
    for (index, grapheme) in text.grapheme_indices(true).rev() {
        let cells = width_of(grapheme);
        if used + cells > budget {
            break;
        }
        start = index;
        used += cells;
    }
    format!("…{}", &text[start..])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{AutoCompactScope, Effort, Provider, SettingId, SettingPatch};

    fn strip_sgr(text: &str) -> String {
        let mut out = String::new();
        let mut chars = text.chars();
        while let Some(ch) = chars.next() {
            if ch == '\x1b' {
                for next in chars.by_ref() {
                    if next == 'm' {
                        break;
                    }
                }
            } else {
                out.push(ch);
            }
        }
        out
    }

    fn panel_in(dir: &tempfile::TempDir) -> (ConfigPanel, PathBuf) {
        let path = dir.path().join("nested").join("config.toml");
        let panel = ConfigPanel::new(Config::default(), path.clone(), SettingContext::default());
        (panel, path)
    }

    fn joined_plain(panel: &ConfigPanel, width: usize) -> String {
        panel
            .lines(width)
            .iter()
            .map(|line| strip_sgr(line))
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn renders_only_registered_settings_grouped_by_section_without_shortcuts() {
        let dir = tempfile::tempdir().unwrap();
        let config = Config {
            scroll_lines: 8,
            ..Config::default()
        };
        let panel = ConfigPanel::new(
            config,
            dir.path().join("config.toml"),
            SettingContext::default(),
        );
        let raw_lines = panel.lines(76);
        let raw = raw_lines.join("\n");
        let plain = strip_sgr(&raw);

        assert!(plain.contains("Config"));
        assert!(plain.contains("1/11"));
        for section in ["Compaction", "Interface", "Requests", "Subagents"] {
            assert!(plain.contains(section), "missing section {section}");
        }
        for spec in SETTINGS {
            assert!(plain.contains(spec.label), "missing label {}", spec.label);
        }
        for forbidden in [
            "Default model",
            "Providers",
            "Thinking effort",
            "Presets",
            "Config file",
            "Request timeout (s)",
        ] {
            assert!(!plain.contains(forbidden), "unexpected row {forbidden}");
        }
        assert_eq!(plain.matches("› ").count(), 1);

        // Wide layout highlights customized values without repeating `  default` on unmodified rows.
        let scroll_line = raw_lines
            .iter()
            .find(|line| strip_sgr(line).contains("Scroll lines"))
            .unwrap();
        assert!(scroll_line.contains(CUSTOM), "customized value highlighted");
        assert!(strip_sgr(scroll_line).contains("8 lines"));
        assert!(strip_sgr(scroll_line).contains("edited"));
        assert!(!strip_sgr(scroll_line).contains("default"));

        let retry_line = raw_lines
            .iter()
            .find(|line| strip_sgr(line).contains("Max retries"))
            .unwrap();
        assert!(retry_line.contains(MUTED));
        assert!(strip_sgr(retry_line).contains("3 retries"));
        assert!(!strip_sgr(retry_line).contains("default"));

        // Enum row uses segmented display when wide enough.
        let scope_line = raw_lines
            .iter()
            .find(|line| strip_sgr(line).contains("Auto-compact scope"))
            .unwrap();
        assert!(
            strip_sgr(scope_line).contains("● Full request  ○ After initial input"),
            "expected segmented enum control: {scope_line:?}"
        );

        // Hairline divider separates list from detail area and carries no click target.
        let layout = panel.layout(76);
        let divider_idx = layout
            .lines
            .iter()
            .position(|line| strip_sgr(line).contains("───"))
            .expect("expected hairline divider");
        assert_eq!(layout.line_settings[divider_idx], None);

        // Primary description line is rendered in normal foreground (not MUTED).
        let desc_line = &layout.lines[divider_idx + 1];
        assert!(strip_sgr(desc_line).contains(SETTINGS[0].description));
        assert!(!desc_line.contains(MUTED), "description must not be muted");

        // Secondary note line is muted and states the trigger point and default.
        let note_line = &layout.lines[divider_idx + 2];
        assert!(note_line.contains(MUTED));
        let note = strip_sgr(note_line);
        assert!(
            note.contains("Triggers at 96,000 tokens (128k default)"),
            "{note}"
        );
        assert!(note.contains("Default: 75%"), "{note}");
        assert!(
            !note.contains("clamped") && !note.contains("hard cap"),
            "{note}"
        );
    }

    #[test]
    fn all_settings_edit_toggle_reset_and_persist_cleanly() {
        let dir = tempfile::tempdir().unwrap();
        let (mut panel, path) = panel_in(&dir);
        assert!(!path.exists(), "starts without config.toml (local mode)");

        // 0: Enter -> Enter on unchanged default stays default without creating config.toml.
        assert_eq!(panel.input_deferred(b"\r"), PanelOutcome::Open);
        assert!(panel.mode == Mode::Edit && panel.edit.is_empty());
        assert!(
            joined_plain(&panel, 76).contains(&format!("█ {}", SETTINGS[0].placeholder)),
            "empty edit shows ghost placeholder"
        );
        assert_eq!(panel.input_deferred(b"\r"), PanelOutcome::Open);
        assert_eq!(panel.mode, Mode::Browse);
        assert!(panel.take_saved().is_none());
        assert!(
            !path.exists(),
            "unchanged default must not create config.toml"
        );

        // Compaction threshold -> 85% then empty -> default 75%.
        assert_eq!(panel.input_deferred(b"\r85"), PanelOutcome::Open);
        assert!(joined_plain(&panel, 76).contains("→ 85% of 128k default = 108,800 tokens"));
        assert_eq!(panel.input_deferred(b"\r"), PanelOutcome::Open);
        assert_eq!(panel.mode, Mode::Browse);
        assert!(path.exists());
        let save = panel.take_saved().unwrap();
        assert!(save.affects_client);
        assert_eq!(save.config.model_auto_compact_threshold_percent, Some(85));
        assert!(joined_plain(&panel, 76).contains("Saved · applies next turn"));
        // Customized value pre-fills on Enter.
        panel.input_deferred(b"\r");
        assert_eq!(panel.edit.value(), "85");
        assert_eq!(panel.input_deferred(b"\x03\r"), PanelOutcome::Open);
        let save = panel.take_saved().unwrap();
        assert!(save.affects_client);
        assert_eq!(save.config.model_auto_compact_threshold_percent, None);

        // 1: Auto-compact scope -> toggle via Space, Enter, Right, and Left.
        panel.input_deferred(b"\x1b[B ");
        let save = panel.take_saved().unwrap();
        assert!(save.affects_client);
        assert_eq!(
            save.config.model_auto_compact_token_limit_scope,
            AutoCompactScope::BodyAfterPrefix
        );
        panel.input_deferred(b"\r");
        assert_eq!(
            panel
                .take_saved()
                .unwrap()
                .config
                .model_auto_compact_token_limit_scope,
            AutoCompactScope::Total
        );
        panel.input_deferred(b"\x1b[C");
        assert_eq!(
            panel
                .take_saved()
                .unwrap()
                .config
                .model_auto_compact_token_limit_scope,
            AutoCompactScope::BodyAfterPrefix
        );
        panel.input_deferred(b"\x1b[D");
        assert_eq!(
            panel
                .take_saved()
                .unwrap()
                .config
                .model_auto_compact_token_limit_scope,
            AutoCompactScope::Total
        );

        // 2: Scroll lines -> 12 (UI-only: affects_client == false), then reset -> 3.
        panel.input_deferred(b"\x1b[B\r12\r");
        let save = panel.take_saved().unwrap();
        assert!(!save.affects_client);
        assert_eq!(save.config.scroll_lines, 12);
        let text = joined_plain(&panel, 76);
        assert!(text.contains("Saved") && !text.contains("applies next turn"));
        panel.input_deferred(b"\r\x03\r");
        let save = panel.take_saved().unwrap();
        assert!(!save.affects_client);
        assert_eq!(save.config.scroll_lines, 3);

        // 3: Paste collapse lines -> 0 (off, UI-only), then reset -> 30.
        panel.input_deferred(b"\x1b[B\r0\r");
        let save = panel.take_saved().unwrap();
        assert!(!save.affects_client);
        assert_eq!(save.config.paste_collapse_lines, 0);
        assert!(joined_plain(&panel, 76).contains("off"));
        panel.input_deferred(b"\r\x03\r");
        assert_eq!(panel.take_saved().unwrap().config.paste_collapse_lines, 30);

        // 4: Notifications cycle immediately and survive a reload.
        use crate::config::Notifications;
        panel.input_deferred(b"\x1b[B");
        for mode in [
            Notifications::Always,
            Notifications::Off,
            Notifications::Unfocused,
        ] {
            panel.input_deferred(b" ");
            let save = panel.take_saved().unwrap();
            assert!(!save.affects_client);
            assert_eq!(save.config.notifications, mode);
            assert_eq!(Config::load(&path).unwrap().unwrap().notifications, mode);
        }

        // 5: Request timeout -> 45s (client-affecting), then reset -> 120.
        panel.input_deferred(b"\x1b[B\r45s\r");
        let save = panel.take_saved().unwrap();
        assert!(save.affects_client);
        assert_eq!(save.config.request_timeout_secs, 45);
        panel.input_deferred(b"\r\x03\r");
        assert_eq!(panel.take_saved().unwrap().config.request_timeout_secs, 120);

        // 6: Max retries -> 0 (off, client-affecting), then reset -> 3.
        panel.input_deferred(b"\x1b[B\r0\r");
        let save = panel.take_saved().unwrap();
        assert!(save.affects_client);
        assert_eq!(save.config.max_retries, 0);
        let retry_row = panel
            .lines(76)
            .into_iter()
            .find(|line| strip_sgr(line).contains("Max retries"))
            .unwrap();
        assert!(strip_sgr(&retry_row).contains("off"));
        assert!(!strip_sgr(&retry_row).contains("0 (off)"));
        panel.input_deferred(b"\r\x03\r");
        assert_eq!(panel.take_saved().unwrap().config.max_retries, 3);

        // 7: Subagent model -> Enter hands the row to the shared `/models`
        // selector; applying the inherit row keeps the default and saves nothing.
        panel.input_deferred(b"\x1b[B\r");
        assert_eq!(
            panel.take_pick_request(),
            Some(SettingId::SubagentModel),
            "Enter requests the shared model selector"
        );
        assert!(
            panel.take_pick_request().is_none(),
            "the request is taken once"
        );
        panel.apply_pick(SettingPatch::SubagentModel(None));
        assert!(panel.take_saved().is_none());

        // 8: Subagent effort -> same selector request; the model default keeps
        // the default and saves nothing.
        panel.input_deferred(b"\x1b[B\r");
        assert_eq!(panel.take_pick_request(), Some(SettingId::SubagentEffort));
        panel.apply_pick(SettingPatch::SubagentEffort(None));
        assert!(panel.take_saved().is_none());

        // Navigating clears the status message.
        panel.input_deferred(b"\x1b[A");
        assert!(panel.status.is_none());

        // Every setting returned to default; persisted file matches default config.
        let disk = Config::load(&path).unwrap().unwrap();
        assert_eq!(disk, Config::default());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
    }

    #[test]
    fn invalid_input_and_save_error_keep_inline_edit_open_with_red_status() {
        let dir = tempfile::tempdir().unwrap();
        let (mut panel, path) = panel_in(&dir);

        let invalid_cases: [(SettingId, &str); 8] = [
            (SettingId::AutoCompactThresholdPercent, "0"),
            (SettingId::AutoCompactThresholdPercent, "96"),
            (SettingId::AutoCompactThresholdPercent, "abc"),
            (SettingId::ScrollLines, "0"),
            (SettingId::ScrollLines, "101"),
            (SettingId::PasteCollapseLines, "-1"),
            (SettingId::RequestTimeoutSecs, "0"),
            (SettingId::MaxRetries, "99999999999999"),
        ];
        for (id, bad) in invalid_cases {
            panel.selected = SETTINGS.iter().position(|spec| spec.id == id).unwrap();
            panel.mode = Mode::Browse;
            panel.status = None;
            panel.input_deferred(b"\r");
            if !panel.edit.is_empty() {
                panel.input_deferred(b"\x03");
            }
            panel.input_deferred(format!("{bad}\r").as_bytes());
            assert_eq!(
                panel.mode,
                Mode::Edit,
                "{id:?} with {bad:?} must stay in edit mode"
            );
            assert_eq!(panel.edit.value(), bad);
            assert!(panel.take_saved().is_none());
            let raw = panel.lines(76).join("\n");
            assert!(raw.contains(DANGER), "error must be red for {id:?}: {raw}");
            assert!(!path.exists(), "invalid value must not create config.toml");
            // First Ctrl+C clears the invalid text; second cancels edit.
            panel.input_deferred(b"\x03");
            assert!(panel.mode == Mode::Edit && panel.edit.is_empty());
            panel.input_deferred(b"\x03");
            assert_eq!(panel.mode, Mode::Browse);
        }

        // Pre-existing invalid TOML triggers save error and stays in edit mode.
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "not valid = [toml").unwrap();
        panel.selected = SETTINGS
            .iter()
            .position(|spec| spec.id == SettingId::ScrollLines)
            .unwrap();
        panel.input_deferred(b"\r5\r");
        assert_eq!(panel.mode, Mode::Edit);
        assert!(panel.take_saved().is_none());
        let raw = panel.lines(76).join("\n");
        assert!(raw.contains(DANGER));
        assert!(strip_sgr(&raw).contains("Unable to save configuration"));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "not valid = [toml");
    }

    #[test]
    fn combined_pending_save_preserves_affects_client_true() {
        let dir = tempfile::tempdir().unwrap();
        let (mut panel, _) = panel_in(&dir);
        // Toggle AutoCompactScope (client-affecting) then edit ScrollLines (UI-only)
        // in one input call before draining `take_saved`.
        panel.input_deferred(b"\x1b[B \x1b[B\r9\r");
        let save = panel.take_saved().unwrap();
        assert!(save.affects_client);
        assert_eq!(save.config.scroll_lines, 9);
        assert_eq!(
            save.config.model_auto_compact_token_limit_scope,
            AutoCompactScope::BodyAfterPrefix
        );
    }

    #[test]
    fn cross_terminal_keys_navigation_and_ctrl_d_exit() {
        let dir = tempfile::tempdir().unwrap();
        let (mut panel, _) = panel_in(&dir);

        // Wrapping across section headings.
        panel.input_deferred(b"\x1b[A");
        assert_eq!(panel.selected, SETTINGS.len() - 1);
        panel.input_deferred(b"\x1b[B");
        assert_eq!(panel.selected, 0);
        panel.input_deferred(b"\x1b[F");
        assert_eq!(panel.selected, SETTINGS.len() - 1);
        panel.input_deferred(b"\x1b[H");
        assert_eq!(panel.selected, 0);

        // Split ESC + `[B` navigates instead of closing.
        assert_eq!(panel.input_deferred(b"\x1b"), PanelOutcome::Open);
        assert!(panel.escape_pending());
        assert_eq!(panel.input_deferred(b"[B"), PanelOutcome::Open);
        assert!(!panel.escape_pending());
        assert_eq!(panel.selected, 1);

        // Ctrl+J and Shift+Enter do not toggle enum or open editor.
        for seq in [
            &b"\n"[..],
            b"\x1b[10u",
            b"\x1b[106;5u",
            b"\x1b[27;5;106~",
            b"\x1b[13;2u",
            b"\x1b[27;2;13~",
        ] {
            panel.input_deferred(seq);
            assert!(panel.take_saved().is_none(), "{seq:?} must not toggle");
            assert_eq!(panel.mode, Mode::Browse, "{seq:?} must not open edit");
        }

        // Open edit with modifyOtherKeys Enter; bracketed paste + OSC do not
        // submit or leak; Ctrl+J does not submit; BS honors backspace_is_bs.
        panel.input_deferred(b"\x1b[A\x1b[27;1;13~");
        assert_eq!(panel.mode, Mode::Edit);
        panel.input_deferred(b"\x1b[200~85\r\n\x1b[201~");
        assert_eq!(panel.mode, Mode::Edit);
        assert_eq!(panel.edit.value(), "85");
        panel.input_deferred(b"\x1b]11;rgb:1e1e/1e1e/1e1e\x1b\\");
        assert_eq!(panel.edit.value(), "85");
        panel.input_deferred(b"\n");
        assert_eq!(panel.mode, Mode::Edit);

        panel.set_backspace_is_bs(true);
        panel.input_deferred(b"\x08");
        assert_eq!(panel.edit.value(), "8");
        panel.set_backspace_is_bs(false);
        panel.input_deferred(b"\x08");
        assert_eq!(panel.edit.value(), "");

        // Cancel edit with modifyOtherKeys Esc.
        assert_eq!(panel.input_deferred(b"\x1b[27;1;27~"), PanelOutcome::Open);
        assert_eq!(panel.mode, Mode::Browse);

        // Ctrl+D exits in both browse and edit modes.
        assert_eq!(panel.input_deferred(b"\x04"), PanelOutcome::Exit);
        panel.input_deferred(b"\r");
        assert_eq!(panel.mode, Mode::Edit);
        assert_eq!(panel.input_deferred(b"\x1b[27;5;100~"), PanelOutcome::Exit);
        panel.input_deferred(b"\x1b[27u");

        // Lone ESC closes on expire_escape.
        assert_eq!(panel.input_deferred(b"\x1b"), PanelOutcome::Open);
        assert_eq!(panel.expire_escape(), (PanelOutcome::Close, true));
    }

    #[test]
    fn responsive_layout_fits_width_height_and_preserves_tint() {
        let dir = tempfile::tempdir().unwrap();
        let (mut panel, _) = panel_in(&dir);
        let long_input = "1234567890界🇮🇩".repeat(12);

        for (cols, rows) in [
            (120usize, 36usize),
            (80, 24),
            (68, 24),
            (50, 16),
            (32, 12),
            (20, 8),
            (8, 3),
        ] {
            let width = cols - 4;
            let cap = (rows * 6 / 10).max(1);
            panel.set_rows(rows);
            panel.set_max_height(cap);
            for selected in 0..SETTINGS.len() {
                panel.selected = selected;
                for state in 0..13 {
                    panel.mode = match state {
                        1 | 4 | 5 | 6 | 12 => Mode::Edit,
                        7..=10 => Mode::Search,
                        _ => Mode::Browse,
                    };
                    match state {
                        7 => panel.search.clear(),
                        8 | 11 | 12 => panel.search.set("compact"),
                        9 => panel.search.set(long_input.clone()),
                        10 => panel.search.set("zzz-none"),
                        _ => panel.search.clear(),
                    }
                    match state {
                        1 => panel.edit.set(long_input.clone()),
                        4 => panel.edit.clear(),
                        5 => panel.edit.set("85"),
                        6 | 12 => panel.edit.set("abc"),
                        _ => {}
                    }
                    panel.status = match state {
                        2 => Some(Status::Saved("Saved · applies next turn")),
                        3 | 6 => Some(Status::Error(
                            "Scroll lines must be between 1 and 100".to_owned(),
                        )),
                        _ => None,
                    };
                    let lines = panel.lines(width);
                    assert!(
                        !lines.is_empty() && lines.len() <= cap,
                        "{cols}x{rows} sel={selected} state={state}: len={} cap={cap}",
                        lines.len()
                    );
                    for line in &lines {
                        assert!(
                            !line.contains("\x1b[0m"),
                            "full SGR reset leaks background tint: {line:?}"
                        );
                        assert!(!line.contains("\x1b[48;"), "background leak: {line:?}");
                        assert!(!line.contains('\n') && !line.contains('\r'));
                        let plain = strip_sgr(line);
                        assert!(
                            width_of(&plain) <= width,
                            "{cols}x{rows} width={width} sel={selected} state={state}: {plain:?}"
                        );
                    }
                    let layout = panel.layout(width);
                    let matches = panel.filtered_indices();
                    if let Some(active) = panel.active_selection(&matches) {
                        assert!(
                            layout.line_settings.contains(&Some(active)),
                            "{cols}x{rows} sel={selected} state={state}: focused row must stay visible"
                        );
                    } else {
                        assert!(
                            layout.line_settings.iter().all(Option::is_none),
                            "{cols}x{rows} sel={selected} state={state}: empty state has no click target"
                        );
                    }
                }
            }
        }

        // Check breakpoint cues explicitly.
        panel.selected = 0;
        panel.mode = Mode::Browse;
        panel.search.clear();
        panel.status = None;
        panel.set_rows(24);
        panel.set_max_height(14);
        let standard = joined_plain(&panel, 76);
        assert!(standard.contains("1/11"));
        assert!(standard.contains("───"), "80x24 shows hairline divider");
        assert!(standard.contains("● Full request  ○ After initial input"));
        assert!(!standard.contains("  default"));
        // Stepper enum display at 68x24 (width 64) where segmented does not fit aligned.
        let compact_wide = joined_plain(&panel, 64);
        assert!(
            compact_wide.contains("‹ Full request ›"),
            "68x24 should show enum stepper: {compact_wide}"
        );
        let medium = joined_plain(&panel, 46);
        assert!(medium.contains("Auto-compact") && !medium.contains("  default"));
        // Short terminal omits hairline divider first while keeping description and hints.
        panel.set_rows(16);
        panel.set_max_height(9);
        let short = joined_plain(&panel, 76);
        assert!(
            !short.contains("───"),
            "short terminal omits hairline divider"
        );
        assert!(short.contains(SETTINGS[0].description));
        assert!(short.contains("Esc close"));
        // Narrow stacked places label and value on two consecutive lines tagged
        // with the same setting index.
        panel.set_max_height(20);
        let narrow = panel.layout(28);
        let indices: Vec<usize> = narrow
            .line_settings
            .iter()
            .enumerate()
            .filter_map(|(i, s)| (*s == Some(0)).then_some(i))
            .collect();
        assert_eq!(indices.len(), 2, "narrow layout stacks label and value");
        assert_eq!(indices[1], indices[0] + 1);
    }

    #[test]
    fn default_browse_has_no_clamp_wording_and_bad_input_keeps_the_note_slot() {
        let dir = tempfile::tempdir().unwrap();
        let (mut panel, _) = panel_in(&dir);
        panel.set_max_height(24);
        for index in 0..SETTINGS.len() {
            panel.selected = index;
            for width in [76, 116] {
                let plain = joined_plain(&panel, width);
                assert!(
                    !plain.contains("clamped"),
                    "default browse sel={index} width={width} leaked clamping:\n{plain}"
                );
                assert!(
                    !plain.contains("hard cap"),
                    "default browse sel={index} width={width} leaked hard cap:\n{plain}"
                );
            }
        }
        // Out-of-range input offers no preview; Enter reports the error inside the
        // note slot so the panel keeps the same height on 80x24.
        panel.selected = 0;
        panel.set_max_height(14);
        panel.input_deferred(b"\r96");
        assert_eq!(panel.mode, Mode::Edit);
        let typing = joined_plain(&panel, 76);
        assert!(!typing.contains("→"), "no preview for 96:\n{typing}");
        let before_err = panel.lines(76);
        panel.input_deferred(b"\r");
        let after_err = panel.lines(76);
        assert_eq!(panel.mode, Mode::Edit);
        assert_eq!(before_err.len(), after_err.len());
        assert_eq!(
            after_err
                .iter()
                .filter(|line| line.contains(DANGER))
                .count(),
            1
        );
    }

    #[test]
    fn detail_copy_and_previews_fit_standard_80x24_inner_width() {
        const MAX_INNER: usize = 74; // cols=80 -> width=76 -> indent=2 -> inner=74
        let check = |label: &str, text: &str| {
            let cells = width_of(text);
            assert!(
                cells <= MAX_INNER,
                "{label} is {cells} cells (> {MAX_INNER}): {text:?}"
            );
        };
        let default_ctx = SettingContext::default();
        let model_ctx = SettingContext {
            context_window: Some(200_000),
            session_memory: None,
        };
        let default_cfg = Config::default();
        let custom_cfg = Config {
            model_auto_compact_threshold_percent: Some(85),
            model_auto_compact_token_limit_scope: AutoCompactScope::BodyAfterPrefix,
            subagent_model: Some("openai/gpt-4.1-mini".into()),
            ..Config::default()
        };
        for spec in SETTINGS {
            check(&format!("{}.description", spec.key), spec.description);
            check(&format!("{}.input_hint", spec.key), spec.input_hint);
            if let SettingKind::Enum(options) = spec.kind {
                for option in options {
                    check(
                        &format!("{}.{}.description", spec.key, option.value),
                        option.description,
                    );
                }
            }
            for (ctx_name, ctx) in [("128k", default_ctx), ("200k", model_ctx)] {
                check(
                    &format!("{}.note.default.{ctx_name}", spec.key),
                    &default_cfg.setting_detail_note(spec.id, ctx),
                );
                check(
                    &format!("{}.note.custom.{ctx_name}", spec.key),
                    &custom_cfg.setting_detail_note(spec.id, ctx),
                );
                if let Some(preview) = default_cfg.preview_setting_input(spec.id, "", ctx) {
                    check(
                        &format!("{}.preview.empty.{ctx_name}", spec.key),
                        &preview.text,
                    );
                }
            }
        }
        for (id, raw) in [
            (SettingId::AutoCompactThresholdPercent, "auto"),
            (SettingId::AutoCompactThresholdPercent, "85"),
            (SettingId::AutoCompactThresholdPercent, "85%"),
            (SettingId::ScrollLines, "12"),
            (SettingId::PasteCollapseLines, "off"),
            (SettingId::PasteCollapseLines, "30"),
            (SettingId::RequestTimeoutSecs, "120"),
            (SettingId::MaxRetries, "off"),
            (SettingId::MaxRetries, "3"),
        ] {
            for (ctx_name, ctx) in [("128k", default_ctx), ("200k", model_ctx)] {
                let preview = default_cfg.preview_setting_input(id, raw, ctx).unwrap();
                check(
                    &format!("{id:?}.preview({raw:?}).{ctx_name}"),
                    &preview.text,
                );
            }
        }
        check("empty_search_detail", EMPTY_SEARCH_DETAIL);
        check("search_placeholder", &format!("/ █ {SEARCH_PLACEHOLDER}"));
        for mode in [Mode::Browse, Mode::Search, Mode::Edit] {
            for filtered in [false, true] {
                for control in [Control::Text, Control::Switch, Control::Pick] {
                    check(
                        &format!("hints({mode:?},{filtered},{control:?})"),
                        select_hints(mode, filtered, control, usize::MAX),
                    );
                }
            }
        }
    }
    #[test]
    fn subagent_rows_cycle_and_request_the_shared_selector() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = Config::default();
        config.providers.insert(
            "p".into(),
            Provider {
                name: None,
                api: crate::llm::Api::ChatCompletions,
                base_url: "https://example.com/v1".into(),
                api_key: None,
                api_key_env: None,
                models: vec!["a".into(), "b".into()],
                headers: Default::default(),
                settings: Default::default(),
            },
        );
        let path = dir.path().join("config.toml");
        // Persist the provider first so granular `/config` saves reload it.
        config.save(&path).unwrap();
        let mut panel = ConfigPanel::new(config, path.clone(), SettingContext::default());
        panel.set_rows(24);
        panel.set_max_height(14);
        panel.selected = SETTINGS
            .iter()
            .position(|spec| spec.id == SettingId::SubagentModel)
            .unwrap();

        // Enter asks the host for the shared `/models` selector instead of
        // typing a model ID or drawing a second selector inside the panel.
        panel.input_deferred(b"\r");
        assert_eq!(panel.take_pick_request(), Some(SettingId::SubagentModel));
        panel.apply_pick(SettingPatch::SubagentModel(Some("p/a".into())));
        let save = panel.take_saved().unwrap();
        assert!(save.affects_client);
        assert_eq!(save.config.subagent_model.as_deref(), Some("p/a"));

        // Right/Space cycle to the next enabled model; Left steps back.
        panel.input_deferred(b"\x1b[C");
        assert_eq!(
            panel.take_saved().unwrap().config.subagent_model.as_deref(),
            Some("p/b")
        );
        panel.input_deferred(b"\x1b[D");
        assert_eq!(
            panel.take_saved().unwrap().config.subagent_model.as_deref(),
            Some("p/a")
        );
        panel.input_deferred(b" ");
        assert_eq!(
            panel.take_saved().unwrap().config.subagent_model.as_deref(),
            Some("p/b")
        );
        let plain = joined_plain(&panel, 76);
        assert!(plain.contains("Subagent model"), "{plain}");
        assert!(plain.contains("p/b"), "{plain}");

        // Re-applying the stored value is a no-op that saves nothing.
        panel.apply_pick(SettingPatch::SubagentModel(Some("p/b".into())));
        assert!(panel.take_saved().is_none());

        // Applying the inherit row removes the key again.
        panel.apply_pick(SettingPatch::SubagentModel(None));
        assert!(panel.take_saved().unwrap().config.subagent_model.is_none());
        assert_eq!(Config::load(&path).unwrap().unwrap().subagent_model, None);
        assert!(joined_plain(&panel, 76).contains("Inherit current model"));
    }

    #[test]
    fn effort_row_requests_the_selector_only_through_the_shared_picker() {
        let dir = tempfile::tempdir().unwrap();
        let (mut panel, path) = panel_in(&dir);
        panel.selected = SETTINGS
            .iter()
            .position(|spec| spec.id == SettingId::SubagentEffort)
            .unwrap();
        panel.input_deferred(b"\r");
        assert_eq!(panel.take_pick_request(), Some(SettingId::SubagentEffort));
        panel.apply_pick(SettingPatch::SubagentEffort(Some(Effort::High)));
        let save = panel.take_saved().unwrap();
        assert!(save.affects_client);
        assert_eq!(save.config.subagent_effort, Some(Effort::High));
        assert_eq!(
            Config::load(&path).unwrap().unwrap().subagent_effort,
            Some(Effort::High)
        );
    }

    #[test]
    fn clicking_focused_enum_row_toggles_while_unfocused_and_divider_do_not() {
        let dir = tempfile::tempdir().unwrap();
        let (mut panel, _) = panel_in(&dir);
        let width = 76;
        let cap = 14;
        panel.set_rows(24);
        panel.set_max_height(cap);
        panel.set_bounds(0, cap, 0, width);
        let layout = panel.layout(width);
        let enum_idx = SETTINGS
            .iter()
            .position(|spec| spec.id == SettingId::AutoCompactScope)
            .unwrap();
        let enum_row = layout
            .line_settings
            .iter()
            .position(|setting| *setting == Some(enum_idx))
            .unwrap()
            + 1;
        let divider_row = layout
            .lines
            .iter()
            .position(|line| strip_sgr(line).contains("───"))
            .unwrap()
            + 1;
        assert_eq!(panel.selected, 0);

        // First click focuses the enum row without toggling.
        panel.input_deferred(format!("\x1b[<0;10;{enum_row}M").as_bytes());
        assert_eq!(panel.selected, enum_idx);
        assert!(panel.take_saved().is_none());
        assert_eq!(
            panel.config.model_auto_compact_token_limit_scope,
            AutoCompactScope::Total
        );

        // Second click on the already-focused enum row toggles it.
        panel.input_deferred(format!("\x1b[<0;10;{enum_row}M").as_bytes());
        let save = panel.take_saved().unwrap();
        assert_eq!(
            save.config.model_auto_compact_token_limit_scope,
            AutoCompactScope::BodyAfterPrefix
        );

        // Clicking again toggles back to Total.
        panel.input_deferred(format!("\x1b[<0;10;{enum_row}M").as_bytes());
        let save = panel.take_saved().unwrap();
        assert_eq!(
            save.config.model_auto_compact_token_limit_scope,
            AutoCompactScope::Total
        );

        // Clicking the hairline divider is ignored.
        panel.input_deferred(format!("\x1b[<0;10;{divider_row}M").as_bytes());
        assert_eq!(panel.selected, enum_idx);
        assert!(panel.take_saved().is_none());
    }

    #[test]
    fn medium_width_aligns_values_and_keeps_heading_clicks_inert() {
        let dir = tempfile::tempdir().unwrap();
        let (mut panel, _) = panel_in(&dir);
        let width = 46; // 50 - 4
        let cap = (16 * 6) / 10; // 9 rows on a 50x16 terminal
        panel.set_rows(16);
        panel.set_max_height(cap);
        panel.set_bounds(0, cap, 0, width);

        let layout = panel.layout(width);
        let plain_lines: Vec<String> = layout.lines.iter().map(|line| strip_sgr(line)).collect();
        assert_eq!(plain_lines.len(), cap);

        // Both Compaction values share the exact same display start column.
        let value_col = |label: &str, value: &str| {
            let line = plain_lines
                .iter()
                .find(|line| line.contains(label))
                .unwrap_or_else(|| panic!("missing {label:?} in {plain_lines:#?}"));
            let byte_pos = line
                .rfind(value)
                .unwrap_or_else(|| panic!("missing {value:?} in {line:?}"));
            width_of(&line[..byte_pos])
        };
        let c0 = value_col("Compaction threshold", "75%");
        let c1 = value_col("Auto-compact scope", "‹ Full request ›");
        assert_eq!(c0, c1, "rows 0 and 1 misaligned: {plain_lines:#?}");
        // indent (2) + marker (2) + widest label (21) + COMPACT_COLUMN_GAP (2) = 27.
        assert_eq!(c0, 27);

        // Body layout: row 1 header, 2 Compaction, 3 row 0, 4 row 1, 5 Interface,
        // 6 row 2. Clicking the heading and the detail line are both ignored.
        assert!(plain_lines[4].contains("Interface"), "{plain_lines:#?}");
        assert_eq!(layout.line_settings[4], None);
        assert!(plain_lines[5].contains("Scroll lines"), "{plain_lines:#?}");
        panel.input_deferred(b"\x1b[<0;5;5M");
        assert_eq!(panel.selected, 0, "click on section heading is ignored");
        panel.input_deferred(b"\x1b[<0;5;6M");
        assert_eq!(panel.selected, 2);
        panel.input_deferred(b"\x1b[<0;5;7M");
        assert_eq!(panel.selected, 2, "click on the detail line is ignored");

        // Scrolling down to `Scroll lines` brings `Interface` into view above it.
        panel.input_deferred(b"\x1b[B");
        assert_eq!(panel.selected, 3);
        let scrolled = joined_plain(&panel, width);
        assert!(scrolled.contains("Interface") && scrolled.contains("Scroll lines"));
    }

    #[test]
    fn scrollbar_geometry_covers_only_body_with_and_without_search() {
        let dir = tempfile::tempdir().unwrap();
        let (mut panel, path) = panel_in(&dir);
        panel.set_rows(24);
        panel.set_max_height(14);
        let width = 76;

        let sb = panel.scrollbar(width);
        assert_eq!(
            sb,
            PanelScrollbar {
                top: 0,
                total: 16,
                start_row: 1,
                visible: 9,
            }
        );

        panel.input_deferred(b"/");
        let sb_search = panel.scrollbar(width);
        assert_eq!(
            sb_search,
            PanelScrollbar {
                top: 0,
                total: 16,
                start_row: 2,
                visible: 8,
            }
        );

        panel.input_deferred(b"rto");
        let sb_filtered = panel.scrollbar(width);
        assert_eq!(sb_filtered.total, 2);
        assert_eq!(sb_filtered.visible, 2);
        assert_eq!(sb_filtered.top, 0);

        // Provider wizard keeps full-height scrollbar geometry starting at row 0.
        let provider_panel = super::super::ComposerPanel::provider(Config::default(), path);
        let psb = provider_panel.scrollbar(60, 6);
        assert_eq!((psb.start_row, psb.visible), (0, 6));
    }

    #[test]
    fn mouse_wheel_clamps_without_wrapping_and_preserves_status_at_edges() {
        let dir = tempfile::tempdir().unwrap();
        let (mut panel, _) = panel_in(&dir);
        panel.status = Some(Status::Saved("Saved"));

        // Wheel up at top stays at 0 and keeps the Saved banner.
        panel.input_deferred(b"\x1b[<64;5;5M");
        assert_eq!(panel.selected, 0);
        assert_eq!(panel.status, Some(Status::Saved("Saved")));

        // Wheel down moves to 1 and clears status.
        panel.input_deferred(b"\x1b[<65;5;5M");
        assert_eq!(panel.selected, 1);
        assert_eq!(panel.status, None);

        // Jump to bottom, set Saved, wheel down clamps at last and keeps Saved.
        panel.selected = SETTINGS.len() - 1;
        panel.status = Some(Status::Saved("Saved"));
        panel.input_deferred(b"\x1b[<65;5;5M");
        assert_eq!(panel.selected, SETTINGS.len() - 1);
        assert_eq!(panel.status, Some(Status::Saved("Saved")));

        // Filtered list ("compaction" -> indices 0 and 1): wheel clamps at 0 and 1.
        panel.set_query("compaction");
        panel.selected = 0;
        panel.status = Some(Status::Saved("Saved"));
        panel.input_deferred(b"\x1b[<64;5;5M");
        assert_eq!(panel.selected, 0);
        assert_eq!(panel.status, Some(Status::Saved("Saved")));
        panel.input_deferred(b"\x1b[<65;5;5M\x1b[<65;5;5M");
        assert_eq!(panel.selected, 1);
        panel.status = Some(Status::Saved("Saved"));
        panel.input_deferred(b"\x1b[<65;5;5M");
        assert_eq!(panel.selected, 1);
        assert_eq!(panel.status, Some(Status::Saved("Saved")));
    }

    #[test]
    fn page_up_and_page_down_scale_with_viewport_and_stacked_mode() {
        let dir = tempfile::tempdir().unwrap();
        let (mut panel, _) = panel_in(&dir);

        // Tall body viewport (limit 11 -> 6 visible body rows -> step 5, past old cap of 4).
        panel.set_max_height(11);
        panel.set_bounds(0, 11, 0, 76);
        assert_eq!(panel.page_step(), 5);
        panel.input_deferred(b"\x1b[6~");
        assert_eq!(panel.selected, 5);
        panel.input_deferred(b"\x1b[6~");
        assert_eq!(panel.selected, SETTINGS.len() - 1);
        panel.input_deferred(b"\x1b[5~");
        assert_eq!(panel.selected, SETTINGS.len() - 1 - 5);
        panel.input_deferred(b"\x1b[5~");
        assert_eq!(panel.selected, 0);

        // Narrow stacked mode (rows_per_setting == 2) scales down accordingly.
        panel.set_max_height(14);
        panel.set_bounds(0, 14, 0, 28);
        assert_eq!(panel.layout(28).rows_per_setting, 2);
        assert_eq!(panel.page_step(), 3);
        panel.input_deferred(b"\x1b[6~");
        assert_eq!(panel.selected, 3);

        // Tiny viewport clamps step to at least 1.
        panel.set_max_height(1);
        panel.set_bounds(0, 1, 0, 76);
        assert_eq!(panel.page_step(), 1);

        // Filtered list clamps to 0..filtered_len - 1 without wrapping.
        panel.set_max_height(14);
        panel.set_bounds(0, 14, 0, 76);
        panel.set_query("network");
        assert_eq!(panel.selected, 5);
        panel.input_deferred(b"\x1b[6~");
        assert_eq!(panel.selected, 6);
        panel.input_deferred(b"\x1b[6~");
        assert_eq!(panel.selected, 6);
        panel.input_deferred(b"\x1b[5~");
        assert_eq!(panel.selected, 5);
        panel.input_deferred(b"\x1b[5~");
        assert_eq!(panel.selected, 5);
    }

    #[test]
    fn search_auto_activates_on_typing_and_preserves_space_toggle() {
        let dir = tempfile::tempdir().unwrap();
        let (mut panel, _) = panel_in(&dir);

        // Space on a numeric row does not open search.
        panel.input_deferred(b" ");
        assert_eq!(panel.mode, Mode::Browse);
        assert!(panel.search.is_empty());

        // Space on an enum row toggles it without opening search.
        panel.selected = 1;
        panel.input_deferred(b" ");
        assert_eq!(panel.mode, Mode::Browse);
        assert!(panel.search.is_empty());
        assert_eq!(
            panel.config.model_auto_compact_token_limit_scope,
            AutoCompactScope::BodyAfterPrefix
        );

        // Backspace / Ctrl+W when unfiltered in Browse are no-ops.
        panel.input_deferred(b"\x7f\x17");
        assert_eq!(panel.mode, Mode::Browse);

        // Typing h/j/k/l auto-activates Search instead of navigating or stepping.
        for ch in ['h', 'j', 'k', 'l'] {
            panel.mode = Mode::Browse;
            panel.search.clear();
            panel.selected = 1;
            let scope_before = panel.config.model_auto_compact_token_limit_scope;
            panel.input_deferred(ch.to_string().as_bytes());
            assert_eq!(panel.mode, Mode::Search, "{ch} must open search");
            assert_eq!(panel.search.value(), ch.to_string());
            assert_eq!(
                panel.config.model_auto_compact_token_limit_scope, scope_before,
                "{ch} must not toggle enum"
            );
        }

        // Typing "rto" from Browse enters Search immediately, clears status, and filters.
        panel.mode = Mode::Browse;
        panel.search.clear();
        panel.selected = 0;
        panel.status = Some(Status::Saved("Saved"));
        panel.input_deferred(b"rto");
        assert_eq!(panel.mode, Mode::Search);
        assert_eq!(panel.search.value(), "rto");
        assert_eq!(panel.status, None);
        assert_eq!(panel.selected, 5);
        assert!(joined_plain(&panel, 76).contains("/ rto█"));

        // Backspace on active filter in Browse re-enters Search and deletes last char.
        panel.input_deferred(b"\r");
        assert_eq!(panel.mode, Mode::Browse);
        panel.input_deferred(b"\x7f");
        assert_eq!(panel.mode, Mode::Search);
        assert_eq!(panel.search.value(), "rt");

        // Ctrl+W on active filter in Browse re-enters Search and deletes word.
        panel.input_deferred(b"o\r\x17");
        assert_eq!(panel.mode, Mode::Search);
        assert!(panel.search.is_empty());
        assert!(joined_plain(&panel, 76).contains("/ █ Filter settings…"));
        // Enter on empty Search returns to Browse and hides the search bar.
        panel.input_deferred(b"\r");
        assert_eq!(panel.mode, Mode::Browse);
        assert_eq!(panel.layout(76).search_row, None);

        // Space inside Search inserts a space for multi-word queries.
        panel.input_deferred(b"max retries");
        assert_eq!(panel.search.value(), "max retries");
        assert_eq!(panel.filtered_indices(), vec![6]);

        // `/` and Ctrl+F (raw, modifyOtherKeys, Kitty) enter Search without inserting `/`.
        for trigger in [&b"/"[..], b"\x06", b"\x1b[27;5;102~", b"\x1b[102;5u"] {
            panel.mode = Mode::Browse;
            panel.search.clear();
            panel.input_deferred(trigger);
            assert_eq!(panel.mode, Mode::Search, "{trigger:?}");
            assert!(panel.search.is_empty(), "{trigger:?}");
        }
        // Inside Search, `/` inserts a literal `/`.
        panel.input_deferred(b"/");
        assert_eq!(panel.search.value(), "/");
    }

    #[test]
    fn search_selection_stability_lifecycle_clicks_and_empty_state() {
        let dir = tempfile::tempdir().unwrap();
        let (mut panel, _) = panel_in(&dir);
        panel.set_rows(24);
        panel.set_max_height(14);
        panel.set_bounds(0, 14, 0, 76);

        // Selection stays on AutoCompactScope (1) while still matching "compaction".
        panel.selected = 1;
        panel.input_deferred(b"/compaction");
        assert_eq!(panel.mode, Mode::Search);
        assert_eq!(panel.selected, 1);
        assert_eq!(panel.filtered_indices(), vec![0, 1]);

        let plain = joined_plain(&panel, 76);
        assert!(plain.contains("2/2 of 11"), "{plain}");
        assert!(plain.contains("Compaction"));
        assert!(!plain.contains("Interface"));
        assert!(!plain.contains("Requests"));
        // Narrow header drops ` of 11`.
        assert!(joined_plain(&panel, 28).contains("2/2"));
        assert!(!joined_plain(&panel, 28).contains("of 11"));

        // Up/Down/Wheel navigate live while staying in Search.
        panel.input_deferred(b"\x1b[B");
        assert_eq!(panel.mode, Mode::Search);
        assert_eq!(panel.selected, 0);
        panel.input_deferred(b"\x1b[<65;5;5M");
        assert_eq!(panel.mode, Mode::Search);
        assert_eq!(panel.selected, 1);

        // Enter returns to Browse keeping filter; Enter toggles/edits keeping filter.
        panel.input_deferred(b"\r");
        assert_eq!(panel.mode, Mode::Browse);
        assert_eq!(panel.search.value(), "compaction");
        panel.input_deferred(b"\x1b[A\r85\r");
        assert_eq!(panel.mode, Mode::Browse);
        assert_eq!(panel.search.value(), "compaction");
        assert_eq!(panel.config.model_auto_compact_threshold_percent, Some(85));

        // Clicking the search bar in Browse focuses Search.
        let layout = panel.layout(76);
        let search_click_row = layout.search_row.unwrap() + 1;
        panel.input_deferred(format!("\x1b[<0;5;{search_click_row}M").as_bytes());
        assert_eq!(panel.mode, Mode::Search);

        // Clicking a filtered enum row focuses it, and clicking again toggles it.
        let layout = panel.layout(76);
        let enum_row = layout
            .line_settings
            .iter()
            .position(|setting| *setting == Some(1))
            .unwrap()
            + 1;
        panel.input_deferred(format!("\x1b[<0;5;{enum_row}M").as_bytes());
        assert_eq!(panel.selected, 1);
        assert_eq!(
            panel.config.model_auto_compact_token_limit_scope,
            AutoCompactScope::Total
        );
        panel.input_deferred(format!("\x1b[<0;5;{enum_row}M").as_bytes());
        assert_eq!(
            panel.config.model_auto_compact_token_limit_scope,
            AutoCompactScope::BodyAfterPrefix
        );

        // Clicking the search bar while editing is ignored.
        panel.input_deferred(b"\x1b[A\r");
        assert_eq!(panel.mode, Mode::Edit);
        let search_click_row = panel.layout(76).search_row.unwrap() + 1;
        panel.input_deferred(format!("\x1b[<0;5;{search_click_row}M").as_bytes());
        assert_eq!(panel.mode, Mode::Edit);
        panel.input_deferred(b"\x1b");
        panel.expire_escape();
        assert_eq!(panel.mode, Mode::Browse);

        // Narrowing out the selected item falls back to first match; clearing preserves it.
        panel.input_deferred(b"\x06\x03rto");
        assert_eq!(panel.selected, 5);
        panel.input_deferred(b"\r");
        // 1st Esc clears filter, keeping Request timeout (5) selected.
        panel.input_deferred(b"\x1b");
        assert_eq!(panel.expire_escape(), (PanelOutcome::Open, true));
        assert!(panel.search.is_empty());
        assert_eq!(panel.selected, 5);
        // 2nd Esc closes panel.
        panel.input_deferred(b"\x1b");
        assert_eq!(panel.expire_escape(), (PanelOutcome::Close, true));

        // Esc from Search clears query and returns to Browse.
        panel.input_deferred(b"rto\x1b");
        assert_eq!(panel.expire_escape(), (PanelOutcome::Open, true));
        assert_eq!(panel.mode, Mode::Browse);
        assert!(panel.search.is_empty());

        // Ctrl+C in Search clears query first (staying in Search), then returns to Browse.
        panel.input_deferred(b"rto\x03");
        assert_eq!(panel.mode, Mode::Search);
        assert!(panel.search.is_empty());
        panel.input_deferred(b"\x03");
        assert_eq!(panel.mode, Mode::Browse);

        // Ctrl+D exits from Search.
        panel.input_deferred(b"rto");
        assert_eq!(panel.input_deferred(b"\x04"), PanelOutcome::Exit);

        // Empty search state shows clean message and muted detail, no stale description.
        panel.search.set("nomatch");
        let raw_lines = panel.lines(76);
        let raw = raw_lines.join("\n");
        let plain = strip_sgr(&raw);
        assert!(plain.contains("0/11"), "{plain}");
        assert!(plain.contains("No settings match \"nomatch\""), "{plain}");
        assert!(plain.contains(EMPTY_SEARCH_DETAIL), "{plain}");
        for spec in SETTINGS {
            assert!(
                !plain.contains(spec.description),
                "stale desc: {}",
                spec.key
            );
        }
        let detail_line = raw_lines
            .iter()
            .find(|line| strip_sgr(line).contains(EMPTY_SEARCH_DETAIL))
            .unwrap();
        assert!(detail_line.contains(MUTED));
        assert!(!raw.contains("\x1b[0m") && !raw.contains("\x1b[48;"));
        // Actions on 0 matches are no-ops.
        let _ = panel.take_saved();
        panel.mode = Mode::Browse;
        panel.input_deferred(b"\r \x1b[C\x1b[D\x1b[A\x1b[B");
        assert_eq!(panel.mode, Mode::Browse);
        assert!(panel.take_saved().is_none());

        // Chrome degradation keeps the search bar for limit >= 3, dropping divider/note/desc first.
        panel.mode = Mode::Search;
        for limit in 3..=12 {
            panel.set_max_height(limit);
            let layout = panel.layout(76);
            assert!(
                layout.search_row.is_some(),
                "limit={limit} must keep search row"
            );
            assert!(layout.lines.len() <= limit);
        }
        panel.set_max_height(8);
        let short = joined_plain(&panel, 76);
        assert!(!short.contains("───"));
        assert!(short.contains("/ nomatch█"));
    }

    #[test]
    fn memory_settings_save_globally_or_override_session_only() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let cfg = Config::default();
        let mut panel = ConfigPanel::new(cfg, path.clone(), SettingContext::default());

        // Toggle Memory (global) -> Off: writes memory_enabled = false to config.toml.
        let global_idx = SETTINGS
            .iter()
            .position(|spec| spec.id == SettingId::MemoryEnabled)
            .unwrap();
        panel.selected = global_idx;
        panel.input_deferred(b" ");
        let save = panel.take_saved().expect("global save");
        assert!(!save.config.memory_enabled);
        assert!(save.session_memory.is_none());
        assert!(!Config::load(&path).unwrap().unwrap().memory_enabled);
        let before_session = std::fs::read_to_string(&path).unwrap();

        // Toggle Memory (this session) -> On: updates PanelSave.session_memory without touching config.toml.
        let session_idx = SETTINGS
            .iter()
            .position(|spec| spec.id == SettingId::SessionMemory)
            .unwrap();
        panel.selected = session_idx;
        panel.input_deferred(b" ");
        let session_save = panel.take_saved().expect("session save");
        assert_eq!(session_save.session_memory, Some(Some(true)));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), before_session);
        let rendered = joined_plain(&panel, 80);
        assert!(rendered.contains("Updated for this session"), "{rendered}");
        assert!(
            rendered.contains("Overrides global for this session"),
            "{rendered}"
        );

        // Step once more -> Off, then back to Global (None).
        panel.input_deferred(b" ");
        assert_eq!(
            panel.take_saved().unwrap().session_memory,
            Some(Some(false))
        );
        panel.input_deferred(b" ");
        assert_eq!(panel.take_saved().unwrap().session_memory, Some(None));
        let rendered = joined_plain(&panel, 80);
        assert!(
            rendered.contains("Effective: Off (from global)"),
            "{rendered}"
        );
    }
}
