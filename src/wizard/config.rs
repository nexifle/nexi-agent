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
use super::{DANGER, PanelOutcome, PanelSave, RESET, TITLE, muted, provider, styled};
use crate::chat::clean;
use crate::config::{
    Config, EnumOption, SETTINGS, SettingContext, SettingKind, SettingPatch, SettingSection,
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
    scroll: usize,
    total_height: usize,
}

struct DetailLines {
    primary: String,
    secondary: Option<String>,
    secondary_is_error: bool,
    secondary_clamped: bool,
    reserve_secondary: bool,
}

#[derive(Clone, Copy)]
struct Chrome {
    header: bool,
    top_gap: bool,
    section_gaps: bool,
    bottom_gap: bool,
    divider: bool,
    desc: bool,
    note: bool,
    status: bool,
    hints: bool,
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
    parser: KeyParser,
    config: Config,
    path: PathBuf,
    context: SettingContext,
    selected: usize,
    editing: bool,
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
            .field("editing", &self.editing)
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
            editing: false,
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

    pub(crate) fn content_height_at(&self, width: usize) -> usize {
        self.layout(width).total_height
    }

    pub(crate) fn window_start(&self, width: usize) -> usize {
        self.layout(width).scroll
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

    pub(crate) fn input_deferred(&mut self, bytes: &[u8]) -> PanelOutcome {
        let keys = self.parser.push(bytes);
        self.handle_keys(&keys)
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
        self.viewport_height.saturating_sub(2).clamp(1, 4)
    }

    fn handle_keys(&mut self, keys: &[Key]) -> PanelOutcome {
        for &key in keys {
            let outcome = if self.editing {
                self.handle_edit_key(key)
            } else {
                self.handle_browse_key(key)
            };
            if outcome != PanelOutcome::Open {
                return outcome;
            }
        }
        PanelOutcome::Open
    }

    fn handle_browse_key(&mut self, key: Key) -> PanelOutcome {
        let count = SETTINGS.len();
        if count == 0 {
            return match key {
                Key::CtrlD => PanelOutcome::Exit,
                Key::Esc | Key::CtrlC => PanelOutcome::Close,
                _ => PanelOutcome::Open,
            };
        }
        match key {
            Key::CtrlD => return PanelOutcome::Exit,
            Key::Esc | Key::CtrlC => return PanelOutcome::Close,
            Key::Up | Key::MouseWheelUp | Key::Char('k') => {
                self.selected = if self.selected == 0 {
                    count - 1
                } else {
                    self.selected - 1
                };
                self.status = None;
            }
            Key::Down | Key::MouseWheelDown | Key::Char('j') => {
                self.selected = (self.selected + 1) % count;
                self.status = None;
            }
            Key::Home => {
                self.selected = 0;
                self.status = None;
            }
            Key::End => {
                self.selected = count - 1;
                self.status = None;
            }
            Key::PageUp => {
                self.selected = self.selected.saturating_sub(self.page_step());
                self.status = None;
            }
            Key::PageDown => {
                self.selected = (self.selected + self.page_step()).min(count - 1);
                self.status = None;
            }
            Key::Enter => {
                let spec = &SETTINGS[self.selected];
                if let Some(patch) = spec.id.cycle_value(&self.config) {
                    self.save_patch(patch);
                } else {
                    self.edit.set(self.config.format_setting_input(spec.id));
                    self.editing = true;
                    self.status = None;
                }
            }
            Key::Space | Key::Right | Key::Char('l') => {
                let spec = &SETTINGS[self.selected];
                if let Some(patch) = spec.id.step_value(&self.config, 1) {
                    self.save_patch(patch);
                }
            }
            Key::Left | Key::Char('h') => {
                let spec = &SETTINGS[self.selected];
                if let Some(patch) = spec.id.step_value(&self.config, -1) {
                    self.save_patch(patch);
                }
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
                        if self.config.setting_matches(patch) {
                            self.editing = false;
                            self.edit.clear();
                            self.status = None;
                        } else if self.save_patch(patch) {
                            self.editing = false;
                            self.edit.clear();
                        }
                    }
                    Err(error) => {
                        self.status = Some(Status::Error(error));
                    }
                }
            }
            Key::Esc => {
                self.editing = false;
                self.edit.clear();
                self.status = None;
            }
            Key::CtrlC => {
                if self.edit.is_empty() {
                    self.editing = false;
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
        let layout = self.layout(self.last_width);
        if let Some(Some(index)) = layout.line_settings.get(local - 1) {
            if *index == self.selected && !self.editing {
                let spec = &SETTINGS[*index];
                if let Some(patch) = spec.id.step_value(&self.config, 1) {
                    self.save_patch(patch);
                    return;
                }
            }
            self.selected = *index;
            self.status = None;
        }
    }

    fn save_patch(&mut self, patch: SettingPatch) -> bool {
        match Config::save_setting(&self.path, patch) {
            Ok(updated) => {
                let affects_client = patch.affects_client();
                self.config = updated.clone();
                let prev_affects = self.saved.as_ref().is_some_and(|s| s.affects_client);
                self.saved = Some(PanelSave {
                    config: updated,
                    affects_client: prev_affects || affects_client,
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
        let sections = section_count();
        let section_gap_count = sections.saturating_sub(1);
        let stacked = narrow && limit >= 4 + usize::from(has_status);
        let rows_per_setting = 1 + usize::from(stacked);
        let compact_body_len = sections + SETTINGS.len() * rows_per_setting;

        let status_in_note = self.editing && matches!(self.status, Some(Status::Error(_)));
        let detail = self.detail_lines(inner);
        let chrome = choose_chrome(
            limit,
            has_status,
            status_in_note,
            rows_per_setting,
            compact_body_len,
            section_gap_count,
            detail.reserve_secondary || detail.secondary.is_some(),
        );

        let body = self.build_body(width, indent, inner, stacked, chrome.section_gaps);
        let body_budget = limit.saturating_sub(chrome.non_body_rows()).max(1);
        let scroll = compute_scroll(self.scroll, &body, self.selected, body_budget);
        let visible_body = body.len().min(body_budget);

        let mut lines = Vec::with_capacity(limit.min(chrome.non_body_rows() + visible_body));
        let mut line_settings = Vec::with_capacity(lines.capacity());
        let mut push = |text: String, setting: Option<usize>| {
            lines.push(text);
            line_settings.push(setting);
        };

        if chrome.header {
            push(self.render_header(width, indent, inner), None);
        }
        if chrome.top_gap {
            push(String::new(), None);
        }
        let mut slice_end = scroll + visible_body;
        // Avoid leaving a section heading dangling alone on the last visible
        // row when further items sit scrolled off below it.
        if body.len() > body_budget
            && visible_body > 0
            && slice_end < body.len()
            && body[slice_end - 1].setting.is_none()
            && !body[slice_end - 1].text.is_empty()
        {
            slice_end -= 1;
        }
        for line in &body[scroll..slice_end] {
            push(line.text.clone(), line.setting);
        }
        for _ in slice_end..scroll + visible_body {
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
            push(fit(&format!("{indent}{}", detail.primary), width), None);
        }
        if chrome.note {
            let line = match &detail.secondary {
                Some(text) if detail.secondary_is_error => {
                    styled(&format!("{indent}{text}"), width, DANGER)
                }
                Some(text) => {
                    let style = if detail.secondary_clamped {
                        ACCENT
                    } else {
                        MUTED
                    };
                    styled(&format!("{indent}{text}"), width, style)
                }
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
            let hints = select_hints(self.editing, self.is_selected_enum(), inner);
            push(muted(&format!("{indent}{hints}"), width), None);
        }

        let total_height = if body.len() > body_budget {
            chrome.non_body_rows() + body.len()
        } else {
            lines.len()
        };

        RenderedLayout {
            lines,
            line_settings,
            scroll,
            total_height,
        }
    }

    fn is_selected_enum(&self) -> bool {
        SETTINGS
            .get(self.selected)
            .is_some_and(|spec| matches!(spec.kind, SettingKind::Enum(_)))
    }

    fn detail_lines(&self, inner: usize) -> DetailLines {
        let Some(spec) = SETTINGS.get(self.selected) else {
            return DetailLines {
                primary: String::new(),
                secondary: None,
                secondary_is_error: false,
                secondary_clamped: false,
                reserve_secondary: false,
            };
        };
        if self.editing {
            if let Some(Status::Error(message)) = &self.status {
                return DetailLines {
                    primary: spec.input_hint.to_owned(),
                    secondary: Some(clean(message).replace('\n', " ")),
                    secondary_is_error: true,
                    secondary_clamped: false,
                    reserve_secondary: true,
                };
            }
            let preview =
                self.config
                    .preview_setting_input(spec.id, self.edit.value(), self.context);
            return DetailLines {
                primary: spec.input_hint.to_owned(),
                secondary_clamped: preview.as_ref().is_some_and(|p| p.clamped),
                secondary: preview.map(|p| p.text),
                secondary_is_error: false,
                reserve_secondary: true,
            };
        }
        let primary = match spec.kind {
            SettingKind::Enum(_) => self
                .config
                .selected_enum_description(spec.id)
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
            secondary: Some(self.config.setting_detail_note(spec.id, self.context)),
            secondary_is_error: false,
            secondary_clamped: false,
            reserve_secondary: true,
        }
    }

    fn render_header(&self, width: usize, indent: &str, inner: usize) -> String {
        let title = "Config";
        let count = SETTINGS.len();
        let counter = format!("{}/{}", (self.selected + 1).min(count), count);
        if width >= 16 && count > 0 && title.len() + 2 + counter.len() <= inner {
            let gap = inner - title.len() - counter.len();
            format!(
                "{indent}{TITLE}{title}{RESET}{}{MUTED}{counter}{RESET}",
                " ".repeat(gap)
            )
        } else {
            styled(&format!("{indent}{title}"), width, TITLE)
        }
    }

    fn build_body(
        &self,
        width: usize,
        indent: &str,
        inner: usize,
        stacked: bool,
        section_gaps: bool,
    ) -> Vec<BodyLine> {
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
        for (index, spec) in SETTINGS.iter().enumerate() {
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
            let focused = index == self.selected;
            let editing_here = focused && self.editing;
            let marker = if focused { "› " } else { "  " };
            let head = format!("{marker}{}", spec.label);
            let value = self.config.format_setting_for(spec.id, self.context);
            let is_default = self.config.setting_is_default(spec.id);
            let enum_state = match spec.kind {
                SettingKind::Enum(options) => self
                    .config
                    .selected_enum_index(spec.id)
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

fn section_count() -> usize {
    let mut prev: Option<SettingSection> = None;
    let mut count = 0;
    for spec in SETTINGS {
        if prev != Some(spec.section) {
            count += 1;
            prev = Some(spec.section);
        }
    }
    count
}

fn choose_chrome(
    limit: usize,
    has_status: bool,
    status_in_note: bool,
    rows_per_setting: usize,
    compact_body_len: usize,
    section_gap_count: usize,
    has_note: bool,
) -> Chrome {
    let mut chrome = Chrome {
        header: false,
        top_gap: false,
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
    if limit == 3 {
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

fn select_hints(editing: bool, is_enum: bool, width: usize) -> &'static str {
    let options: &[&str] = if editing {
        &[
            "Enter save    Empty resets    Esc cancel",
            "Enter save  Empty resets  Esc cancel",
            "Enter save  Esc cancel",
            "Enter  Esc",
            "Esc",
        ]
    } else if is_enum {
        &[
            "↑↓ move    ←→ / Space / Enter switch    Esc close",
            "↑↓ move  ←→/Space/Enter switch  Esc close",
            "↑↓  ←→/Space  Esc",
            "←→  Esc",
            "Esc",
        ]
    } else {
        &[
            "↑↓ move    Enter edit    Esc close",
            "↑↓ move  Enter edit  Esc close",
            "↑↓  Enter edit  Esc",
            "Enter Esc",
            "Esc",
        ]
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
    use crate::config::{AutoCompactScope, SettingId};
    use std::num::NonZeroU64;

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
        assert!(plain.contains("1/7"));
        for section in ["Compaction", "Interface", "Requests"] {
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

        // Secondary note line is muted and omits confusing 95% wording when default.
        let note_line = &layout.lines[divider_idx + 2];
        assert!(note_line.contains(MUTED));
        assert!(strip_sgr(note_line).contains("96,000 tokens = 75% of 128k default"));
        assert!(!strip_sgr(note_line).contains("95%"));
        assert!(!strip_sgr(note_line).contains("hard cap"));
    }

    #[test]
    fn all_seven_settings_edit_toggle_reset_and_persist_cleanly() {
        let dir = tempfile::tempdir().unwrap();
        let (mut panel, path) = panel_in(&dir);
        assert!(!path.exists(), "starts without config.toml (local mode)");

        // 0: Enter -> Enter on unchanged default stays default without creating config.toml.
        assert_eq!(panel.input_deferred(b"\r"), PanelOutcome::Open);
        assert!(panel.editing && panel.edit.is_empty());
        assert!(
            joined_plain(&panel, 76).contains("█ e.g. 60000 or 64k"),
            "empty edit shows ghost placeholder"
        );
        assert_eq!(panel.input_deferred(b"\r"), PanelOutcome::Open);
        assert!(!panel.editing);
        assert!(panel.take_saved().is_none());
        assert!(
            !path.exists(),
            "unchanged default must not create config.toml"
        );

        // Auto-compact token limit -> 64k (65,536) then empty -> auto.
        assert_eq!(panel.input_deferred(b"\r64k"), PanelOutcome::Open);
        assert!(joined_plain(&panel, 76).contains("→ 65,536 tokens (51% of 128k default)"));
        assert_eq!(panel.input_deferred(b"\r"), PanelOutcome::Open);
        assert!(!panel.editing);
        assert!(path.exists());
        let save = panel.take_saved().unwrap();
        assert!(save.affects_client);
        assert_eq!(
            save.config.model_auto_compact_token_limit,
            NonZeroU64::new(65_536)
        );
        assert!(joined_plain(&panel, 76).contains("Saved · applies next turn"));
        // Customized value pre-fills on Enter.
        panel.input_deferred(b"\r");
        assert_eq!(panel.edit.value(), "65536");
        assert_eq!(panel.input_deferred(b"\x03\r"), PanelOutcome::Open);
        let save = panel.take_saved().unwrap();
        assert!(save.affects_client);
        assert_eq!(save.config.model_auto_compact_token_limit, None);

        // 1: Auto-compact scope -> toggle via Space, Enter, Right/Left, and l/h.
        panel.input_deferred(b"j ");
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
        panel.input_deferred(b"l");
        assert_eq!(
            panel
                .take_saved()
                .unwrap()
                .config
                .model_auto_compact_token_limit_scope,
            AutoCompactScope::BodyAfterPrefix
        );
        panel.input_deferred(b"h");
        assert_eq!(
            panel
                .take_saved()
                .unwrap()
                .config
                .model_auto_compact_token_limit_scope,
            AutoCompactScope::Total
        );

        // 2: Post-turn compact threshold -> default starts empty; type 80% directly, then reset.
        panel.input_deferred(b"j\r80%\r");
        let save = panel.take_saved().unwrap();
        assert!(save.affects_client);
        assert_eq!(save.config.model_post_turn_compact_threshold_percent, 80);
        panel.input_deferred(b"\r\x03\r");
        assert_eq!(
            panel
                .take_saved()
                .unwrap()
                .config
                .model_post_turn_compact_threshold_percent,
            0
        );

        // 3: Scroll lines -> 12 (UI-only: affects_client == false), then reset -> 3.
        panel.input_deferred(b"j\r12\r");
        let save = panel.take_saved().unwrap();
        assert!(!save.affects_client);
        assert_eq!(save.config.scroll_lines, 12);
        let text = joined_plain(&panel, 76);
        assert!(text.contains("Saved") && !text.contains("applies next turn"));
        panel.input_deferred(b"\r\x03\r");
        let save = panel.take_saved().unwrap();
        assert!(!save.affects_client);
        assert_eq!(save.config.scroll_lines, 3);

        // 4: Paste collapse lines -> 0 (off, UI-only), then reset -> 30.
        panel.input_deferred(b"j\r0\r");
        let save = panel.take_saved().unwrap();
        assert!(!save.affects_client);
        assert_eq!(save.config.paste_collapse_lines, 0);
        assert!(joined_plain(&panel, 76).contains("off"));
        panel.input_deferred(b"\r\x03\r");
        assert_eq!(panel.take_saved().unwrap().config.paste_collapse_lines, 30);

        // 5: Request timeout -> 45s (client-affecting), then reset -> 120.
        panel.input_deferred(b"j\r45s\r");
        let save = panel.take_saved().unwrap();
        assert!(save.affects_client);
        assert_eq!(save.config.request_timeout_secs, 45);
        panel.input_deferred(b"\r\x03\r");
        assert_eq!(panel.take_saved().unwrap().config.request_timeout_secs, 120);

        // 6: Max retries -> 0 (off, client-affecting), then reset -> 3.
        panel.input_deferred(b"j\r0\r");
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

        // Navigating clears the status message.
        panel.input_deferred(b"k");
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
            (SettingId::AutoCompactTokenLimit, "0"),
            (SettingId::AutoCompactTokenLimit, "9223372036854775808"),
            (SettingId::PostTurnCompactThresholdPercent, "101"),
            (SettingId::ScrollLines, "0"),
            (SettingId::ScrollLines, "101"),
            (SettingId::PasteCollapseLines, "-1"),
            (SettingId::RequestTimeoutSecs, "0"),
            (SettingId::MaxRetries, "99999999999999"),
        ];
        for (id, bad) in invalid_cases {
            panel.selected = SETTINGS.iter().position(|spec| spec.id == id).unwrap();
            panel.editing = false;
            panel.status = None;
            panel.input_deferred(b"\r");
            if !panel.edit.is_empty() {
                panel.input_deferred(b"\x03");
            }
            panel.input_deferred(format!("{bad}\r").as_bytes());
            assert!(panel.editing, "{id:?} with {bad:?} must stay in edit mode");
            assert_eq!(panel.edit.value(), bad);
            assert!(panel.take_saved().is_none());
            let raw = panel.lines(76).join("\n");
            assert!(raw.contains(DANGER), "error must be red for {id:?}: {raw}");
            assert!(!path.exists(), "invalid value must not create config.toml");
            // First Ctrl+C clears the invalid text; second cancels edit.
            panel.input_deferred(b"\x03");
            assert!(panel.editing && panel.edit.is_empty());
            panel.input_deferred(b"\x03");
            assert!(!panel.editing);
        }

        // Pre-existing invalid TOML triggers save error and stays in edit mode.
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "not valid = [toml").unwrap();
        panel.selected = SETTINGS
            .iter()
            .position(|spec| spec.id == SettingId::ScrollLines)
            .unwrap();
        panel.input_deferred(b"\r5\r");
        assert!(panel.editing);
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
        panel.input_deferred(b"j jj\r9\r");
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
        panel.input_deferred(b"k");
        assert_eq!(panel.selected, SETTINGS.len() - 1);
        panel.input_deferred(b"j");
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
            assert!(!panel.editing, "{seq:?} must not open edit");
        }

        // Open edit with modifyOtherKeys Enter; bracketed paste + OSC do not
        // submit or leak; Ctrl+J does not submit; BS honors backspace_is_bs.
        panel.input_deferred(b"k\x1b[27;1;13~");
        assert!(panel.editing);
        panel.input_deferred(b"\x1b[200~64k\r\n\x1b[201~");
        assert!(panel.editing);
        assert_eq!(panel.edit.value(), "64k");
        panel.input_deferred(b"\x1b]11;rgb:1e1e/1e1e/1e1e\x1b\\");
        assert_eq!(panel.edit.value(), "64k");
        panel.input_deferred(b"\n");
        assert!(panel.editing);

        panel.set_backspace_is_bs(true);
        panel.input_deferred(b"\x08");
        assert_eq!(panel.edit.value(), "64");
        panel.set_backspace_is_bs(false);
        panel.input_deferred(b"\x08");
        assert_eq!(panel.edit.value(), "");

        // Cancel edit with modifyOtherKeys Esc.
        assert_eq!(panel.input_deferred(b"\x1b[27;1;27~"), PanelOutcome::Open);
        assert!(!panel.editing);

        // Ctrl+D exits in both browse and edit modes.
        assert_eq!(panel.input_deferred(b"\x04"), PanelOutcome::Exit);
        panel.input_deferred(b"\r");
        assert!(panel.editing);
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
                for state in 0..7 {
                    panel.editing = matches!(state, 1 | 4 | 5 | 6);
                    match state {
                        1 => panel.edit.set(long_input.clone()),
                        4 => panel.edit.clear(),
                        5 => panel.edit.set("200k"),
                        6 => panel.edit.set("abc"),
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
                    assert!(
                        layout.line_settings.contains(&Some(selected)),
                        "{cols}x{rows} sel={selected} state={state}: focused row must stay visible"
                    );
                }
            }
        }

        // Check breakpoint cues explicitly.
        panel.selected = 0;
        panel.editing = false;
        panel.status = None;
        panel.set_rows(24);
        panel.set_max_height(14);
        let standard = joined_plain(&panel, 76);
        assert!(standard.contains("1/7"));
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
    fn default_browse_omits_95_percent_and_clamped_value_warns_only_when_exceeded() {
        let dir = tempfile::tempdir().unwrap();
        let (mut panel, _) = panel_in(&dir);
        panel.set_max_height(24);
        for index in 0..SETTINGS.len() {
            panel.selected = index;
            for width in [76, 116] {
                let plain = joined_plain(&panel, width);
                assert!(
                    !plain.contains("95%"),
                    "default browse sel={index} width={width} leaked 95%:\n{plain}"
                );
                assert!(
                    !plain.contains("hard cap"),
                    "default browse sel={index} width={width} leaked hard cap:\n{plain}"
                );
            }
        }
        // Typing above the ceiling renders the clamped preview in ACCENT.
        panel.selected = 0;
        panel.input_deferred(b"\r200k");
        let lines = panel.lines(116);
        let preview = lines
            .iter()
            .find(|line| strip_sgr(line).contains("clamped to 121,600"))
            .expect("expected clamped preview");
        assert!(preview.contains(ACCENT));
        assert!(strip_sgr(preview).contains("max 95% to avoid overflow"));
        // Saving above the ceiling keeps a clamped note in browse mode.
        panel.input_deferred(b"\r");
        let plain = joined_plain(&panel, 116);
        assert!(plain.contains("(clamped to 121,600)"));
        assert!(plain.contains("Clamped to 121,600"));
        // Invalid input on Enter replaces the preview slot (no height jump on 80x24).
        panel.set_max_height(14);
        panel.input_deferred(b"\r\x03abc");
        let before_err = panel.lines(76);
        panel.input_deferred(b"\r");
        let after_err = panel.lines(76);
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
        };
        let default_cfg = Config::default();
        let custom_cfg = Config {
            model_auto_compact_token_limit: NonZeroU64::new(204_800),
            model_auto_compact_token_limit_scope: AutoCompactScope::BodyAfterPrefix,
            model_post_turn_compact_threshold_percent: 80,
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
            (SettingId::AutoCompactTokenLimit, "auto"),
            (SettingId::AutoCompactTokenLimit, "64k"),
            (SettingId::AutoCompactTokenLimit, "200k"),
            (SettingId::PostTurnCompactThresholdPercent, "off"),
            (SettingId::PostTurnCompactThresholdPercent, "80"),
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
    fn medium_width_aligns_values_and_hides_orphan_trailing_heading() {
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

        // All three Compaction values share the exact same display start column.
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
        let c0 = value_col("Auto-compact token limit", "auto");
        let c1 = value_col("Auto-compact scope", "Full request");
        let c2 = value_col("Post-turn compact threshold", "off");
        assert_eq!(c0, c1, "rows 0 and 1 misaligned: {plain_lines:#?}");
        assert_eq!(c1, c2, "rows 1 and 2 misaligned: {plain_lines:#?}");
        // indent (2) + marker (2) + widest label (27) + COMPACT_COLUMN_GAP (2) = 33.
        assert_eq!(c0, 33);

        // At 1/7 on 50x16, `Interface` would be the lone trailing body row and
        // is suppressed with a blank line instead of dangling without items.
        assert!(
            !plain_lines.iter().any(|line| line.trim() == "Interface"),
            "orphan heading should be omitted: {plain_lines:#?}"
        );
        // Body layout: row 1 header, 2 Compaction, 3 row 0, 4 row 1, 5 row 2, 6 blanked.
        assert_eq!(plain_lines[5], "");
        assert_eq!(layout.line_settings[5], None);
        // Clicking row 3 (row 0) vs row 5 (row 2) vs blanked row 6 works accurately.
        panel.input_deferred(b"\x1b[<0;5;5M");
        assert_eq!(panel.selected, 2);
        panel.input_deferred(b"\x1b[<0;5;6M");
        assert_eq!(panel.selected, 2, "click on blanked orphan row is ignored");

        // Scrolling down to `Scroll lines` brings `Interface` into view above it.
        panel.input_deferred(b"j");
        assert_eq!(panel.selected, 3);
        let scrolled = joined_plain(&panel, width);
        assert!(scrolled.contains("Interface") && scrolled.contains("Scroll lines"));
    }
}
