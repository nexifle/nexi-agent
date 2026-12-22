//! One inline command inspector, with a fixed toolbar and a scrollable body.
use super::*;
use crate::chat::{Action, ActionState, Activity, ExecDetail, ExecKey, is_mcp_tool};
use crate::llm::McpDetail;

use std::time::{Duration, Instant};

const PANEL_INDENT: &str = "   ";
const CHAIN_DELAY: Duration = Duration::from_millis(180);

type Key = (usize, usize);

pub(super) fn draw_group_preview(frame: &mut String, group: &Activity, width: usize) {
    const SEPARATOR: &str = " · ";
    let width = width.saturating_sub(SEPARATOR.width());
    if width < 5 {
        return;
    }
    let commands = group
        .actions
        .iter()
        .filter(|action| action.name == "exec")
        .count();
    let shell_heavy = commands > group.actions.len() / 2;
    let target = group
        .actions
        .iter()
        .filter(|action| action.state == ActionState::Succeeded && !action.target.trim().is_empty())
        .max_by_key(|action| (action.name == "exec") == shell_heavy);
    let Some(action) = target else {
        return;
    };
    let target = clean(&crate::team::strip_ansi(&action.target));
    let target = target.lines().next().unwrap_or_default().trim();
    let preview = if action.name == "exec" {
        crate::commands::command_preview(target)
    } else {
        target
    };
    if preview.is_empty() {
        return;
    }
    write!(frame, "{MUTED}{SEPARATOR}{RESET}").unwrap();
    if preview.width() <= width {
        frame.push_str(preview);
    } else if action.name == "exec" {
        write!(frame, "{}…", prefix(preview, width - 1)).unwrap();
    } else {
        frame.push_str(&compact(preview, width));
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Part {
    Command,
    Output,
}

pub(crate) struct CopyRequest {
    key: Key,
    part: Part,
    agent: bool,
    pub text: String,
}

#[derive(Default)]
pub(super) struct Inspector {
    selected: Option<Key>,
    panel: Option<Panel>,
    edge_since: Option<Instant>,
    reveal: bool,
    pub(super) dirty_from: Option<usize>,
    feedback: Option<(Key, Part, bool)>,
    pub epoch: u64,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Exec,
    Mcp,
    Edit,
}

#[derive(Clone, Copy)]
enum Detail<'a> {
    Exec(&'a ExecDetail),
    Mcp(&'a McpDetail),
    Edit(&'a str),
}

impl<'a> Detail<'a> {
    fn kind(self) -> Kind {
        match self {
            Self::Exec(_) => Kind::Exec,
            Self::Mcp(_) => Kind::Mcp,
            Self::Edit(_) => Kind::Edit,
        }
    }

    fn primary(self) -> &'a str {
        match self {
            Self::Exec(exec) => &exec.command,
            Self::Mcp(mcp) => &mcp.params,
            Self::Edit(_) => "",
        }
    }

    fn secondary(self) -> &'a str {
        match self {
            Self::Exec(exec) => &exec.output,
            Self::Mcp(mcp) => &mcp.output,
            Self::Edit(diff) => diff,
        }
    }

    fn has_primary(self) -> bool {
        !self.primary().is_empty()
    }

    fn has_secondary(self) -> bool {
        !self.secondary().is_empty()
    }

    fn expandable(self, action: &Action, width: usize) -> bool {
        match self {
            Self::Exec(exec) => !exec.output.is_empty() || clipped(action, exec, width),
            Self::Mcp(_) | Self::Edit(_) => true,
        }
    }
}

enum Line {
    Text(String),
    Muted(String),
    Added(String),
    Removed(String),
    Divider(&'static str),
}

struct PanelLine {
    kind: Line,
    wrapped: bool,
}

impl PanelLine {
    fn new(kind: Line, wrapped: bool) -> Self {
        Self { kind, wrapped }
    }

    fn divider(title: &'static str) -> Self {
        Self {
            kind: Line::Divider(title),
            wrapped: false,
        }
    }
}

struct Panel {
    kind: Kind,
    cols: usize,
    available: usize,
    lines: Vec<PanelLine>,
    has_primary: bool,
    has_secondary: bool,
    top: usize,
    height: usize,
}

fn detail(action: &Action) -> Option<Detail<'_>> {
    if action.state == ActionState::Running {
        return None;
    }
    if action.name == "exec" {
        return action.exec.as_ref().map(Detail::Exec);
    }
    if matches!(action.name.as_str(), "edit" | "edit_memory") {
        return action.diff.as_deref().map(Detail::Edit);
    }
    if is_mcp_tool(&action.name) {
        return action
            .mcp
            .as_ref()
            .filter(|mcp| !mcp.params.is_empty() || !mcp.output.is_empty())
            .map(Detail::Mcp);
    }
    None
}

// Copy the original payload, not the text clipped to the terminal width.
fn inline_text(action: &Action) -> Option<&str> {
    let text = if action.name == "exec" {
        &action.exec.as_ref()?.command
    } else if is_mcp_tool(&action.name) {
        detail(action)?.primary()
    } else {
        &action.target
    };
    (!text.is_empty()).then_some(text)
}

fn clipped(action: &Action, exec: &ExecDetail, width: usize) -> bool {
    exec.command.contains('\n')
        || activity::action_label(action).width() + 1 + action.target.width() > width
}

fn push_wrapped(lines: &mut Vec<PanelLine>, safe: &str, width: usize, make: fn(String) -> Line) {
    for line in safe.lines() {
        let mut start = 0;
        let mut wrapped = false;
        wrap(line, width, |end| {
            if end > start {
                lines.push(PanelLine::new(make(line[start..end].to_owned()), wrapped));
                start = end;
                wrapped = true;
            }
        });
        lines.push(PanelLine::new(make(line[start..].to_owned()), wrapped));
    }
}

fn add_lines(lines: &mut Vec<PanelLine>, text: &str, width: usize, make: fn(String) -> Line) {
    let safe = clean(&crate::team::strip_ansi(text));
    push_wrapped(lines, &safe, width, make);
}

impl Panel {
    fn new(
        action: &Action,
        detail: Detail<'_>,
        cols: usize,
        available: usize,
        width: usize,
    ) -> Self {
        let mut lines = Vec::new();
        let body_width = cols.saturating_sub(PANEL_INDENT.len() + 6).max(1);
        let kind = detail.kind();
        let has_primary = detail.has_primary();
        let has_secondary = detail.has_secondary();
        match detail {
            Detail::Exec(exec) => {
                if clipped(action, exec, width.saturating_sub(2)) || !has_secondary {
                    add_lines(&mut lines, &exec.command, body_width, Line::Text);
                }
                if has_secondary {
                    if !lines.is_empty() {
                        lines.push(PanelLine::divider(" Output "));
                    }
                    add_lines(&mut lines, &exec.output, body_width, Line::Text);
                }
            }
            Detail::Edit(diff) => {
                let safe = clean(&crate::team::strip_ansi(diff));
                for (index, line) in safe.lines().enumerate() {
                    let make = match line.as_bytes().first() {
                        Some(b'+') if index >= 2 => Line::Added,
                        Some(b'-') if index >= 2 => Line::Removed,
                        Some(b' ') => Line::Text,
                        _ => Line::Muted,
                    };
                    push_wrapped(&mut lines, line, body_width, make);
                }
            }
            Detail::Mcp(mcp) => {
                if let Some(label) = &mcp.label {
                    let safe = clean(&crate::team::strip_ansi(label)).replace('\n', " ");
                    let trimmed = safe.trim();
                    if !trimmed.is_empty() {
                        push_wrapped(&mut lines, trimmed, body_width, Line::Muted);
                    }
                }
                if has_primary {
                    lines.push(PanelLine::divider(" Params "));
                    add_lines(&mut lines, &mcp.params, body_width, Line::Text);
                }
                if has_secondary {
                    lines.push(PanelLine::divider(" Output "));
                    add_lines(&mut lines, &mcp.output, body_width, Line::Text);
                }
            }
        }
        let height = lines
            .len()
            .min((available / 2).clamp(1, 12))
            .min(available - 4);
        Self {
            kind,
            cols,
            available,
            lines,
            has_primary,
            has_secondary,
            top: 0,
            height,
        }
    }

    fn scroll_top(&self, top: usize, delta: isize) -> usize {
        top.saturating_add_signed(delta)
            .min(self.lines.len() - self.height)
    }

    fn compact_text(&self) -> Option<&str> {
        if self.kind != Kind::Exec || self.lines.len() != 1 {
            return None;
        }
        match &self.lines[0].kind {
            Line::Text(text) if text.width() + 3 <= self.cols - PANEL_INDENT.len() - 6 => {
                Some(text.as_str())
            }
            _ => None,
        }
    }

    fn compact(&self) -> bool {
        self.compact_text().is_some()
    }

    fn rows(&self) -> usize {
        self.height + if self.compact() { 2 } else { 3 }
    }

    fn buttons(&self) -> impl Iterator<Item = (Part, usize, &'static str)> {
        let (primary, secondary) = match self.kind {
            Kind::Exec if self.cols >= 35 => ("Command", "Output"),
            Kind::Exec if self.cols >= 25 => ("Cmd", "Out"),
            Kind::Exec => ("C", "O"),
            Kind::Mcp if self.cols >= 35 => ("Params", "Output"),
            Kind::Mcp if self.cols >= 25 => ("Args", "Out"),
            Kind::Mcp => ("P", "O"),
            Kind::Edit => ("", "Diff"),
        };
        let right = self.cols - 3;
        let out_start = right - secondary.len() - 2;
        let primary_end = if self.has_secondary {
            out_start - 3
        } else {
            right
        };
        [
            self.has_primary
                .then(|| (Part::Command, primary_end - primary.len() - 2, primary)),
            self.has_secondary
                .then_some((Part::Output, out_start, secondary)),
        ]
        .into_iter()
        .flatten()
    }

    fn draw(
        &self,
        frame: &mut String,
        row: usize,
        feedback: Option<(Part, bool)>,
        style: shimmer::ShimmerStyle,
        continues: bool,
        selection: Option<(Range<usize>, &str)>,
    ) {
        use shimmer::ColorLevel::*;
        let edge = match style.level {
            TrueColor if style.light => "\x1b[38;2;111;130;149m",
            TrueColor => "\x1b[38;2;133;153;174m",
            _ => MUTED,
        };
        let accent = if style.level == NoColor {
            RESET
        } else {
            ACCENT
        };
        let muted = if style.level == NoColor { "" } else { MUTED };
        let copy_icon = |part| match feedback {
            Some((p, true)) if p == part => (
                if style.level == NoColor {
                    RESET
                } else {
                    "\x1b[22;32m"
                },
                "✓",
            ),
            Some((p, false)) if p == part => (
                if style.level == NoColor {
                    RESET
                } else {
                    "\x1b[22;31m"
                },
                "×",
            ),
            _ => (accent, "⧉"),
        };
        let inner = self.cols - PANEL_INDENT.len() - 4;
        if continues {
            write_gutter(frame, MUTED, "│");
        } else {
            frame.push_str(PANEL_INDENT);
        }
        write!(frame, "{RESET}{edge}").unwrap();
        if row == 0 {
            write!(frame, "╭{}╮", "─".repeat(inner)).unwrap();
        } else if row == 1 {
            frame.push('│');
            if let Some(text) = self.compact_text() {
                let part = if self.has_secondary {
                    Part::Output
                } else {
                    Part::Command
                };
                let (color, icon) = copy_icon(part);
                let gap = " ".repeat(inner - text.width() - 3);
                frame.push(' ');
                if let Some((range, sel_style)) = selection {
                    selection::draw_selected_plain(
                        frame,
                        text,
                        RESET,
                        RESET,
                        Some(range),
                        sel_style,
                    );
                } else {
                    write!(frame, "{RESET}{text}").unwrap();
                }
                write!(frame, "{gap}{color}{icon} {edge}│{RESET}").unwrap();
                return;
            }
            let mut next_col = PANEL_INDENT.len() + 2;
            let status = format!(
                "{}–{} / {}",
                self.top + 1,
                self.top + self.height,
                self.lines.len()
            );
            if self.lines.len() > self.height
                && self
                    .buttons()
                    .next()
                    .is_some_and(|(_, col, _)| col > status.width() + next_col + 3)
            {
                write!(frame, " {RESET}{status}").unwrap();
                next_col += status.width() + 1;
            }
            for (part, col, text) in self.buttons() {
                let (color, icon) = copy_icon(part);
                let gap = " ".repeat(col - 1 - next_col);
                write!(frame, "{gap} {color}{icon}{RESET} {text} ").unwrap();
                next_col = col + text.len() + 3;
            }
            frame.push_str(&" ".repeat(self.cols - 2 - next_col));
            write!(frame, "{edge}│").unwrap();
        } else if row + 1 == self.rows() {
            write!(frame, "╰{}╯", "─".repeat(inner)).unwrap();
        } else {
            let index = self.top + row - 2;
            let divider = match &self.lines[index].kind {
                Line::Divider(title) => {
                    let label = prefix(title, inner);
                    write!(frame, "├{label}{}", "─".repeat(inner - label.width())).unwrap();
                    true
                }
                Line::Muted(line) => {
                    let text = prefix(line, inner - 2);
                    let gap = " ".repeat(inner - 1 - text.width());
                    frame.push_str("│ ");
                    if let Some((range, sel_style)) = selection {
                        let normal = if muted.is_empty() { RESET } else { muted };
                        selection::draw_selected_plain(
                            frame,
                            text,
                            normal,
                            RESET,
                            Some(range),
                            sel_style,
                        );
                    } else {
                        write!(frame, "{RESET}{muted}{text}").unwrap();
                    }
                    write!(frame, "{RESET}{gap}").unwrap();
                    false
                }
                Line::Added(line) | Line::Removed(line) => {
                    frame.push('│');
                    diff::draw_selected(
                        frame,
                        line,
                        matches!(self.lines[index].kind, Line::Added(_)),
                        inner,
                        style,
                        selection,
                    );
                    false
                }
                Line::Text(line) => {
                    let text = prefix(line, inner - 2);
                    let gap = " ".repeat(inner - 1 - text.width());
                    frame.push_str("│ ");
                    if let Some((range, sel_style)) = selection {
                        selection::draw_selected_plain(
                            frame,
                            text,
                            RESET,
                            RESET,
                            Some(range),
                            sel_style,
                        );
                    } else {
                        write!(frame, "{RESET}{text}").unwrap();
                    }
                    frame.push_str(&gap);
                    false
                }
            };
            let bar = thumb(self.top, self.lines.len(), self.height);
            let (color, stroke) = match (bar.contains(&(row - 2)), divider) {
                (true, true) => (accent, '┨'),
                (true, false) => (accent, '┃'),
                (false, true) => (edge, '┤'),
                (false, false) => (edge, '│'),
            };
            write!(frame, "{color}{stroke}").unwrap();
        }
        frame.push_str(RESET);
    }
}

impl Inspector {
    pub(super) fn rows(&self, id: usize) -> usize {
        if self.selected.is_some_and(|key| key.0 == id) {
            self.panel.as_ref().map_or(0, Panel::rows)
        } else {
            0
        }
    }

    pub(super) fn selected_index(&self, id: usize) -> Option<usize> {
        let (group, index) = self.selected?;
        (group == id).then_some(index)
    }

    pub(super) fn draw(
        &self,
        frame: &mut String,
        row: usize,
        style: shimmer::ShimmerStyle,
        continues: bool,
        selection: Option<(Range<usize>, &str)>,
    ) {
        let feedback = self
            .feedback
            .filter(|(key, _, _)| Some(*key) == self.selected)
            .map(|(_, part, ok)| (part, ok));
        self.panel
            .as_ref()
            .unwrap()
            .draw(frame, row, feedback, style, continues, selection);
    }

    pub(super) fn row_span(
        &self,
        region: selection::RegionId,
        panel_row: usize,
        screen_row: usize,
        gutter: usize,
    ) -> Option<selection::RowSpan> {
        let panel = self.panel.as_ref()?;
        let inner = panel.cols.checked_sub(PANEL_INDENT.len() + 4)?;
        if panel_row == 1 {
            let text = panel.compact_text()?;
            let col_start = gutter + PANEL_INDENT.len() + 3;
            let col_end = col_start + inner.checked_sub(3)?;
            return Some(selection::RowSpan {
                region,
                screen_row,
                box_left: col_start,
                col_start,
                col_end,
                logical_line: 0,
                byte_start: 0,
                byte_end: text.len(),
                text: text.to_owned(),
            });
        }
        if panel_row < 2 || panel_row + 1 >= panel.rows() {
            return None;
        }
        let line_idx = panel.top + panel_row - 2;
        let line = panel.lines.get(line_idx)?;
        match &line.kind {
            Line::Divider(_) => None,
            Line::Text(s) | Line::Muted(s) => {
                let text_width = inner.checked_sub(2)?;
                let shown = prefix(s, text_width);
                let col_start = gutter + PANEL_INDENT.len() + 3;
                Some(selection::RowSpan {
                    region,
                    screen_row,
                    box_left: col_start,
                    col_start,
                    col_end: col_start + text_width,
                    logical_line: line_idx,
                    byte_start: 0,
                    byte_end: shown.len(),
                    text: shown.to_owned(),
                })
            }
            Line::Added(s) | Line::Removed(s) => {
                let clipped = s.width() > inner && inner > 0;
                let shown = prefix(s, inner - usize::from(clipped));
                let col_start = gutter + PANEL_INDENT.len() + 2;
                Some(selection::RowSpan {
                    region,
                    screen_row,
                    box_left: col_start,
                    col_start,
                    col_end: col_start + inner,
                    logical_line: line_idx,
                    byte_start: 0,
                    byte_end: shown.len(),
                    text: shown.to_owned(),
                })
            }
        }
    }

    pub(super) fn extract_text(&self, lo: selection::TextPos, hi: selection::TextPos) -> String {
        let Some(panel) = &self.panel else {
            return String::new();
        };
        if panel.lines.is_empty() {
            return String::new();
        }
        let start_line = lo.line.min(panel.lines.len() - 1);
        let end_line = hi.line.min(panel.lines.len() - 1);
        let mut out = String::new();
        let mut crossed_divider = false;
        for (idx, line) in panel.lines[start_line..=end_line].iter().enumerate() {
            let line_idx = start_line + idx;
            let text = match &line.kind {
                Line::Divider(_) => {
                    crossed_divider = true;
                    continue;
                }
                Line::Text(s) | Line::Muted(s) | Line::Added(s) | Line::Removed(s) => s.as_str(),
            };
            let a = if line_idx == lo.line {
                selection::clamp_char_boundary(text, lo.start)
            } else {
                0
            };
            let b = if line_idx == hi.line {
                selection::clamp_char_boundary(text, hi.end)
            } else {
                text.len()
            };
            if a >= b && line_idx == lo.line && line_idx == hi.line {
                continue;
            }
            if !out.is_empty() && (!line.wrapped || crossed_divider) {
                out.push('\n');
            }
            crossed_divider = false;
            out.push_str(&text[a..b]);
        }
        out
    }

    pub(super) fn selected_key(&self) -> Option<Key> {
        self.selected
    }

    fn show_inline_copy(&self, key: Key, action: &Action) -> bool {
        inline_text(action).is_some()
            && (self.selected != Some(key)
                || self
                    .panel
                    .as_ref()
                    .is_some_and(|p| p.compact() && p.has_secondary))
    }

    pub(super) fn arrow(&self, key: Key, action: &Action, width: usize) -> Option<&'static str> {
        let detail = detail(action)?;
        if self.selected == Some(key) {
            Some("▾")
        } else if detail.expandable(action, width) {
            Some("▸")
        } else {
            None
        }
    }

    pub(super) fn icon(&self, frame: &mut String, key: Key, action: &Action, col: Option<usize>) {
        let Some(col) = col else { return };
        if !self.show_inline_copy(key, action) {
            return;
        }
        let icon = match self.feedback {
            Some((k, Part::Command, true)) if k == key => "✓",
            Some((k, Part::Command, false)) if k == key => "×",
            _ => "⧉",
        };
        write!(frame, "\x1b[{col}G{MUTED}{icon}{RESET}").unwrap();
    }
}

impl History {
    pub(super) fn layout_exec(&mut self, chat: &Chat, cols: usize, visible: usize, width: usize) {
        let inspector = &mut self.inspector;
        if inspector.selected.is_none() && inspector.panel.is_none() {
            return;
        }
        let selected_action = inspector
            .selected
            .and_then(|(id, index)| chat.activities.get(&id)?.actions.get(index));
        let current = selected_action.and_then(detail);
        if !inspector.reveal
            && current.is_some()
            && inspector
                .panel
                .as_ref()
                .is_some_and(|p| (p.cols, p.available) == (cols, visible))
        {
            return;
        }
        inspector.edge_since = None;
        let old = inspector.panel.take();
        if let Some((id, _)) = inspector.selected {
            inspector.dirty_from = Some(inspector.dirty_from.map_or(id, |prev| prev.min(id)));
        }
        if let Some(action) = selected_action
            && let Some(detail) = current
            && cols >= 20
            && visible >= 5
        {
            let mut panel = Panel::new(action, detail, cols, visible, width);
            if !inspector.reveal
                && let Some(old) = old
            {
                panel.top = panel.scroll_top(0, old.top as isize);
            }
            inspector.panel = Some(panel);
        } else {
            inspector.selected = None;
            inspector.feedback = None;
        }
        inspector.epoch = inspector.epoch.wrapping_add(1);
    }

    pub(super) fn reveal_exec(&mut self, chat: &Chat, visible: usize) {
        if !std::mem::take(&mut self.inspector.reveal) {
            return;
        }
        let Some((id, index)) = self.inspector.selected else {
            return;
        };
        let Some(offset) = self.activity.get(&id).and_then(|layout| {
            layout
                .rows
                .iter()
                .position(|row| *row == activity::Row::Action(index))
        }) else {
            return;
        };
        let row = id
            + self.extra.partition_point(|&(msg, _)| msg < id)
            + usize::from(self.padded)
            + offset;
        let bottom = row + 1 + self.inspector.rows(id);
        let top = self
            .top
            .unwrap_or_else(|| self.total_rows(chat).saturating_sub(visible));
        self.top = Some(top.min(row).max(bottom.saturating_sub(visible)));
    }
}

impl History {
    pub(super) fn activity_at(
        &self,
        chat: &Chat,
        visual: usize,
    ) -> Option<(usize, &activity::Rows, activity::Row)> {
        if let Some(VirtualRow::Pending(row)) = self.virtual_row(chat, visual) {
            let layout = &self.pending_activity;
            return Some((chat.messages.len(), layout, *layout.rows.get(row)?));
        }
        let (id, offset) = self.start(visual);
        let layout = self.activity.get(&id)?;
        let offset = offset.checked_sub(usize::from(self.padded))?;
        Some((id, layout, *layout.rows.get(offset)?))
    }

    fn visible_activity_group(&self, chat: &Chat, view: Viewport) -> Option<usize> {
        let first = view.height.saturating_sub(view.total);
        let mut latest = None;
        let mut inspected = None;
        for row in (first..view.height).rev() {
            let Some((id, layout, _)) = self.activity_at(chat, view.top + row - first) else {
                continue;
            };
            if !layout.tree {
                continue;
            }
            if self.activity_focus == Some(id) {
                return Some(id);
            }
            if self.inspector.selected_index(id).is_some() {
                inspected = Some(id);
            }
            latest.get_or_insert(id);
        }
        inspected.or(latest)
    }

    fn focus_activity(&mut self, id: usize, reveal: bool) {
        let old = self.activity_focus.replace(id);
        if old != Some(id) {
            self.activity_dirty = [self.activity_dirty, old, Some(id)]
                .into_iter()
                .flatten()
                .min();
        }
        self.activity_reveal = reveal;
    }

    pub(super) fn reveal_activity(&mut self, visible: usize) {
        if !std::mem::take(&mut self.activity_reveal) {
            return;
        }
        let Some(id) = self.activity_focus else {
            return;
        };
        let row = if self.activity.contains_key(&id) {
            id + self.extra.partition_point(|&(msg, _)| msg < id) + usize::from(self.padded)
        } else {
            self.indexed + self.extra.len() + usize::from(self.padded)
        };
        let top = self.top.unwrap_or_else(|| {
            (self.indexed + self.extra.len() + self.pending_activity.rows.len())
                .saturating_sub(visible)
        });
        self.top = Some(
            top.min(row)
                .max(row.saturating_add(1).saturating_sub(visible)),
        );
    }

    fn set_activity_preference(
        &mut self,
        id: usize,
        expanded: Option<bool>,
        earlier: Option<bool>,
    ) {
        let preference = self.activity_preferences.entry(id).or_default();
        if let Some(expanded) = expanded {
            preference.expanded = Some(expanded);
        }
        if let Some(earlier) = earlier {
            preference.earlier = earlier;
            if earlier && preference.expanded == Some(false) {
                preference.expanded = None;
            }
        }
        self.activity_dirty = Some(self.activity_dirty.map_or(id, |prev| prev.min(id)));
    }
}

impl Renderer {
    pub fn exec_feedback(&mut self, request: Option<(&CopyRequest, bool)>) {
        if let Some(transcript) = &mut self.agent_transcript
            && request.is_none_or(|(r, _)| r.agent)
        {
            transcript.renderer.set_exec_feedback(request);
        }
        if request.is_none_or(|(r, _)| !r.agent) {
            self.set_exec_feedback(request);
        }
    }

    fn set_exec_feedback(&mut self, request: Option<(&CopyRequest, bool)>) {
        let inspector = &mut self.history.inspector;
        inspector.feedback = request.map(|(r, ok)| (r.key, r.part, ok));
        inspector.epoch = inspector.epoch.wrapping_add(1);
    }

    pub fn exec_input(&mut self, chat: &mut Chat) -> Option<CopyRequest> {
        if let Some(panel) = &mut chat.panel {
            let Some(transcript) = self
                .agent_transcript
                .as_mut()
                .filter(|transcript| transcript.selected == panel.selected)
            else {
                panel.flush_transcript_scroll();
                panel.transcript_key = None;
                panel.transcript_copy = false;
                return None;
            };
            let child = &mut transcript.renderer;
            let local = |col: usize, row: usize| {
                let col = col.checked_sub(transcript.x)?;
                let row = row.checked_sub(transcript.top)?;
                (col < child.size.0 && row < child.viewport.height).then_some((col + 1, row))
            };
            transcript.chat.exec_key = panel.transcript_key.take();
            transcript.chat.copy_latest = std::mem::take(&mut panel.transcript_copy);
            transcript.chat.scroll = std::mem::take(&mut panel.transcript_scroll)
                .into_iter()
                .filter_map(|event| match event {
                    Scroll::Press { col, row, ctrl } => {
                        local(col, row).map(|(col, row)| Scroll::Press { col, row, ctrl })
                    }
                    Scroll::Wheel { col, row, delta } => {
                        Some(local(col, row).map_or(Scroll::Lines(delta), |(col, row)| {
                            Scroll::Wheel { col, row, delta }
                        }))
                    }
                    event => Some(event),
                })
                .collect();
            let request = child.exec_input_at(&mut transcript.chat, Instant::now());
            for (local_col, local_row) in child.consumed_presses.drain(..) {
                let col = local_col.saturating_sub(1) + transcript.x;
                let row = local_row + transcript.top;
                self.consumed_presses.push((col, row));
            }
            transcript.chat.copy_latest = false;
            for event in transcript.chat.scroll.drain(..) {
                panel.apply_transcript_scroll(event);
            }
            return request.map(|request| CopyRequest {
                agent: true,
                ..request
            });
        }
        self.exec_input_at(chat, Instant::now())
    }

    fn exec_input_at(&mut self, chat: &mut Chat, now: Instant) -> Option<CopyRequest> {
        let view = self.viewport;
        let cols = self.size.0.saturating_sub(2 * view.gutter);
        let mut selected = self.history.inspector.selected;
        let mut copy = None;
        let first = view.height.saturating_sub(view.total);
        let mut group_toggle = None;
        let key = chat.exec_key.take();
        if let Some(key) = key {
            let mut keys = chat.activities.iter().flat_map(|(&id, group)| {
                group
                    .actions
                    .iter()
                    .enumerate()
                    .filter_map(move |(i, a)| detail(a).map(|_| (id, i)))
            });
            selected = match key {
                ExecKey::Toggle if selected.is_some() => None,
                ExecKey::Toggle => keys.next_back(),
                ExecKey::Older => keys
                    .rev()
                    .find(|k| selected.is_none_or(|s| *k < s))
                    .or(selected),
                ExecKey::Newer => keys.find(|k| selected.is_none_or(|s| *k > s)).or(selected),
                ExecKey::Group | ExecKey::Earlier => {
                    let target = self
                        .history
                        .visible_activity_group(chat, view)
                        .and_then(|id| {
                            let layout = self.history.activity.get(&id).or_else(|| {
                                (id == chat.messages.len())
                                    .then_some(&self.history.pending_activity)
                            })?;
                            layout.tree.then_some((id, layout))
                        });
                    if let Some((id, layout)) = target {
                        if key == ExecKey::Group {
                            group_toggle = Some((id, Some(!layout.expanded), None));
                        } else if layout
                            .rows
                            .iter()
                            .any(|row| matches!(row, activity::Row::Earlier(_)))
                        {
                            group_toggle = Some((id, None, Some(!layout.earlier)));
                        }
                    }
                    selected
                }
                ExecKey::PreviousGroup | ExecKey::NextGroup => {
                    let focus = self.history.visible_activity_group(chat, view);
                    let pending = self
                        .history
                        .pending_activity
                        .tree
                        .then_some(chat.messages.len());
                    let mut groups = self
                        .history
                        .activity
                        .iter()
                        .filter_map(|(&id, layout)| layout.tree.then_some(id))
                        .chain(pending);
                    let target = match key {
                        ExecKey::PreviousGroup => groups
                            .rev()
                            .find(|id| focus.is_none_or(|focus| *id < focus)),
                        _ => groups.find(|id| focus.is_none_or(|focus| *id > focus)),
                    }
                    .or(focus);
                    if let Some(id) = target {
                        self.history.focus_activity(id, true);
                    }
                    selected
                }
                ExecKey::Output => {
                    copy = Some(Part::Output);
                    selected
                }
            };
        }
        if selected.is_some() && std::mem::take(&mut chat.copy_latest) {
            copy = Some(Part::Command);
        }
        let inspector = &self.history.inspector;
        let width = self.history.width;
        let mut inline = None;
        let mut top = inspector.panel.as_ref().map_or(0, |panel| panel.top);
        let mut edge_since = inspector.edge_since;
        let mut pass_to_chat = |panel: &Panel, delta| {
            let next = panel.scroll_top(top, delta);
            let last = panel.lines.len() - panel.height;
            if last == 0 {
                return true;
            }
            if next != top {
                top = next;
                edge_since = (top == 0 || top == last).then_some(now);
                return false;
            }
            // Keep the original deadline during a burst of wheel events.
            now.duration_since(*edge_since.get_or_insert(now)) >= CHAIN_DELAY
        };
        let mut scroll = std::mem::take(&mut chat.scroll);
        let mut consumed = Vec::new();
        let chat_ref = &*chat;
        scroll.retain(|event| {
            let (col, row, wheel) = match *event {
                Scroll::Press {
                    col,
                    row,
                    ctrl: false,
                } => (col, row, None),
                Scroll::Wheel { col, row, delta } => (col, row, Some(delta)),
                Scroll::PanelPage(n) => {
                    return inspector
                        .panel
                        .as_ref()
                        .is_none_or(|panel| pass_to_chat(panel, n * panel.height as isize));
                }
                _ => return true,
            };
            let Some(col) = col.checked_sub(view.gutter) else {
                return true;
            };
            if !(first..view.height).contains(&row) || !(1..cols).contains(&col) {
                return true;
            }
            let Some((id, layout, row_kind)) =
                self.history.activity_at(chat_ref, view.top + row - first)
            else {
                return true;
            };
            match row_kind {
                activity::Row::Header if wheel.is_none() => {
                    group_toggle = Some((id, Some(!layout.expanded), None));
                    consumed.push((col + view.gutter, row));
                    false
                }
                activity::Row::Earlier(_) if wheel.is_none() => {
                    group_toggle = Some((id, None, Some(!layout.earlier)));
                    consumed.push((col + view.gutter, row));
                    false
                }
                activity::Row::Panel(line)
                    if (PANEL_INDENT.len() + 1..=cols - 2).contains(&col) =>
                {
                    let panel = inspector.panel.as_ref().unwrap();
                    if let Some(n) = wheel {
                        return pass_to_chat(panel, n);
                    } else if line == 1 && panel.compact() {
                        if col.abs_diff(cols - 4) <= 1 {
                            copy = Some(if panel.has_secondary {
                                Part::Output
                            } else {
                                Part::Command
                            });
                            consumed.push((col + view.gutter, row));
                        }
                    } else if line == 1 {
                        let hit = panel
                            .buttons()
                            .find(|(_, x, text)| (*x - 1..*x + text.width() + 3).contains(&col))
                            .map(|(part, _, _)| part);
                        if hit.is_some() {
                            copy = hit;
                            consumed.push((col + view.gutter, row));
                        }
                    }
                    false
                }
                activity::Row::Action(index) | activity::Row::Preview(index, _)
                    if wheel.is_none() =>
                {
                    let Some(action) = chat_ref
                        .activities
                        .get(&id)
                        .and_then(|group| group.actions.get(index))
                    else {
                        return true;
                    };
                    let key = (id, index);
                    if copy_column(cols) == Some(col) {
                        if matches!(row_kind, activity::Row::Action(_))
                            && inspector.show_inline_copy(key, action)
                        {
                            inline = Some(key);
                        }
                    } else if copy_column(cols).is_some_and(|x| col.abs_diff(x) == 1) {
                        consumed.push((col + view.gutter, row));
                        return false;
                    } else {
                        let Some(detail) = detail(action) else {
                            return true;
                        };
                        if selected == Some(key) {
                            selected = None;
                        } else if !detail.expandable(action, width) {
                            inline = Some(key);
                        } else {
                            selected = Some(key);
                        }
                    }
                    consumed.push((col + view.gutter, row));
                    false
                }
                _ => true,
            }
        });
        self.consumed_presses.extend(consumed);
        chat.scroll = scroll;
        if let Some((id, expanded, earlier)) = group_toggle {
            self.history.set_activity_preference(id, expanded, earlier);
            self.history.focus_activity(id, false);
            if expanded == Some(false) && selected.is_some_and(|key| key.0 == id) {
                selected = None;
            }
        }
        if selected != self.history.inspector.selected
            && let Some((id, _)) = selected
            && self
                .history
                .activity
                .get(&id)
                .is_some_and(|layout| layout.tree)
        {
            self.history.focus_activity(id, false);
        }
        let inspector = &mut self.history.inspector;
        inspector.edge_since = edge_since;
        if selected != inspector.selected {
            inspector.dirty_from = inspector
                .selected
                .into_iter()
                .chain(selected)
                .map(|key| key.0)
                .min();
            inspector.selected = selected;
            inspector.reveal = true;
            inspector.feedback = None;
        }
        if let Some(panel) = &mut inspector.panel
            && panel.top != top
        {
            panel.top = top;
            inspector.epoch = inspector.epoch.wrapping_add(1);
        }
        let (key, part, text) = if let Some(key) = inline {
            let action = chat.activities.get(&key.0)?.actions.get(key.1)?;
            (key, Part::Command, inline_text(action)?)
        } else {
            let (key, part) = (selected?, copy?);
            let detail = detail(chat.activities.get(&key.0)?.actions.get(key.1)?)?;
            let text = match part {
                Part::Command => detail.primary(),
                Part::Output => detail.secondary(),
            };
            (key, part, text)
        };
        (!text.is_empty()).then(|| CopyRequest {
            key,
            part,
            agent: false,
            text: text.to_owned(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::Progress;

    fn command(chat: &mut Chat, command: &str, output: &str) {
        action(chat, "exec", command, Some(output), None);
    }

    fn action(
        chat: &mut Chat,
        name: &str,
        target: &str,
        output: Option<&str>,
        error: Option<&str>,
    ) {
        chat.progress(Progress::Started {
            edit_ops: None,
            name: name.into(),
            target: target.into(),
        });
        if let Some(output) = output {
            chat.progress(Progress::ExecOutput(output.into()));
        }
        chat.progress(Progress::Finished {
            error: error.map(str::to_owned),
            name: None,
            target: None,
        });
    }
    #[test]
    fn edit_preview_opens_full_colored_diff_and_collapses_again() {
        let mut chat = Chat::default();
        action(&mut chat, "read", "demo", None, None);
        let diff = "--- demo\n+++ demo\n@@ -1,2 +1,4 @@\n context\n-old\n+new\n+more\n+last\n";
        chat.progress(Progress::Started {
            name: "edit".into(),
            target: "demo".into(),
            edit_ops: None,
        });
        chat.progress(Progress::EditDiff(diff.into()));
        chat.progress(Progress::Finished {
            error: None,
            name: None,
            target: None,
        });
        let mut r = Renderer::default();
        r.set_color_level(shimmer::ColorLevel::TrueColor);
        let size = (72, 30);
        let frame = r.render(&mut chat, size);
        assert!(frame.contains("48;2;78;32;39m-old") && frame.contains("48;2;21;65;45m+new"));
        assert!(frame.contains("… more changes") && !frame.contains("+last"));
        let row = find_row(&r, &chat, activity::Row::Preview(1, 0));
        press(&mut r, &mut chat, 8, row);
        let frame = r.render(&mut chat, size);
        assert!(frame.contains("48;2;21;65;45m+last"));
        let plain = crate::team::strip_ansi(frame);
        assert!(
            plain.contains("--- demo")
                && plain.contains("@@ -1,2 +1,4 @@")
                && plain.contains(" context")
        );
        assert!(!plain.contains("… more changes"));
        chat.input(b"\x0f");
        r.exec_input(&mut chat);
        let frame = r.render(&mut chat, size);
        assert!(frame.contains("… more changes") && !frame.contains("+last"));
    }

    #[test]
    fn collapsed_group_previews_an_actual_command_without_the_directory_prefix() {
        let mut chat = Chat::default();
        command(
            &mut chat,
            "cd /home/user/nexi-agent && rg -n 'activity' src",
            "",
        );
        command(
            &mut chat,
            "cd '/home/user/nexi agent' && sed -n '110,190p' src/view/activity.rs",
            "",
        );
        let mut renderer = Renderer::default();
        let frame = crate::team::strip_ansi(renderer.render(&mut chat, (90, 20)));
        assert!(
            frame.contains("✓ 2 commands ▸ · sed -n '110,190p' src/view/activity.rs"),
            "{frame}"
        );
        assert!(!frame.contains("/home/user"));

        let group = &chat.activities[&0];
        let rows = activity::Rows::new(group, 0, false, Default::default(), None);
        let mut header = String::new();
        activity::draw(
            &mut header,
            group,
            &[],
            (&rows, 0),
            24,
            None,
            Default::default(),
        );
        assert_eq!(
            crate::team::strip_ansi(&header),
            " ✓ 2 commands ▸ · sed -n '…"
        );
    }

    #[test]
    fn mixed_group_previews_a_file_and_gives_failure_information_priority() {
        let mut chat = Chat::default();
        action(&mut chat, "read", "src/view/activity.rs", None, None);
        action(&mut chat, "exec", "cargo check", None, Some("Failed"));
        let mut renderer = Renderer::default();
        let frame = crate::team::strip_ansi(renderer.render(&mut chat, (90, 20)));
        assert!(
            frame.contains("! 1 read · 1 command ▸ · 1 failed · src/view/activity.rs"),
            "{frame}"
        );
        assert!(frame.contains("Failed cargo check"), "{frame}");

        let group = &chat.activities[&0];
        let rows = activity::Rows::new(group, 0, false, Default::default(), None);
        let mut header = String::new();
        activity::draw(
            &mut header,
            group,
            &[],
            (&rows, 0),
            25,
            None,
            Default::default(),
        );
        assert_eq!(
            crate::team::strip_ansi(&header),
            " ! 2 actions ▸ · 1 failed"
        );
    }

    fn press(renderer: &mut Renderer, chat: &mut Chat, col: usize, row: usize) -> Option<String> {
        chat.input(format!("\x1b[<0;{col};{}M", row + 1).as_bytes());
        renderer.exec_input(chat).map(|r| r.text)
    }

    #[test]
    fn panel_colors_preserve_width_and_terminal_fallbacks() {
        use shimmer::ColorLevel::*;
        for (level, light, accent) in [
            (TrueColor, false, ACCENT),
            (TrueColor, true, ACCENT),
            (Ansi16, false, ACCENT),
            (Ansi256, true, ACCENT),
            (NoColor, false, RESET),
        ] {
            let style = shimmer::ShimmerStyle {
                level,
                light,
                ..Default::default()
            };
            for cols in [20, 25, 35, 72] {
                for height in [1, 2] {
                    let panel = Panel {
                        kind: Kind::Exec,
                        cols,
                        available: 20,
                        lines: (0..height)
                            .map(|_| PanelLine::new(Line::Text("世界".into()), false))
                            .collect(),
                        has_primary: true,
                        has_secondary: true,
                        top: 0,
                        height,
                    };
                    for row in 0..panel.rows() {
                        let mut frame = String::new();
                        panel.draw(&mut frame, row, None, style, false, None);
                        let plain = crate::team::strip_ansi(&frame);
                        assert_eq!(plain.width(), cols - 2);
                        if row == 0 {
                            assert!(plain.starts_with("   ╭"));
                        }
                        assert!(!frame.contains("48;"));
                        if row == 1 {
                            assert_eq!(frame.matches(&format!("{accent}⧉")).count(), height);
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn scrollbar_stays_continuous_across_the_output_divider() {
        let mut lines: Vec<PanelLine> = (0..16)
            .map(|_| PanelLine::new(Line::Text(String::new()), false))
            .collect();
        lines[4] = PanelLine::divider(" Output ");
        let mut panel = Panel {
            kind: Kind::Exec,
            cols: 48,
            available: 16,
            lines,
            has_primary: true,
            has_secondary: true,
            top: 0,
            height: 8,
        };
        let mut frame = String::new();
        panel.draw(&mut frame, 6, None, Default::default(), false, None);
        assert!(frame.ends_with(&format!("┤{RESET}")));
        panel.top = panel.scroll_top(0, 2);
        for (row, stroke) in [(3, "┃"), (4, "┨"), (5, "┃")] {
            frame.clear();
            panel.draw(&mut frame, row, None, Default::default(), false, None);
            assert!(frame.ends_with(&format!("{ACCENT}{stroke}{RESET}")));
        }
    }

    #[test]
    fn agent_transcript_uses_local_inspector_and_routes_copy_feedback() {
        let mut chat = Chat::default();
        let mut renderer = Renderer::default();
        chat.input(b"\x14");
        let mut transcript = Box::<agents::Transcript>::default();
        transcript.selected = chat.panel.as_ref().unwrap().selected;
        transcript.x = 36;
        transcript.top = 3;
        command(&mut transcript.chat, "first", "first output");
        command(
            &mut transcript.chat,
            "second",
            &"second output\n".repeat(60),
        );
        transcript.renderer.render(&mut transcript.chat, (60, 30));
        renderer.agent_transcript = Some(transcript);

        chat.input(b"\x0f");
        renderer.exec_input(&mut chat);
        assert!(renderer.history.inspector.selected.is_none());
        chat.input(b"\x15");
        renderer.exec_input(&mut chat);
        chat.input(b"\x12");
        let request = renderer.exec_input(&mut chat).unwrap();
        assert_eq!(request.text, "first output");
        renderer.exec_feedback(Some((&request, true)));
        assert!(renderer.history.inspector.feedback.is_none());
        assert!(
            renderer
                .agent_transcript
                .as_ref()
                .unwrap()
                .renderer
                .history
                .inspector
                .feedback
                .is_some()
        );

        chat.input(b"\x0e");
        renderer.exec_input(&mut chat);
        let transcript = renderer.agent_transcript.as_mut().unwrap();
        transcript.renderer.render(&mut transcript.chat, (60, 30));
        let row = find_row(
            &transcript.renderer,
            &transcript.chat,
            activity::Row::Panel(2),
        );
        let col = transcript.x + transcript.renderer.viewport.gutter + 8;
        chat.input(format!("\x1b[<65;{col};{}M", transcript.top + row + 1).as_bytes());
        renderer.exec_input(&mut chat);
        let inspector_top = |renderer: &Renderer| {
            renderer
                .agent_transcript
                .as_ref()
                .unwrap()
                .renderer
                .history
                .inspector
                .panel
                .as_ref()
                .unwrap()
                .top
        };
        let after_wheel = inspector_top(&renderer);
        assert!(after_wheel > 0);
        chat.input(b"\x1b[6~");
        renderer.exec_input(&mut chat);
        assert!(inspector_top(&renderer) > after_wheel);
        assert_eq!(chat.panel.as_ref().unwrap().offset, 0);
        chat.input(b"\x1b[<64;1;1M");
        renderer.exec_input(&mut chat);
        assert!(chat.panel.as_ref().unwrap().offset > 0);
    }

    #[test]
    fn scrolling_past_panel_edges_never_clears_the_panel() {
        let mut chat = Chat::default();
        let mut r = Renderer::default();
        command(&mut chat, "seq 1 60", &"line\n".repeat(60));
        let size = (70, 30);
        r.render(&mut chat, size);
        chat.input(b"\x0f");
        r.exec_input(&mut chat);
        r.render(&mut chat, size);
        let row = r.viewport.height - r.viewport.total + 4;
        for (delta, moved) in [
            (-3, false),
            (100, true),
            (3, false),
            (-100, true),
            (-3, false),
        ] {
            let previous = r.history.inspector.panel.as_ref().unwrap().top;
            chat.scroll.push(Scroll::Wheel { col: 9, row, delta });
            r.exec_input(&mut chat);
            assert!(chat.scroll.is_empty());
            r.render(&mut chat, size);
            let panel = r.history.inspector.panel.as_ref().unwrap();
            assert_eq!(panel.top != previous, moved, "wheel delta {delta}");
        }
    }

    #[test]
    fn panel_edges_pass_wheel_and_page_events_to_history_in_order() {
        let mut chat = Chat::default();
        let mut r = Renderer::default();
        for index in 0..40 {
            chat.messages.push(('●', format!("History row {index}")));
        }
        command(&mut chat, "seq 1 60", &"line\n".repeat(60));
        let size = (70, 30);
        r.render(&mut chat, size);
        chat.input(b"\x0f");
        r.exec_input(&mut chat);
        r.render(&mut chat, size);
        let bottom = r.viewport.top;
        let row = r.viewport.height - 9;
        let wheel = |delta| Scroll::Wheel { col: 9, row, delta };
        let start = Instant::now();
        let ready = start + CHAIN_DELAY;
        for now in [start, ready - Duration::from_millis(1)] {
            chat.scroll.push(wheel(-3));
            r.exec_input_at(&mut chat, now);
            assert!(chat.scroll.is_empty());
        }
        chat.scroll.push(wheel(-3));
        r.exec_input_at(&mut chat, ready);
        r.render(&mut chat, size);
        assert_eq!(r.viewport.top, bottom - 3);
        chat.scroll.extend([wheel(100), wheel(3)]);
        r.exec_input_at(&mut chat, ready);
        assert!(chat.scroll.is_empty());
        chat.scroll.push(wheel(3));
        r.exec_input_at(&mut chat, ready + CHAIN_DELAY);
        assert_eq!(chat.scroll, [wheel(3)]);
        r.render(&mut chat, size);
        assert_eq!(r.viewport.top, bottom);
        chat.scroll
            .extend([Scroll::PanelPage(1), Scroll::PanelPage(-1)]);
        r.exec_input_at(&mut chat, ready + CHAIN_DELAY);
        assert_eq!(chat.scroll, [Scroll::PanelPage(1)]);
    }

    #[test]
    fn running_command_hover_survives_shimmer_and_copies_the_full_command() {
        let mut chat = Chat::default();
        let mut r = Renderer::default();
        r.set_color_level(shimmer::ColorLevel::TrueColor);
        let command = "echo first\nsleep 5";
        chat.progress(Progress::Started {
            name: "exec".into(),
            target: command.into(),
            edit_ops: None,
        });
        let size = (72, 30);
        assert!(!r.render(&mut chat, size).contains('⧉'));
        let row = find_row(&r, &chat, activity::Row::Action(0));
        chat.motion(format!("\x1b[<35;8;{}M", row + 1).as_bytes());
        assert!(r.render(&mut chat, size).contains('⧉'));
        r.set_shimmer_tick(1);
        assert!(r.render(&mut chat, size).contains('⧉'));
        let col = copy_column(size.0 - 2 * r.viewport.gutter).unwrap() + r.viewport.gutter;
        assert_eq!(press(&mut r, &mut chat, col, row).as_deref(), Some(command));
    }

    #[test]
    fn hover_copies_mixed_action_targets_with_workspace_sidebar() {
        let mut chat = Chat::default();
        chat.workspace = Some(crate::chat::workspace::Workspace::new("/work".into()));
        chat.waiting = true;
        let path = format!("src/{}transcript.rs", "agents/".repeat(20));
        action(&mut chat, "read", &path, None, None);
        command(&mut chat, "echo first\necho second", "first\nsecond");
        action(&mut chat, "send_message", "supervisor/qa", None, None);
        let mut r = Renderer::default();
        let size = (180, 32);
        r.render(&mut chat, size);
        let layout = chat.workspace.as_ref().unwrap().layout;
        assert!(layout.panel);
        let col =
            copy_column(layout.chat_cols - 2 * r.viewport.gutter).unwrap() + r.viewport.gutter;
        for (action_index, expected) in [path.as_str(), "echo first\necho second", "supervisor/qa"]
            .into_iter()
            .enumerate()
        {
            let row = layout.header + find_row(&r, &chat, activity::Row::Action(action_index));
            chat.motion(format!("\x1b[<35;12;{}M", row + 1).as_bytes());
            assert!(r.action_hover_changed(&chat));
            let frame = r.render(&mut chat, size);
            assert_eq!(frame.matches('⧉').count(), 1, "action {action_index}");
            assert_eq!(
                press(&mut r, &mut chat, col, row).as_deref(),
                Some(expected)
            );
        }
        chat.motion(b"\x1b[<35;150;12M");
        assert!(r.action_hover_changed(&chat));
        assert!(!r.render(&mut chat, size).contains('⧉'));
    }

    #[test]
    fn only_the_hovered_action_shows_copy_alongside_both_message_icons() {
        let mut chat = Chat::default();
        let mut r = Renderer::default();
        chat.waiting = true;
        chat.messages.push(('›', "Run both".into()));
        chat.messages.push(('●', "Checking".into()));
        command(&mut chat, "echo first", "first");
        command(&mut chat, "echo second", "second");
        let size = (72, 36);
        assert_eq!(r.render(&mut chat, size).matches('⧉').count(), 2);
        for index in [0, 1] {
            let row = find_row(&r, &chat, activity::Row::Action(index));
            chat.motion(format!("\x1b[<35;8;{}M", row + 1).as_bytes());
            assert!(r.action_hover_changed(&chat));
            let frame = r.render(&mut chat, size);
            assert_eq!(frame.matches('⧉').count(), 3);
            let (_, second) = frame.split_once("echo second").unwrap();
            assert_eq!(second.contains('⧉'), index == 1);
            chat.motion(format!("\x1b[<35;68;{}M", row + 1).as_bytes());
            assert!(!r.action_hover_changed(&chat));
        }
        for byte in b"\x1b[<35;8;1M" {
            chat.input(&[*byte]);
        }
        assert!(r.action_hover_changed(&chat));
        assert_eq!(r.render(&mut chat, size).matches('⧉').count(), 2);
    }

    #[test]
    fn tree_clicks_scroll_and_copy_full_text_without_moving_history() {
        let mut chat = Chat::default();
        let mut r = Renderer::default();
        chat.waiting = true;
        let cmd = "printf 'first'\nprintf 'second'";
        let output = (0..60).map(|n| format!("line {n}\n")).collect::<String>();
        command(&mut chat, cmd, &output);
        command(&mut chat, "true", "");
        let size = (72, 36);
        let frame = r.render(&mut chat, size);
        assert!(!frame.contains('⧉'));
        assert!(crate::team::strip_ansi(frame).contains("Ran ▸ printf 'first'"));
        let first = r.viewport.height - r.viewport.total + 2;
        chat.input(format!("\x1b[<35;8;{}M", first + 1).as_bytes());
        assert!(r.render(&mut chat, size).contains("\x1b[68G"));
        assert_eq!(press(&mut r, &mut chat, 68, first).as_deref(), Some(cmd));
        assert!(press(&mut r, &mut chat, 67, first).is_none());
        assert!(press(&mut r, &mut chat, 71, first).is_none());
        assert!(r.history.inspector.selected.is_none());
        assert!(press(&mut r, &mut chat, 8, first).is_none());
        let frame = r.render(&mut chat, size);
        assert!(crate::team::strip_ansi(frame).contains("Ran ▾ printf 'first'"));
        let guide = format!(" {MUTED}│{BASE} ");
        assert!(frame.contains("├ Output ") && frame.contains("line 0"));
        assert_eq!(frame.matches(&guide).count(), r.history.inspector.rows(0));
        let row = r.viewport.height - r.viewport.total + 2;
        assert!(press(&mut r, &mut chat, 68, row).is_none());
        let top = r.viewport.top;
        chat.input(format!("\x1b[<65;8;{}M", row + 5).as_bytes());
        r.exec_input(&mut chat);
        let frame = r.render(&mut chat, size);
        assert!(
            frame.contains("Command")
                && frame.contains("Output")
                && !frame.contains("printf 'second'")
        );
        assert_eq!(r.viewport.top, top);
        assert_eq!(press(&mut r, &mut chat, 49, row + 2).as_deref(), Some(cmd));
        assert_eq!(
            press(&mut r, &mut chat, 63, row + 2).as_deref(),
            Some(output.as_str())
        );
        let next = row + 1 + r.history.inspector.rows(0);
        assert_eq!(press(&mut r, &mut chat, 68, next).as_deref(), Some("true"));
        press(&mut r, &mut chat, 8, row);
        assert!(!r.render(&mut chat, size).contains("╭"));
        assert_eq!(r.history.inspector.rows(0), 0);
    }

    #[test]
    fn compact_output_keyboard_and_resize() {
        for key in ["\x0f", "\x1b[111;5u", "\x1b[27;5;111~"] {
            let mut chat = Chat::default();
            let mut r = Renderer::default();
            command(&mut chat, "true", "");
            command(&mut chat, "echo hi", "\x1b[31mhi\x1b[0m\n");
            r.render(&mut chat, (64, 25));
            chat.input(key.as_bytes());
            r.exec_input(&mut chat);
            let frame = r.render(&mut chat, (64, 25));
            assert!(
                crate::team::strip_ansi(frame).contains("Ran ▾ echo hi")
                    && !frame.contains("\x1b[60G")
                    && !frame.contains("├ Output ")
                    && !frame.contains("\x1b[31mhi")
            );
            assert!(!frame.contains(&format!(" {MUTED}│{BASE} ")));
            assert_eq!(r.history.inspector.rows(0), 3);
            let row = r.viewport.height - r.viewport.total + 3;
            chat.scroll.push(Scroll::Wheel {
                col: 9,
                row: row + 2,
                delta: 3,
            });
            r.exec_input(&mut chat);
            assert_eq!(chat.scroll.len(), 1);
            r.render(&mut chat, (64, 25));
            assert_eq!(
                press(&mut r, &mut chat, 60, row).as_deref(),
                Some("echo hi")
            );
            assert_eq!(
                press(&mut r, &mut chat, 58, row + 2).unwrap(),
                "\x1b[31mhi\x1b[0m\n"
            );
            chat.input(b"\x15");
            r.exec_input(&mut chat);
            r.render(&mut chat, (64, 25));
            chat.input(b"\x07");
            assert_eq!(r.exec_input(&mut chat).unwrap().text, "true");
            for cols in [65, 35, 25, 20, 19, 8] {
                r.render(&mut chat, (cols, 18));
            }
        }
    }

    #[test]
    fn live_group_limits_recent_rows_and_keeps_failures_visible_when_collapsed() {
        let mut chat = Chat::default();
        let mut renderer = Renderer::default();
        chat.waiting = true;
        command(&mut chat, "early successful command", "");
        chat.progress(Progress::Started {
            edit_ops: None,
            name: "exec".into(),
            target: "early failing command".into(),
        });
        chat.progress(Progress::Finished {
            error: Some("Failed".into()),
            name: None,
            target: None,
        });
        for i in 0..6 {
            command(&mut chat, &format!("later command {i}"), "");
        }

        let size = (90, 30);
        let frame = crate::team::strip_ansi(renderer.render(&mut chat, size));
        assert!(frame.contains("8 actions ▾") && frame.contains("2 earlier actions ▸"));
        assert!(frame.contains("early failing command") && frame.contains("later command 5"));
        assert!(!frame.contains("early successful command") && !frame.contains("later command 0"));

        // The keyboard variants produce the same visible action rows.
        for key in ["\x1bi", "\x1b[105;3u", "\x1b[27;3;105~"] {
            chat.input(key.as_bytes());
            renderer.exec_input(&mut chat);
            let frame = crate::team::strip_ansi(renderer.render(&mut chat, size));
            assert!(
                frame.contains("2 earlier actions ▾") && frame.contains("early successful command")
            );
            chat.input(b"\x1bi");
            renderer.exec_input(&mut chat);
            renderer.render(&mut chat, size);
        }

        chat.append_delta("  \n");
        renderer.render(&mut chat, size);
        assert!(renderer.history.activity[&0].expanded);
        chat.append_delta("Here is the result.");
        let frame = crate::team::strip_ansi(renderer.render(&mut chat, size));
        assert!(frame.contains("8 commands ▸ · 1 failed · later command 5"));
        assert!(
            frame.contains("early failing command") && !frame.contains("Ran ▸ later command 5")
        );

        let view = renderer.viewport;
        let first = view.height.saturating_sub(view.total);
        let header = (first..view.height)
            .find(|row| {
                renderer
                    .history
                    .activity_at(&chat, view.top + row - first)
                    .is_some_and(|(_, _, row)| row == activity::Row::Header)
            })
            .unwrap();
        assert!(press(&mut renderer, &mut chat, 6, header).is_none());
        renderer.render(&mut chat, size);
        assert!(renderer.history.activity[&0].expanded);

        chat.waiting = false;
        renderer.render(&mut chat, size);
        assert!(renderer.history.activity[&0].expanded);
        let mut resumed = Renderer::default();
        resumed.render(&mut chat, size);
        assert!(!resumed.history.activity[&0].expanded);
        assert_eq!(
            resumed.history.activity[&0].rows,
            [activity::Row::Header, activity::Row::Action(1)]
        );
    }

    #[test]
    fn earlier_actions_keep_the_group_open_through_narration_and_completion() {
        let mut chat = Chat::default();
        let mut renderer = Renderer::default();
        chat.waiting = true;
        for i in 0..7 {
            command(&mut chat, &format!("command {i}"), "");
        }
        let size = (72, 24);
        renderer.render(&mut chat, size);
        chat.input(b"\x1bi");
        renderer.exec_input(&mut chat);
        chat.append_delta("The commands finished.");
        let frame = crate::team::strip_ansi(renderer.render(&mut chat, size));
        assert!(frame.contains("7 commands ▾") && frame.contains("command 0"));
        chat.waiting = false;
        renderer.render(&mut chat, size);
        assert!(renderer.history.activity[&0].expanded);
        assert!(renderer.history.activity[&0].earlier);

        chat.input(b"\x1bi");
        renderer.exec_input(&mut chat);
        let frame = crate::team::strip_ansi(renderer.render(&mut chat, size));
        assert!(frame.contains("7 commands ▸") && !frame.contains("command 0"));

        chat.input(b"\x1bg");
        renderer.exec_input(&mut chat);
        let frame = crate::team::strip_ansi(renderer.render(&mut chat, size));
        assert!(frame.contains("7 commands ▾") && frame.contains("2 earlier actions ▸"));

        for _ in 0..2 {
            chat.input(b"\x1bi");
            renderer.exec_input(&mut chat);
            renderer.render(&mut chat, size);
        }
        assert!(renderer.history.activity[&0].expanded);
        assert!(!renderer.history.activity[&0].earlier);
    }

    #[test]
    fn group_shortcut_uses_latest_visible_group_after_scrolling_past_focus() {
        let mut chat = Chat::default();
        let mut renderer = Renderer::default();
        for name in ["previous command", "older command"] {
            command(&mut chat, name, "");
        }
        for i in 0..40 {
            chat.messages.push(('●', format!("Narration {i}")));
        }
        let latest = chat.messages.len();
        for name in ["following command", "latest command"] {
            command(&mut chat, name, "");
        }
        let size = (72, 24);
        renderer.render(&mut chat, size);
        chat.scroll.push(Scroll::Top);
        renderer.render(&mut chat, size);
        chat.input(b"\x1bg");
        renderer.exec_input(&mut chat);
        renderer.render(&mut chat, size);
        assert_eq!(renderer.history.activity_focus, Some(0));
        assert!(renderer.history.activity[&0].expanded);

        chat.scroll.push(Scroll::Bottom);
        renderer.render(&mut chat, size);
        chat.input(b"\x1bg");
        renderer.exec_input(&mut chat);
        renderer.render(&mut chat, size);
        assert_eq!(renderer.history.activity_focus, Some(latest));
        assert!(renderer.history.activity[&0].expanded);
        assert!(renderer.history.activity[&latest].expanded);
    }

    #[test]
    fn keyboard_focus_moves_between_groups_and_inspection_defers_auto_collapse() {
        let mut chat = Chat::default();
        let mut renderer = Renderer::default();
        chat.waiting = true;
        for name in ["previous command", "older command"] {
            command(&mut chat, name, "out");
        }
        chat.progress(Progress::Commentary("Next step.".into()));
        for name in ["following command", "latest command"] {
            command(&mut chat, name, "out");
        }
        let size = (72, 24);
        renderer.render(&mut chat, size);
        chat.input(b"\x1bp");
        renderer.exec_input(&mut chat);
        renderer.render(&mut chat, size);
        assert_eq!(renderer.history.activity_focus, Some(0));
        chat.input(b"\x1b[27;3;103~");
        renderer.exec_input(&mut chat);
        renderer.render(&mut chat, size);
        assert!(renderer.history.activity[&0].expanded);
        chat.input(b"\x1b[110;3u");
        renderer.exec_input(&mut chat);
        renderer.render(&mut chat, size);
        assert_eq!(renderer.history.activity_focus, Some(2));

        chat.input(b"\x0f");
        renderer.exec_input(&mut chat);
        let frame = crate::team::strip_ansi(renderer.render(&mut chat, size));
        assert!(frame.contains("Ran ▾ latest command"));
        chat.append_delta("The commands finished.");
        renderer.render(&mut chat, size);
        assert_eq!(renderer.history.inspector.selected, Some((2, 1)));
        assert!(renderer.history.activity[&2].expanded);
        chat.input(b"\x0f");
        renderer.exec_input(&mut chat);
        renderer.render(&mut chat, size);
        assert!(!renderer.history.activity[&2].expanded);
    }

    #[test]
    fn cancellation_leaves_the_stopped_action_in_the_collapsed_group() {
        let mut chat = Chat::default();
        let mut renderer = Renderer::default();
        chat.waiting = true;
        command(&mut chat, "first command", "");
        chat.progress(Progress::Started {
            edit_ops: None,
            name: "exec".into(),
            target: "interrupted command".into(),
        });
        chat.finish(Err(anyhow::anyhow!("Turn stopped")));
        let frame = crate::team::strip_ansi(renderer.render(&mut chat, (72, 24)));
        assert!(frame.contains("2 commands ▸ · 1 stopped · first command"));
        assert!(
            frame.contains("Stopped ▸ interrupted command")
                || frame.contains("Stopped interrupted command")
        );
        assert!(!frame.contains("Ran ▸ first command"));
        assert!(matches!(
            &chat.activities[&0].actions[1].state,
            ActionState::Failed(reason) if reason == "Interrupted"
        ));
    }

    #[test]
    fn saved_details_round_trip_and_old_rows_remain_readable() {
        let mut chat = Chat::default();
        command(&mut chat, "a\nb", "out");
        let saved = serde_json::to_string(&chat.activities[&0]).unwrap();
        let restored: crate::chat::Activity = serde_json::from_str(&saved).unwrap();
        let Some(Detail::Exec(exec)) = detail(&restored.actions[0]) else {
            panic!("expected exec detail");
        };
        assert_eq!(exec.command, "a\nb");
        assert_eq!(exec.output, "out");
        let legacy: Action =
            serde_json::from_str(r#"{"name":"exec","target":"a …","state":"Succeeded"}"#).unwrap();
        assert!(detail(&legacy).is_none());
    }

    #[test]
    fn open_panel_keeps_auto_follow_at_bottom_and_resumes_after_scroll_or_submit() {
        let mut chat = Chat::default();
        let mut r = Renderer::default();
        let size = (72, 24);
        command(&mut chat, "echo first", "line 1\nline 2\nline 3");
        r.render(&mut chat, size);
        chat.input(b"\x0f");
        r.exec_input(&mut chat);
        r.render(&mut chat, size);
        assert!(r.history.inspector.selected.is_some());
        assert_eq!(r.history.top, None);

        for index in 0..30 {
            chat.messages.push(('●', format!("Message {index}")));
        }
        let frame = crate::team::strip_ansi(r.render(&mut chat, size));
        assert_eq!(r.history.top, None);
        assert_eq!(r.viewport.top, r.viewport.total - r.viewport.height);
        assert!(frame.contains("Message 29"), "{frame}");

        // Scrolling up still pauses auto-follow while reading older lines.
        chat.scroll.push(Scroll::Lines(-6));
        r.render(&mut chat, size);
        let pinned = r.viewport.top;
        assert_eq!(r.history.top, Some(pinned));
        chat.messages.push(('●', "While scrolled up".into()));
        r.render(&mut chat, size);
        assert_eq!(r.viewport.top, pinned);
        assert_eq!(r.history.top, Some(pinned));

        // Returning to the bottom resumes auto-follow with the panel still open.
        chat.scroll.push(Scroll::Bottom);
        r.render(&mut chat, size);
        assert_eq!(r.history.top, None);
        chat.messages.push(('●', "After scroll bottom".into()));
        let frame = crate::team::strip_ansi(r.render(&mut chat, size));
        assert_eq!(r.history.top, None);
        assert_eq!(r.viewport.top, r.viewport.total - r.viewport.height);
        assert!(frame.contains("After scroll bottom"), "{frame}");
        assert!(r.history.inspector.selected.is_some());

        // Submitting a new prompt while scrolled up resumes auto-follow for streamed output.
        chat.scroll.push(Scroll::Top);
        r.render(&mut chat, size);
        assert_eq!(r.history.top, Some(0));
        chat.status = Some("test".into());
        chat.input(b"follow up\r");
        r.render(&mut chat, size);
        assert_eq!(r.history.top, None);
        chat.append_delta("First line\nSecond line\nThird line");
        let frame = crate::team::strip_ansi(r.render(&mut chat, size));
        assert_eq!(r.history.top, None);
        assert_eq!(r.viewport.top, r.viewport.total - r.viewport.height);
        assert!(frame.contains("Third line"), "{frame}");
        assert!(r.history.inspector.selected.is_some());
    }

    #[test]
    fn opening_panel_while_waiting_preserves_auto_follow_and_tail() {
        let mut chat = Chat::default();
        let mut r = Renderer::default();
        let size = (72, 24);
        for index in 0..30 {
            chat.messages.push(('●', format!("Earlier {index}")));
        }
        chat.waiting = true;
        command(&mut chat, "echo latest", "ok\ndone");
        let before = crate::team::strip_ansi(r.render(&mut chat, size));
        assert!(before.contains("Thinking"), "{before}");
        assert_eq!(r.history.top, None);

        chat.input(b"\x0f");
        r.exec_input(&mut chat);
        let opened = crate::team::strip_ansi(r.render(&mut chat, size));
        assert!(r.history.inspector.selected.is_some());
        assert!(opened.contains("Ran ▾ echo latest"), "{opened}");
        assert!(opened.contains("Thinking"), "{opened}");
        assert_eq!(r.history.top, None);
        assert_eq!(r.viewport.top, r.viewport.total - r.viewport.height);

        command(&mut chat, "echo next", "next");
        let after = crate::team::strip_ansi(r.render(&mut chat, size));
        assert_eq!(r.history.top, None);
        assert_eq!(r.viewport.top, r.viewport.total - r.viewport.height);
        assert!(after.contains("echo next"), "{after}");
    }

    #[test]
    fn open_panel_does_not_re_reveal_or_pause_follow_on_layout_change() {
        let mut chat = Chat::default();
        let mut r = Renderer::default();
        let size = (72, 24);
        command(&mut chat, "echo old", "old 1\nold 2\nold 3");
        r.render(&mut chat, size);
        chat.input(b"\x0f");
        r.exec_input(&mut chat);
        r.render(&mut chat, size);
        assert!(r.history.inspector.selected.is_some());

        for index in 0..40 {
            chat.messages.push(('●', format!("Later {index}")));
        }
        r.render(&mut chat, size);
        chat.scroll.push(Scroll::Bottom);
        r.render(&mut chat, size);

        // Growing the composer shrinks the chat viewport height without yanking to the old panel.
        chat.input(b"draft 1\x0adraft 2");
        let multiline = crate::team::strip_ansi(r.render(&mut chat, size));
        assert_eq!(r.history.top, None);
        assert_eq!(r.viewport.top, r.viewport.total - r.viewport.height);
        assert!(multiline.contains("Later 39"), "{multiline}");

        // Resizing keeps following the bottom while preserving the open panel selection.
        let resized = crate::team::strip_ansi(r.render(&mut chat, (60, 20)));
        assert_eq!(r.history.top, None);
        assert_eq!(r.viewport.top, r.viewport.total - r.viewport.height);
        assert!(resized.contains("Later 39"), "{resized}");
        assert!(r.history.inspector.selected.is_some());
    }

    fn mcp_action(
        chat: &mut Chat,
        name: &str,
        target: &str,
        detail: McpDetail,
        error: Option<&str>,
    ) {
        chat.progress(Progress::Started {
            edit_ops: None,
            name: name.into(),
            target: target.into(),
        });
        chat.progress(Progress::McpDetail(detail));
        chat.progress(Progress::Finished {
            error: error.map(str::to_owned),
            name: None,
            target: None,
        });
    }

    fn find_row(renderer: &Renderer, chat: &Chat, target: activity::Row) -> usize {
        let view = renderer.viewport;
        let first = view.height.saturating_sub(view.total);
        (first..view.height)
            .find(|&row| {
                renderer
                    .history
                    .activity_at(chat, view.top + row - first)
                    .is_some_and(|(_, _, kind)| kind == target)
            })
            .unwrap()
    }

    #[test]
    fn mcp_panel_expands_never_compact_and_renders_sections() {
        let mut chat = Chat::default();
        let mut r = Renderer::default();
        chat.waiting = true;
        // Empty params and output are not inspectable.
        mcp_action(
            &mut chat,
            "mcp__docs__ping",
            "docs/ping",
            McpDetail {
                label: Some("docs/ping · 1 ms".into()),
                params: String::new(),
                output: String::new(),
            },
            None,
        );
        assert!(detail(&chat.activities[&0].actions[0]).is_none());

        // Single-line params and output stay non-compact with explicit toolbar buttons.
        mcp_action(
            &mut chat,
            "mcp__docs__lookup",
            "docs/lookup",
            McpDetail {
                label: Some("\x1b[33mdocs/lookup · 12 ms\x1b[0m".into()),
                params: "{\"q\":\"hi\"}".into(),
                output: "ok".into(),
            },
            None,
        );
        // Running MCP call is not inspectable until finished.
        chat.progress(Progress::Started {
            edit_ops: None,
            name: "toolbox".into(),
            target: "run docs/search".into(),
        });
        chat.progress(Progress::McpDetail(McpDetail {
            label: None,
            params: "{\"q\":\"running\"}".into(),
            output: String::new(),
        }));
        assert!(detail(&chat.activities[&0].actions[2]).is_none());

        let size = (72, 24);
        let frame = r.render(&mut chat, size);
        let plain = crate::team::strip_ansi(frame);
        assert!(!plain.contains("Called ▸ docs/ping"));
        assert!(plain.contains("Called ▸ docs/lookup"));
        assert!(!frame.contains('⧉'));
        let row = find_row(&r, &chat, activity::Row::Action(1));
        chat.input(format!("\x1b[<35;8;{}M", row + 1).as_bytes());
        let frame = r.render(&mut chat, size);
        assert!(frame.contains("\x1b[68G"));

        // Click row to expand; verify non-compact toolbar, muted label, and both dividers.
        let action_row = find_row(&r, &chat, activity::Row::Action(1));
        assert!(press(&mut r, &mut chat, 8, action_row).is_none());
        let frame = r.render(&mut chat, size);
        let plain = crate::team::strip_ansi(frame);
        assert!(plain.contains("Called ▾ docs/lookup"));
        assert!(plain.contains("Params") && plain.contains("Output"));
        assert!(plain.contains("docs/lookup · 12 ms"));
        assert!(!frame.contains("\x1b[33mdocs/lookup"));
        assert!(plain.contains("├ Params ") && plain.contains("├ Output "));
        assert!(plain.contains("{\"q\":\"hi\"}") && plain.contains("ok"));
        let panel = r.history.inspector.panel.as_ref().unwrap();
        assert!(!panel.compact());
        assert_eq!(panel.rows(), panel.height + 3);
        // Inline copy column is hidden while the MCP panel is open.
        let action_row = find_row(&r, &chat, activity::Row::Action(1));
        assert!(press(&mut r, &mut chat, 68, action_row).is_none());

        // Click row again collapses; Ctrl+O reopens.
        assert!(press(&mut r, &mut chat, 8, action_row).is_none());
        assert!(!r.render(&mut chat, size).contains("╭"));
        chat.input(b"\x0f");
        r.exec_input(&mut chat);
        assert!(r.render(&mut chat, size).contains("├ Params "));

        // Empty params omits Params button and inline copy icon.
        let mut out_only = Chat::default();
        let mut ro = Renderer::default();
        mcp_action(
            &mut out_only,
            "mcp__docs__status",
            "docs/status",
            McpDetail {
                label: None,
                params: String::new(),
                output: "healthy".into(),
            },
            None,
        );
        let collapsed = ro.render(&mut out_only, size);
        assert!(!collapsed.contains("⧉"));
        out_only.input(b"\x0f");
        ro.exec_input(&mut out_only);
        let open = crate::team::strip_ansi(ro.render(&mut out_only, size));
        assert!(!open.contains("Params") && !open.contains("├ Params "));
        assert!(open.contains("Output") && open.contains("├ Output "));
        out_only.input(b"\x07");
        assert!(ro.exec_input(&mut out_only).is_none());
        out_only.input(b"\x12");
        assert_eq!(ro.exec_input(&mut out_only).unwrap().text, "healthy");

        // Empty output omits Output button and still opens on row click.
        let mut params_only = Chat::default();
        let mut rp = Renderer::default();
        mcp_action(
            &mut params_only,
            "toolbox",
            "run docs/touch",
            McpDetail {
                label: Some("docs/touch · 5 ms".into()),
                params: "{\"id\":1}".into(),
                output: String::new(),
            },
            None,
        );
        rp.render(&mut params_only, size);
        let row = find_row(&rp, &params_only, activity::Row::Action(0));
        assert!(press(&mut rp, &mut params_only, 8, row).is_none());
        let open = crate::team::strip_ansi(rp.render(&mut params_only, size));
        assert!(open.contains("Params") && open.contains("├ Params "));
        assert!(!open.contains("Output") && !open.contains("├ Output "));
        params_only.input(b"\x12");
        assert!(rp.exec_input(&mut params_only).is_none());
        params_only.input(b"\x07");
        assert_eq!(rp.exec_input(&mut params_only).unwrap().text, "{\"id\":1}");
    }

    #[test]
    fn mcp_toolbar_labels_adapt_to_width_and_auto_close_below_minimum() {
        let mut chat = Chat::default();
        let mut r = Renderer::default();
        mcp_action(
            &mut chat,
            "mcp__docs__lookup",
            "docs/lookup",
            McpDetail {
                label: Some("docs/lookup · 8 ms".into()),
                params: "{\"q\":\"test\"}".into(),
                output: "result".into(),
            },
            None,
        );
        r.render(&mut chat, (44, 20));
        chat.input(b"\x0f");
        r.exec_input(&mut chat);
        for (cols, chat_cols, first, second) in [
            (44, 40, "Params", "Output"),
            (39, 35, "Params", "Output"),
            (38, 34, "Args", "Out"),
            (29, 25, "Args", "Out"),
            (28, 24, "⧉ P ", "⧉ O "),
            (24, 24, "⧉ P ", "⧉ O "),
            (20, 20, "⧉ P ", "⧉ O "),
        ] {
            let plain = crate::team::strip_ansi(r.render(&mut chat, (cols, 20)));
            assert!(
                plain.contains(first) && plain.contains(second),
                "cols={cols} chat_cols={chat_cols}: {plain}"
            );
            let panel = r.history.inspector.panel.as_ref().unwrap();
            assert_eq!(panel.cols, chat_cols);
            for row in 0..panel.rows() {
                let mut line = String::new();
                panel.draw(
                    &mut line,
                    row,
                    None,
                    shimmer::ShimmerStyle {
                        level: shimmer::ColorLevel::NoColor,
                        ..Default::default()
                    },
                    false,
                    None,
                );
                assert_eq!(crate::team::strip_ansi(&line).width(), chat_cols - 2);
            }
        }
        let narrow = crate::team::strip_ansi(r.render(&mut chat, (19, 20)));
        assert!(!narrow.contains("╭"));
        assert!(r.history.inspector.selected.is_none());
        assert!(r.history.inspector.panel.is_none());
    }

    #[test]
    fn mcp_copy_buttons_and_shortcuts_preserve_exact_payloads() {
        let mut chat = Chat::default();
        let mut r = Renderer::default();
        chat.messages.push(('●', "previous answer".into()));
        let params = "{\n  \"path\": \"src/main.rs\"\n}";
        let output = "\x1b[32m{\n  \"lines\": 42\n}\x1b[0m\n";
        mcp_action(
            &mut chat,
            "toolbox",
            "run docs/read",
            McpDetail {
                label: Some("docs/read · 19 ms".into()),
                params: params.into(),
                output: output.into(),
            },
            None,
        );
        let size = (72, 24);
        r.render(&mut chat, size);
        chat.input(b"\x0f");
        r.exec_input(&mut chat);
        let frame = r.render(&mut chat, size);
        assert!(!frame.contains("\x1b[32m{"));
        let buttons: Vec<(Part, usize, &str)> = r
            .history
            .inspector
            .panel
            .as_ref()
            .unwrap()
            .buttons()
            .collect();
        let gutter = r.viewport.gutter;
        let toolbar_row = find_row(&r, &chat, activity::Row::Panel(1));
        assert_eq!(
            press(&mut r, &mut chat, gutter + buttons[0].1, toolbar_row).as_deref(),
            Some(params)
        );
        assert_eq!(
            press(&mut r, &mut chat, gutter + buttons[1].1, toolbar_row).as_deref(),
            Some(output)
        );
        chat.input(b"\x07");
        assert_eq!(r.exec_input(&mut chat).unwrap().text, params);
        assert!(r.copy_target(&mut chat).is_none());
        chat.input(b"\x12");
        assert_eq!(r.exec_input(&mut chat).unwrap().text, output);
    }

    #[test]
    fn mcp_long_output_scrolls_with_page_keys_and_mouse_wheel() {
        let mut chat = Chat::default();
        let mut r = Renderer::default();
        let output = (0..60).map(|n| format!("item {n}\n")).collect::<String>();
        mcp_action(
            &mut chat,
            "mcp__docs__list",
            "docs/list",
            McpDetail {
                label: Some("docs/list · 1.2s".into()),
                params: "{}".into(),
                output,
            },
            None,
        );
        let size = (72, 30);
        r.render(&mut chat, size);
        chat.input(b"\x0f");
        r.exec_input(&mut chat);
        let frame = crate::team::strip_ansi(r.render(&mut chat, size));
        let (total_lines, height) = {
            let panel = r.history.inspector.panel.as_ref().unwrap();
            (panel.lines.len(), panel.height)
        };
        assert!(total_lines > height);
        assert!(frame.contains(&format!("1–{height} / {total_lines}")));
        assert!(frame.contains('┃'));

        chat.input(b"\x1b[6~");
        r.exec_input(&mut chat);
        let frame = crate::team::strip_ansi(r.render(&mut chat, size));
        assert_eq!(r.history.inspector.panel.as_ref().unwrap().top, height);
        assert!(frame.contains(&format!("{}–{} / {total_lines}", height + 1, height * 2)));

        chat.input(b"\x1b[5~");
        r.exec_input(&mut chat);
        r.render(&mut chat, size);
        assert_eq!(r.history.inspector.panel.as_ref().unwrap().top, 0);

        let body_row = find_row(&r, &chat, activity::Row::Panel(3));
        chat.input(format!("\x1b[<65;8;{}M", body_row + 1).as_bytes());
        r.exec_input(&mut chat);
        r.render(&mut chat, size);
        let scrolled = r.history.inspector.panel.as_ref().unwrap().top;
        assert!(scrolled > 0);

        chat.input(format!("\x1b[<64;8;{}M", body_row + 1).as_bytes());
        r.exec_input(&mut chat);
        r.render(&mut chat, size);
        assert!(r.history.inspector.panel.as_ref().unwrap().top < scrolled);
    }

    #[test]
    fn mcp_eviction_closes_open_inspector_cleanly() {
        let mut chat = Chat::default();
        let mut r = Renderer::default();
        mcp_action(
            &mut chat,
            "mcp__docs__lookup",
            "docs/lookup",
            McpDetail {
                label: Some("docs/lookup · 4 ms".into()),
                params: "{\"q\":\"old\"}".into(),
                output: "value".into(),
            },
            None,
        );
        let size = (72, 24);
        r.render(&mut chat, size);
        chat.input(b"\x0f");
        r.exec_input(&mut chat);
        r.render(&mut chat, size);
        let epoch = r.history.inspector.epoch;
        assert_eq!(r.history.inspector.selected, Some((0, 0)));
        assert!(r.history.inspector.panel.is_some());

        chat.activities.get_mut(&0).unwrap().actions[0].mcp = None;
        let frame = crate::team::strip_ansi(r.render(&mut chat, size));
        assert!(!frame.is_empty());
        assert!(!frame.contains("╭"));
        assert!(!frame.contains("▾") && !frame.contains("▸"));
        assert!(r.history.inspector.selected.is_none());
        assert!(r.history.inspector.panel.is_none());
        assert_eq!(r.history.inspector.rows(0), 0);
        assert!(r.history.inspector.epoch > epoch);

        chat.input(b"\x07");
        assert!(r.exec_input(&mut chat).is_none());
        chat.input(b"\x12");
        assert!(r.exec_input(&mut chat).is_none());
    }

    #[test]
    fn exec_mcp_and_edit_panel_selections_are_bounded_and_preserve_buttons() {
        // 1. Exec panel with command + output across divider (multiline command ensures command renders in box).
        let mut chat = Chat::default();
        command(&mut chat, "echo first\necho second", "out-one\nout-two");
        let mut r = Renderer::default();
        let size = (72, 24);
        r.render(&mut chat, size);
        chat.input(b"\x0f");
        r.exec_input(&mut chat);
        r.render(&mut chat, size);
        let first_body_row = find_row(&r, &chat, activity::Row::Panel(2));
        let last_body_row = find_row(&r, &chat, activity::Row::Panel(6));
        let col_start = r.viewport.gutter + PANEL_INDENT.len() + 3;
        chat.input(
            format!(
                "\x1b[<0;{col_start};{}M\x1b[<32;70;{}M\x1b[<0;70;{}m",
                first_body_row + 1,
                last_body_row + 3,
                last_body_row + 3
            )
            .as_bytes(),
        );
        assert!(r.exec_input(&mut chat).is_none());
        let copied = r.selection_input(&mut chat, false).unwrap();
        assert_eq!(copied, "echo first\necho second\nout-one\nout-two");
        let sel_style = selection::selection_style(r.shimmer_style);
        assert!(r.render(&mut chat, size).contains(sel_style));

        // Toolbar copy button still copies directly and does not trigger selection.
        let toolbar_row = find_row(&r, &chat, activity::Row::Panel(1));
        let btn_col = r.viewport.gutter + size.0 - 2 * r.viewport.gutter - 7;
        chat.input(
            format!(
                "\x1b[<0;{btn_col};{}M\x1b[<0;{btn_col};{}m",
                toolbar_row + 1,
                toolbar_row + 1
            )
            .as_bytes(),
        );
        let btn_copy = r.exec_input(&mut chat).unwrap();
        assert_eq!(btn_copy.text, "out-one\nout-two");
        assert!(r.selection_input(&mut chat, false).is_none());

        // 2. Edit panel diff line aligns one cell left of Line::Text.
        let mut edit_chat = Chat::default();
        let diff = "--- a\n+++ a\n@@ -1 +1 @@\n-old\n+new\n";
        edit_chat.progress(Progress::Started {
            name: "edit".into(),
            target: "a".into(),
            edit_ops: None,
        });
        edit_chat.progress(Progress::EditDiff(diff.into()));
        edit_chat.progress(Progress::Finished {
            error: None,
            name: None,
            target: None,
        });
        let mut er = Renderer::default();
        er.render(&mut edit_chat, size);
        edit_chat.input(b"\x0f");
        er.exec_input(&mut edit_chat);
        er.render(&mut edit_chat, size);
        let added_row = find_row(&er, &edit_chat, activity::Row::Panel(6));
        let diff_col = er.viewport.gutter + PANEL_INDENT.len() + 2;
        edit_chat.input(
            format!(
                "\x1b[<0;{diff_col};{}M\x1b[<32;{};{}M\x1b[<0;{};{}m",
                added_row + 1,
                diff_col + 3,
                added_row + 1,
                diff_col + 3,
                added_row + 1
            )
            .as_bytes(),
        );
        assert!(er.exec_input(&mut edit_chat).is_none());
        assert_eq!(
            er.selection_input(&mut edit_chat, false).as_deref(),
            Some("+new")
        );

        // 3. MCP panel bounded selection.
        let mut mcp_chat = Chat::default();
        mcp_chat.progress(Progress::Started {
            name: "mcp__docs__search".into(),
            target: "docs".into(),
            edit_ops: None,
        });
        mcp_chat.progress(Progress::McpDetail(McpDetail {
            label: Some("Docs Search".into()),
            params: "{\"q\":\"hi\"}".into(),
            output: "ok".into(),
        }));
        mcp_chat.progress(Progress::Finished {
            error: None,
            name: None,
            target: None,
        });
        let mut mr = Renderer::default();
        mr.render(&mut mcp_chat, size);
        mcp_chat.input(b"\x0f");
        mr.exec_input(&mut mcp_chat);
        mr.render(&mut mcp_chat, size);
        let label_row = find_row(&mr, &mcp_chat, activity::Row::Panel(2));
        let mcp_col = mr.viewport.gutter + PANEL_INDENT.len() + 3;
        mcp_chat.input(
            format!(
                "\x1b[<0;{mcp_col};{}M\x1b[<32;70;{}M\x1b[<0;70;{}m",
                label_row + 1,
                label_row + 8,
                label_row + 8
            )
            .as_bytes(),
        );
        assert!(mr.exec_input(&mut mcp_chat).is_none());
        assert_eq!(
            mr.selection_input(&mut mcp_chat, false).as_deref(),
            Some("Docs Search\n{\"q\":\"hi\"}\nok")
        );
    }
}
