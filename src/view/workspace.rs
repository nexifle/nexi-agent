#[path = "workspace/background.rs"]
mod background;
use super::{ACCENT, RESET, pending_actions, selection, shimmer};
use crate::chat::workspace::{Hit, Layout, Page, Pointer, Tab, Workspace};
use crate::chat::{Action, ActionState, Chat, clean};
use crate::team::{AgentView, Status, tree_order};
use crate::wizard::fit;
pub(super) use background::{BackgroundSelectionCache, BackgroundSelectionContext, has_margins};
use std::{
    collections::{HashMap, HashSet},
    fmt::Write,
};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

const FAINT: &str = "\x1b[22;2;39m";
const NORMAL: &str = "\x1b[22;39m";
const BOLD: &str = "\x1b[22;1;39m";
const BOLD_ACCENT: &str = "\x1b[22;1;33m";
const SELECTED: &str = "\x1b[7m";
const SIDEBAR_ICON: &str = "[|]";
const BRAND: &str = " NEXI ";
const BRAND_INSET: usize = 2;
/// Deepest tree level the sidebar guide renders before it falls back to the
/// innermost columns, keeping agent names readable in a narrow panel.
const MAX_TREE_DEPTH: usize = 8;

struct Colors {
    surface: String,
    rule: String,
    brand: &'static str,
    accent: &'static str,
    title: &'static str,
    good: &'static str,
    warn: &'static str,
    bad: &'static str,
}

impl Colors {
    fn new(style: shimmer::ShimmerStyle, background: Option<[u8; 3]>) -> Self {
        if style.level == shimmer::ColorLevel::NoColor {
            return Self {
                surface: RESET.into(),
                rule: FAINT.into(),
                brand: "\x1b[1;7m",
                accent: BOLD,
                title: BOLD,
                good: BOLD,
                warn: BOLD,
                bad: BOLD,
            };
        }
        let (surface, rule) =
            if let (shimmer::ColorLevel::TrueColor, Some(rgb)) = (style.level, background) {
                let tint = if style.light { 0 } else { 255 };
                let blend = |amount: u16| {
                    rgb.map(|channel| ((100 - amount) * u16::from(channel) + amount * tint) / 100)
                };
                let [r, g, b] = blend(6);
                let [rr, rg, rb] = blend(19);
                (
                    format!("\x1b[0;48;2;{r};{g};{b}m"),
                    format!("\x1b[22;38;2;{rr};{rg};{rb}m"),
                )
            } else {
                (RESET.into(), FAINT.into())
            };
        Self {
            surface,
            rule,
            brand: "\x1b[1;33;7m",
            accent: BOLD_ACCENT,
            title: "\x1b[22;1;34m",
            good: "\x1b[22;32m",
            warn: ACCENT,
            bad: "\x1b[22;31m",
        }
    }
}

struct Line<'a> {
    text: String,
    surface: &'a str,
    width: usize,
    used: usize,
}

impl<'a> Line<'a> {
    fn new(surface: &'a str, width: usize) -> Self {
        Self {
            text: surface.into(),
            surface,
            width,
            used: 0,
        }
    }

    fn at(&mut self, col: usize) {
        let padding = col.min(self.width).saturating_sub(self.used);
        self.text.extend(std::iter::repeat_n(' ', padding));
        self.used += padding;
    }

    fn put(&mut self, style: &str, text: &str, width: usize) {
        let text = fit(text, width.min(self.width - self.used));
        self.used += text.width();
        write!(self.text, "{style}{text}{}", self.surface).unwrap();
    }

    fn put_selected(
        &mut self,
        style: &str,
        text: &str,
        width: usize,
        sel: Option<(std::ops::Range<usize>, &str)>,
    ) {
        let fitted = fit(text, width.min(self.width - self.used));
        self.used += fitted.width();
        if let Some((range, sel_style)) = sel {
            selection::draw_selected_plain(
                &mut self.text,
                &fitted,
                style,
                self.surface,
                Some(range),
                sel_style,
            );
            self.text.push_str(self.surface);
        } else {
            write!(self.text, "{style}{fitted}{}", self.surface).unwrap();
        }
    }

    fn right(&mut self, style: &str, text: &str, padding: usize) {
        let end = self.width.saturating_sub(padding);
        self.at(end.saturating_sub(text.width()));
        self.put(style, text, end.saturating_sub(self.used));
    }

    fn finish(mut self) -> String {
        self.at(self.width);
        self.text.push_str(RESET);
        self.text
    }
}

fn label(raw: &str) -> String {
    raw.chars()
        .map(|c| match c {
            '\t' => ' ',
            '\n' | '\r' => ' ',
            c if c.is_control() => '�',
            c => c,
        })
        .collect()
}

fn header_status(chat: &Chat, elapsed: u64, width: usize) -> String {
    if chat.waiting || chat.retry.is_some() {
        let state = if chat.retry.is_some() {
            "Retrying"
        } else {
            "Running"
        };
        let clock = format!("{:02}:{:02}", elapsed / 60, elapsed % 60);
        [format!("● {state} {clock}"), format!("● {clock}"), clock]
            .into_iter()
            .find(|text| text.width() <= width)
            .unwrap_or_default()
    } else if "○ Idle".width() <= width {
        "○ Idle".into()
    } else {
        String::new()
    }
}

fn header(chat: &Chat, pane: &mut Workspace, colors: &Colors) -> String {
    let Layout {
        cols,
        chat_cols,
        panel,
        ..
    } = pane.layout;
    let split = panel && chat_cols > 0;
    let wide = cols >= 120;
    if panel && !split {
        return Panel::heading(chat, pane, colors);
    }
    let width = if split { chat_cols } else { cols };
    let mut line = Line::new(&colors.surface, width);
    line.at(BRAND_INSET);
    line.put(colors.brand, BRAND, BRAND.width());
    pane.hits.push(Pointer {
        row: 0,
        span: BRAND_INSET + 1..line.used + 1,
        hit: Hit::Toggle,
    });
    if cols < 19 {
        return line.finish();
    }
    let (project, branch) = pane
        .snapshot
        .as_ref()
        .map_or((pane.project.as_str(), None), |snapshot| {
            (snapshot.project.as_str(), snapshot.branch.as_deref())
        });
    line.at(line.used + 2);
    let project = label(project);
    let branch = branch.map(|branch| format!(" / {}", label(branch)));
    let project_end = line.used + project.width();
    let breadcrumb_end = project_end + branch.as_deref().map_or(0, UnicodeWidthStr::width);
    let right_edge = width - 2;
    let icon_width = SIDEBAR_ICON.width();
    let active = chat.waiting || chat.retry.is_some();
    let status_room = if split {
        0
    } else if wide {
        right_edge - line.used - 2
    } else {
        let room = right_edge.saturating_sub(breadcrumb_end + 2);
        let compact_clock = right_edge.saturating_sub(project_end + 2).min(7);
        if active {
            room.max(compact_clock)
        } else {
            room
        }
    };
    let status = header_status(chat, pane.elapsed, status_room);
    let status_space = if status.is_empty() {
        0
    } else {
        status.width() + 2
    };
    let show_icon = !wide && right_edge >= breadcrumb_end + status_space + icon_width + 2;
    let icon_start = show_icon.then(|| right_edge - icon_width);
    let right_content_end = icon_start.map_or(right_edge, |start| start - 2);
    let context_end = right_content_end - status_space;
    line.put(BOLD, &project, context_end.saturating_sub(line.used));
    if let Some(branch) = branch
        && context_end.saturating_sub(line.used) >= branch.width()
    {
        line.put(FAINT, &branch, branch.width());
    }
    const TITLE_SEPARATOR: &str = "   ›   ";
    let title_room = context_end.saturating_sub(line.used + TITLE_SEPARATOR.width());
    if title_room >= 4 {
        let title = chat.workspace_title();
        if !title.is_empty() {
            line.put(FAINT, TITLE_SEPARATOR, TITLE_SEPARATOR.width());
            line.put(NORMAL, &title, title_room);
        }
    }

    if !status.is_empty() {
        let start = right_content_end - status.width();
        line.at(start);
        line.put(
            if active { colors.accent } else { FAINT },
            &status,
            status.width(),
        );
        if wide {
            pane.hits.push(Pointer {
                row: 0,
                span: start + 1..right_content_end + 1,
                hit: Hit::Visibility,
            });
        }
    }
    if let Some(start) = icon_start {
        line.at(start);
        line.put(
            if pane.focused { colors.accent } else { FAINT },
            SIDEBAR_ICON,
            icon_width,
        );
        pane.hits.push(Pointer {
            row: 0,
            span: start + 1..start + icon_width + 1,
            hit: Hit::Visibility,
        });
    }
    let mut result = line.finish();
    if split {
        result.push_str(&Panel::heading(chat, pane, colors));
    }
    result
}

struct Panel<'a> {
    lines: Vec<Option<String>>,
    colors: &'a Colors,
    width: usize,
    origin: usize,
}

impl<'a> Panel<'a> {
    fn new(layout: Layout, colors: &'a Colors) -> Self {
        Self {
            lines: vec![None; layout.rows],
            colors,
            width: layout.cols - layout.chat_cols,
            origin: layout.chat_cols + 1,
        }
    }

    fn line(&self) -> Line<'a> {
        Self::indented_line(self.colors, self.width, self.origin > 1)
    }

    fn indented_line(colors: &'a Colors, width: usize, split: bool) -> Line<'a> {
        let mut line = Line::new(&colors.surface, width);
        if colors.surface == RESET && split {
            line.put(FAINT, "│", 1);
        }
        line.at(if width < 18 { 1 } else { 2 });
        line
    }

    fn heading(chat: &Chat, pane: &mut Workspace, colors: &'a Colors) -> String {
        let Layout {
            cols, chat_cols, ..
        } = pane.layout;
        let width = cols - chat_cols;
        let mut line = Self::indented_line(colors, width, chat_cols > 0);
        let title_start = line.used;
        let right = width.saturating_sub(2);
        let status = header_status(chat, pane.elapsed, right.saturating_sub(line.used + 11));
        let status_space = if status.is_empty() {
            0
        } else {
            status.width() + 2
        };
        line.put(
            BOLD,
            "Workspace",
            right.saturating_sub(line.used + status_space),
        );
        let span = if status.is_empty() {
            chat_cols + title_start + 1..chat_cols + line.used + 1
        } else {
            let color = if chat.waiting || chat.retry.is_some() {
                colors.accent
            } else {
                FAINT
            };
            let start = right - status.width();
            line.right(color, &status, 2);
            chat_cols + start + 1..cols - 1
        };
        pane.hits.push(Pointer {
            row: 0,
            span,
            hit: Hit::Visibility,
        });
        line.finish()
    }

    fn put(&mut self, row: usize, line: Line<'a>) {
        if let Some(slot) = self.lines.get_mut(row) {
            *slot = Some(line.finish());
        }
    }

    fn text(&mut self, row: usize, style: &str, text: &str) {
        let mut line = self.line();
        line.put(style, text, self.width.saturating_sub(line.used + 2));
        self.put(row, line);
    }

    fn hit(&self, row: usize, hit: Hit) -> Pointer {
        Pointer {
            row,
            span: self.origin..self.origin + self.width,
            hit,
        }
    }

    fn tabs(&mut self, row: usize, pane: &mut Workspace, agents: usize) {
        let mut line = self.line();
        let mut underline = self.line();
        let left = line.used;
        let available = self.width.saturating_sub(left + 2);
        let right = left + available;
        let mut selected_span = left..left;
        let names = [
            "Activity".to_string(),
            pane.snapshot
                .as_ref()
                .and_then(|snapshot| snapshot.file_count)
                .map_or_else(|| "Files".into(), |count| format!("Files {count}")),
            format!("Agents {agents}"),
        ];
        for (index, (tab, text)) in Tab::ALL.into_iter().zip(names).enumerate() {
            let start = left + available * index / 3;
            let end = left + available * (index + 1) / 3;
            let text = fit(&text, end.saturating_sub(start + usize::from(index < 2)));
            let width = text.width();
            let label_start = match index {
                0 => start,
                1 => start + (end - start - width) / 2,
                _ => end - width,
            };
            line.at(label_start);
            let selected = pane.tab == tab;
            line.put(
                if selected { self.colors.accent } else { FAINT },
                &text,
                width,
            );
            if selected {
                selected_span = label_start..label_start + width;
            }
            pane.hits.push(Pointer {
                row,
                span: self.origin + start..self.origin + end,
                hit: Hit::Tab(tab),
            });
        }
        for (style, width) in [
            (self.colors.rule.as_str(), selected_span.start - left),
            (self.colors.accent, selected_span.len()),
            (self.colors.rule.as_str(), right - selected_span.end),
        ] {
            if width > 0 {
                underline.put(style, &"─".repeat(width), width);
            }
        }
        self.put(row, line);
        self.put(row + 1, underline);
    }

    fn separator(&mut self, row: usize, start: usize, end: usize) {
        let mut line = self.line();
        line.at(start);
        line.put(
            FAINT,
            &"─".repeat(end.saturating_sub(start)),
            end.saturating_sub(start),
        );
        self.put(row, line);
    }

    fn activity(&mut self, chat: &Chat, pane: &mut Workspace, top: usize, bottom: usize) {
        let limit = 60;
        let pending = pending_actions(&chat.pending_calls);
        let actions: Vec<_> = pending
            .iter()
            .rev()
            .chain(
                chat.activities
                    .values()
                    .rev()
                    .flat_map(|group| group.actions.iter().rev()),
            )
            .take(limit)
            .collect();
        pane.activity_page = Page {
            total: actions.len(),
            visible: bottom.saturating_sub(top),
        };
        pane.activity_top = pane
            .activity_top
            .min(actions.len().saturating_sub(pane.activity_page.visible));
        if top >= bottom {
            return;
        }
        if actions.is_empty() {
            self.text(top, BOLD, "No activity yet");
            if top + 1 < bottom {
                self.text(top + 1, FAINT, "Tool calls and results will appear here.");
            }
        }
        for (row, action) in (top..bottom).zip(actions.into_iter().skip(pane.activity_top)) {
            let (icon, color) = match &action.state {
                ActionState::Running => ("●", self.colors.accent),
                ActionState::Succeeded => ("✓", self.colors.good),
                ActionState::Failed(_) => ("×", self.colors.bad),
            };
            let mut line = self.line();
            let name = action_label(action);
            line.put(color, icon, 1);
            line.at(line.used + 1);
            let space = self.width.saturating_sub(line.used + 2);
            let time = action
                .at_ms
                .filter(|_| space >= 19)
                .and_then(chrono::DateTime::from_timestamp_millis)
                .map(|date| {
                    date.with_timezone(&chrono::Local)
                        .format("%H:%M:%S")
                        .to_string()
                });
            let time_space = time.as_ref().map_or(0, |time| time.width() + 2);
            line.put(NORMAL, &name, space.saturating_sub(time_space));
            if let Some(time) = time {
                line.right(FAINT, &time, 2);
            }
            self.put(row, line);
        }
    }

    fn files(&mut self, pane: &mut Workspace, top: usize, bottom: usize) {
        let files = pane
            .snapshot
            .as_ref()
            .map_or(&[][..], |snapshot| snapshot.files.as_slice());
        self.text(top, BOLD, "Working tree");
        if files.is_empty() {
            let summary = match &pane.snapshot {
                None => "Loading Git status…",
                Some(snapshot) if snapshot.error => "Could not read Git status",
                Some(snapshot) if snapshot.root.is_none() => "Outside a Git working tree",
                Some(snapshot) if !snapshot.files_loaded => "Loading Git status…",
                Some(_) => "No changed files",
            };
            self.text(top + 1, FAINT, summary);
            return;
        }
        let mut heading = self.line();
        heading.put(BOLD, "Working tree", self.width.saturating_sub(3));
        let (added, removed) = files.iter().fold((0usize, 0usize), |(a, r), file| {
            (
                a.saturating_add(file.stats.added),
                r.saturating_add(file.stats.removed),
            )
        });
        let incomplete = files
            .iter()
            .any(|file| file.stats.unknown || file.stats.partial);
        let suffix = if incomplete { " …" } else { "" };
        heading.right(
            self.colors.accent,
            &format!("+{added}  −{removed}{suffix}"),
            2,
        );
        self.put(top, heading);
        let visible = (bottom.saturating_sub(top + 4) / 2).clamp(1, 8);
        let count = files.len();
        let first = pane.selected_file.saturating_sub(visible - 1);
        for (index, file) in files.iter().enumerate().skip(first).take(visible) {
            let row = top + 2 + index - first;
            if row >= bottom {
                break;
            }
            let mut line = self.line();
            let selected = pane.selected_file == index;
            let stats = if file.stats.binary {
                "Binary".into()
            } else if file.stats.partial {
                "Large file".into()
            } else if file.stats.unknown {
                "…".into()
            } else {
                format!("+{} −{}", file.stats.added, file.stats.removed)
            };
            let name_style = if selected { SELECTED } else { NORMAL };
            let file_style = match file.state {
                'A' => self.colors.good,
                'D' | 'U' => self.colors.bad,
                _ => self.colors.warn,
            };
            line.put(file_style, &file.state.to_string(), 1);
            line.at(line.used + 1);
            let space = self.width.saturating_sub(line.used + stats.width() + 3);
            line.put(name_style, &label(&file.path.to_string_lossy()), space);
            line.right(FAINT, &stats, 2);
            self.put(row, line);
            pane.hits.push(self.hit(row, Hit::File(index)));
        }
        pane.file_page = Page {
            total: count,
            visible,
        };
        let preview = top + 3 + count.min(visible);
        if preview < bottom {
            self.separator(preview - 1, 2, self.width.saturating_sub(2));
            self.diff(pane, preview, bottom, false);
        }
    }

    fn agents(&mut self, pane: &mut Workspace, roster: &[RosterEntry], top: usize, bottom: usize) {
        let active = roster
            .iter()
            .filter(|entry| matches!(entry.status, Status::Running | Status::Waiting))
            .count();
        self.text(
            top,
            BOLD,
            &format!("{active} active · {} total", roster.len()),
        );
        if roster.is_empty() {
            self.text(top + 1, FAINT, "No agents");
        }
        let visible = bottom.saturating_sub(top + 1);
        // Keep visible rows stationary between mouse press and release.
        let first = pane
            .agent_top
            .min(pane.selected_agent)
            .max(
                pane.selected_agent
                    .saturating_sub(visible.saturating_sub(1)),
            )
            .min(roster.len().saturating_sub(visible));
        pane.agent_top = first;
        for (index, entry) in roster.iter().enumerate().skip(first).take(visible) {
            let (state, color) = match entry.status {
                Status::Running => ("Running", self.colors.warn),
                Status::Waiting => ("Waiting", self.colors.warn),
                Status::Idle => ("Idle", FAINT),
                Status::Failed => ("Failed", self.colors.bad),
                Status::Stopped => ("Stopped", FAINT),
            };
            let mut line = self.line();
            let glyph = entry.glyph.width();
            let space = self
                .width
                .saturating_sub(line.used + glyph + state.width() + 3);
            if glyph > 0 {
                // Tree guides stay dim and unhighlighted so the selection only
                // covers the agent name.
                line.put(FAINT, &entry.glyph, glyph);
            }
            line.put(
                if index == pane.selected_agent {
                    SELECTED
                } else {
                    NORMAL
                },
                &entry.name,
                space,
            );
            line.right(color, state, 2);
            let row = top + 1 + index - first;
            self.put(row, line);
            pane.hits.push(self.hit(row, Hit::Agent(index)));
        }
        pane.agent_page = Page {
            visible,
            total: roster.len(),
        };
    }

    fn diff(&mut self, pane: &mut Workspace, top: usize, bottom: usize, full: bool) {
        let Some(file) = pane.selected() else {
            return;
        };
        let filename = label(&file.path.to_string_lossy());
        let mut title = self.line();
        title.put(self.colors.title, &filename, self.width.saturating_sub(4));
        self.put(top, title);
        if !full {
            pane.hits.push(self.hit(top, Hit::Diff));
        }
        let start = top + 2;
        let visible = bottom.saturating_sub(start);
        let diff = pane.diff_result();
        let mut page = Page { total: 0, visible };
        if let Some(Some(diff)) = diff {
            let lines = diff.text.lines();
            let mut lines = lines
                .skip_while(|line| {
                    !full
                        && (line.starts_with("diff --git ")
                            || line.starts_with("index ")
                            || line.starts_with("--- ")
                            || line.starts_with("+++ "))
                })
                .peekable();
            let notice = "Diff exceeds the display limit";
            if full {
                page.total = lines.clone().count() + usize::from(diff.truncated);
            }
            if lines.peek().is_none() && !diff.truncated {
                self.text(start, FAINT, "No text changes");
            }
            let first = if full {
                pane.diff_top.min(page.total.saturating_sub(visible))
            } else {
                0
            };
            for (row, text) in
                (start..bottom).zip(lines.chain(diff.truncated.then_some(notice)).skip(first))
            {
                let mut line = self.line();
                let color = match text.as_bytes().first() {
                    Some(b'+') => self.colors.good,
                    Some(b'-') => self.colors.bad,
                    Some(b'@') => FAINT,
                    _ => NORMAL,
                };
                let text = clean(text);
                let left = if full { pane.diff_left } else { 0 };
                let text = skip_cells(&text, left);
                line.put(color, text, self.width.saturating_sub(3));
                self.put(row, line);
            }
        } else {
            self.text(
                start,
                FAINT,
                if diff.is_none() {
                    "Loading diff…"
                } else {
                    "Could not read diff"
                },
            );
        }
        if full {
            pane.diff_page = page;
            pane.diff_top = pane.diff_top.min(page.total.saturating_sub(page.visible));
        }
    }

    fn finish(mut self) -> Vec<String> {
        let blank = self.line().finish();
        self.lines
            .drain(..)
            .map(|line| line.unwrap_or_else(|| blank.clone()))
            .collect()
    }
}

fn action_label(action: &Action) -> String {
    if action.name == "exec" && !action.target.is_empty() {
        return label(crate::commands::command_preview(&action.target));
    }
    let name = match action.name.as_str() {
        "" => "Preparing tool",
        "exec" => "Run",
        "read" | "read_image" => "Read",
        "edit" => "Edit",
        "write" => "Write",
        "list_memory" => "List memory",
        "read_memory" => "Read memory",
        "write_memory" => "Write memory",
        "edit_memory" => "Edit memory",
        "delete_memory" => "Delete memory",
        name => name,
    };
    let target = &action.target;
    if let Some(ops) = &action.edit_ops {
        return format!("{} ({}) {}", label(name), label(ops), label(target));
    }
    if target.is_empty() {
        label(name)
    } else {
        format!("{} {}", label(name), label(target))
    }
}

fn skip_cells(text: &str, cells: usize) -> &str {
    let mut used = 0;
    for (offset, cluster) in text.grapheme_indices(true) {
        if used >= cells {
            return &text[offset..];
        }
        used += cluster.width();
    }
    ""
}

/// One agent row of the sidebar roster: the tree guide drawn before `name`
/// keeps branches connected and never joins the selection highlight.
struct RosterEntry {
    id: usize,
    glyph: String,
    name: String,
    status: Status,
}

fn roster(chat: &Chat, pane: &mut Workspace) -> Vec<RosterEntry> {
    let Some(team) = &chat.team else {
        pane.agent_ids.clear();
        return Vec::new();
    };
    let agents = team.snapshot(usize::MAX);
    let mut roster: Vec<RosterEntry> = Vec::new();
    if let Some(root) = agents.first() {
        let state = if chat.waiting {
            root.status
        } else {
            Status::Idle
        };
        roster.push(RosterEntry {
            id: 0,
            glyph: String::new(),
            name: label(&root.name),
            status: state,
        });
    }
    let order = tree_order(&agents);
    for ((id, _), glyph) in order.iter().zip(tree_glyphs(&agents, &order)) {
        roster.push(RosterEntry {
            id: *id,
            glyph,
            name: label(&agents[*id].name),
            status: agents[*id].status,
        });
    }
    let selected = pane.agent_ids.get(pane.selected_agent);
    pane.selected_agent = roster
        .iter()
        .position(|entry| Some(&entry.id) == selected)
        .unwrap_or(0);
    pane.agent_ids = roster.iter().map(|entry| entry.id).collect();
    roster
}

/// Tree guides for `order`, one per entry, in DFS preorder.
///
/// Ancestors that still have a sibling below keep a vertical guide and every
/// node uses `├` until its parent runs out of children, so stacked rows join
/// into one continuous branch instead of separate `└` corners.
fn tree_glyphs(agents: &[AgentView], order: &[(usize, usize)]) -> Vec<String> {
    // `continues[i]` is true when the node at `order[i]` has a later sibling.
    let mut continues = vec![false; order.len()];
    let mut seen: HashSet<usize> = HashSet::new();
    for (index, &(id, _)) in order.iter().enumerate().rev() {
        // Rootless rows have no parent to continue under, so each one closes
        // its own branch.
        if let Some(parent) = agents.get(id).and_then(|agent| agent.parent)
            && !seen.insert(parent)
        {
            continues[index] = true;
        }
    }
    let positions: HashMap<usize, usize> = order
        .iter()
        .enumerate()
        .map(|(index, &(id, _))| (id, index))
        .collect();
    order
        .iter()
        .enumerate()
        .map(|(index, &(id, depth))| {
            // Deeper trees keep the innermost levels so the name stays readable.
            let depth = depth.min(MAX_TREE_DEPTH);
            let mut chain = Vec::new();
            let mut parent = agents.get(id).and_then(|agent| agent.parent);
            while let Some(current) = parent {
                // Stop at the root, at malformed links and at cycles.
                if current == 0
                    || current >= agents.len()
                    || current == id
                    || chain.contains(&current)
                {
                    break;
                }
                chain.push(current);
                parent = agents[current].parent;
            }
            chain.reverse();
            let mut glyph = "  ".repeat(depth.saturating_sub(chain.len()));
            for ancestor in chain.iter().skip(chain.len().saturating_sub(depth)) {
                let open = positions.get(ancestor).is_some_and(|&at| continues[at]);
                glyph.push_str(if open { "│ " } else { "  " });
            }
            glyph.push_str(if continues[index] { "├ " } else { "└ " });
            glyph
        })
        .collect()
}

pub(super) fn rows(
    chat: &Chat,
    pane: &mut Workspace,
    style: shimmer::ShimmerStyle,
    background: Option<[u8; 3]>,
    backdrop: &[String],
    sel: BackgroundSelectionContext<'_>,
) -> Vec<String> {
    let layout = pane.layout;
    pane.hits.clear();
    let colors = Colors::new(style, background);
    let mut commands = Vec::new();
    if layout.panel && pane.tab == Tab::Activity {
        commands = chat.command_registry.list(crate::team::ROOT_NAME);
        commands.reverse();
        commands.sort_by_key(|info| info.status != crate::commands::Status::Running);
        pane.background.sync(&commands);
        if pane.background.detail.is_some() {
            return background::detail(
                chat,
                pane,
                &commands[pane.background.selected],
                style,
                backdrop,
                sel,
            );
        }
    }
    let header = header(chat, pane, &colors);
    if !layout.panel {
        return vec![header];
    }
    let mut panel = Panel::new(layout, &colors);
    let hint = layout.rows - 1;
    if pane.diff_open {
        panel.diff(pane, layout.header + 1, hint, true);
        panel.text(hint, FAINT, "↑↓ scroll   ←→ pan   Esc back");
        pane.hits.push(panel.hit(hint, Hit::Back));
    } else {
        let tab_row = layout.header + 1;
        panel.tabs(
            tab_row,
            pane,
            chat.team.as_ref().map_or(0, |team| team.count() + 1),
        );
        let body = tab_row + if layout.rows >= 11 { 3 } else { 2 };
        if body < hint {
            match pane.tab {
                Tab::Activity => {
                    let bottom = panel.commands(pane, &commands, body, hint, style);
                    panel.activity(chat, pane, body, bottom);
                }
                Tab::Files => panel.files(pane, body, hint),
                Tab::Agents => {
                    let roster = roster(chat, pane);
                    panel.agents(pane, &roster, body, hint);
                }
            }
        }
        let text = match (pane.focused, pane.tab) {
            (true, Tab::Activity) if !commands.is_empty() => "↑↓ select · Enter view · X stop",
            (false, _) => "Ctrl+X focus workspace",
            (true, Tab::Files) => "Enter full diff   Esc chat",
            (true, Tab::Agents) => "↑↓ select · Enter/click open",
            (true, Tab::Activity) => "←→ tabs   Esc chat",
        };
        if let Some(id) = &pane.background.confirming {
            panel.text(hint, colors.warn, &format!("Force stop {id}? [y/N]"));
        } else {
            panel.text(hint, FAINT, text);
        }
        pane.hits
            .push(panel.hit(hint, if pane.focused { Hit::Back } else { Hit::Toggle }));
    }
    panel.lines[0] = Some(header);
    panel.finish()
}

#[derive(Default)]
pub(super) struct Frame {
    pub frame: String,
    pub layout: Layout,
    pub background: Option<[u8; 3]>,
    previous: Vec<String>,
    pub backdrop: Vec<String>,
    cursor: Option<(usize, usize)>,
}

// Pad or clip to an exact terminal column, including when it splits a wide glyph.
fn fit_cells(line: &mut String, width: usize) {
    let mut used = line.width();
    if used > width {
        used = 0;
        for (i, g) in line.grapheme_indices(true) {
            if used + g.width() > width {
                line.truncate(i);
                break;
            }
            used += g.width();
        }
    }
    line.extend(std::iter::repeat_n(' ', width - used));
}

impl Frame {
    pub fn capture(&mut self, layout: Layout, inner: &str, rows: Option<&[String]>) {
        let mut snapshot = Self {
            layout,
            backdrop: vec![String::new(); layout.rows],
            ..Default::default()
        };
        snapshot.write_chat(inner, &mut vec![false; layout.rows]);
        let rows = rows.unwrap_or(&self.previous);
        for (row, (line, panel)) in snapshot.backdrop.iter_mut().zip(rows).enumerate() {
            if row > 0 {
                fit_cells(line, layout.chat_cols);
            }
            line.push_str(&crate::team::strip_ansi(panel));
        }
        self.backdrop = snapshot.backdrop;
    }

    pub fn draw(&mut self, inner: &str, rows: Vec<String>, reset: bool, focused: bool) {
        let layout = self.layout;
        self.frame.clear();
        let mut dirty = vec![reset; layout.rows];
        if reset {
            self.cursor = None;
        }
        if layout.chat_cols == 0 && reset {
            self.frame.push_str("\x1b[?25l\x1b[0m\x1b[H\x1b[2J");
        }
        if !inner.is_empty() {
            self.cursor = None;
            self.write_chat(inner, &mut dirty);
        }
        for (row, text) in rows.iter().enumerate() {
            if dirty[row] || self.previous.get(row) != Some(text) {
                if self.frame.is_empty() {
                    self.frame.push_str("\x1b[?25l");
                }
                let col = if row == 0 { 1 } else { layout.chat_cols + 1 };
                write!(self.frame, "\x1b[{};{col}H{text}", row + 1).unwrap();
            }
        }
        if !focused
            && !self.frame.is_empty()
            && let Some((row, col)) = self.cursor
        {
            write!(self.frame, "\x1b[{row};{col}H\x1b[?25h").unwrap();
        }
        self.previous = rows;
    }

    // The inner view lays out its rows from 1 and may erase to the right edge.
    // Translate its cursor and scroll margins and repaint affected sidebar rows.
    fn write_chat(&mut self, mut inner: &str, dirty: &mut [bool]) {
        let layout = self.layout;
        let cursor_visible = inner.ends_with("\x1b[?25h");
        if cursor_visible {
            inner = inner.strip_suffix("\x1b[?25h").unwrap();
        }
        let mut row: usize = 0;
        let mut col: usize = 1;
        while let Some((text, escape)) = inner.split_once('\x1b') {
            self.frame.push_str(text);
            if layout.panel && !text.is_empty() {
                if let Some(line) = self.backdrop.get_mut(row.wrapping_sub(1)) {
                    // Repainting at an earlier cursor position overwrites cells;
                    // it must not shift the remaining text or the sidebar.
                    let start = col.saturating_sub(1);
                    let end = start + text.width();
                    let suffix = if end < line.width() {
                        Some((line.width(), skip_cells(line, end).to_owned()))
                    } else {
                        None
                    };
                    fit_cells(line, start);
                    line.push_str(text);
                    if let Some((width, tail)) = suffix {
                        fit_cells(line, width - tail.width());
                        line.push_str(&tail);
                    }
                }
                col += text.width();
            }
            if let Some(osc) = escape.strip_prefix(']')
                && let Some((payload, rest)) = osc.split_once("\x1b\\")
            {
                write!(self.frame, "\x1b]{payload}\x1b\\").unwrap();
                inner = rest;
                continue;
            }
            let Some((sequence, end, rest)) = csi(escape) else {
                self.frame.push('\x1b');
                inner = escape;
                continue;
            };
            inner = rest;
            match end {
                'H' => {
                    if sequence.is_empty() {
                        self.frame.push_str("\x1b[H");
                    } else if let Some((r, c)) = coordinates(sequence) {
                        row = r + layout.header;
                        col = c;
                        write!(self.frame, "\x1b[{row};{col}H").unwrap();
                    }
                }
                'G' => {
                    if let Ok(next) = sequence.parse::<usize>() {
                        col = next;
                    }
                    write!(self.frame, "\x1b[{sequence}G").unwrap();
                }
                'J' if sequence == "2" => {
                    dirty.fill(true);
                    self.backdrop.iter_mut().for_each(String::clear);
                    self.frame.push_str("\x1b[2J");
                }
                'K' if sequence.is_empty() && layout.panel => {
                    if let Some(line) = self.backdrop.get_mut(row.wrapping_sub(1)) {
                        fit_cells(line, col.saturating_sub(1));
                    }
                    if col <= layout.chat_cols {
                        write!(self.frame, "\x1b[{}X", layout.chat_cols - col + 1).unwrap();
                    }
                }
                'r' if !sequence.is_empty() => {
                    if let Some((first, last)) = coordinates(sequence) {
                        let first = first + layout.header;
                        let last = last + layout.header;
                        if layout.panel
                            && let Some(rows) = dirty.get_mut(first - 1..last)
                        {
                            rows.fill(true);
                        }
                        write!(self.frame, "\x1b[{first};{last}r").unwrap();
                    }
                }
                _ => write!(self.frame, "\x1b[{sequence}{end}").unwrap(),
            }
        }
        self.frame.push_str(inner);
        if cursor_visible {
            self.cursor = Some((row, col));
        }
    }
}

fn coordinates(value: &str) -> Option<(usize, usize)> {
    let (row, col) = value.split_once(';')?;
    Some((row.parse().ok()?, col.parse().ok()?))
}

fn csi(value: &str) -> Option<(&str, char, &str)> {
    let value = value.strip_prefix('[')?;
    let (index, end) = value
        .char_indices()
        .find(|&(_, ch)| !matches!(ch, '\x20'..='\x3f'))?;
    matches!(end, '\x40'..='\x7e').then(|| (&value[..index], end, &value[index + 1..]))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::view::Renderer;
    use std::path::PathBuf;

    fn setup() -> (Chat, Renderer) {
        let mut chat = Chat::default();
        chat.workspace = Some(Workspace::new(PathBuf::from("/work/nexi")));
        (chat, Renderer::default())
    }

    #[test]
    fn backdrop_keeps_the_last_sidebar_at_its_exact_column_after_chat_repaints() {
        let layout = Layout {
            cols: 18,
            rows: 3,
            header: 1,
            chat_cols: 8,
            panel: true,
        };
        let mut frame = Frame {
            previous: vec![
                "header".into(),
                "\x1b[32mtimed out \x1b[0m".into(),
                "completed ".into(),
            ],
            ..Default::default()
        };
        frame.capture(
            layout,
            "\x1b[1;1H12345678\x1b[1;1Hagain\x1b[2;1H1234567界\x1b[0m",
            None,
        );
        assert_eq!(frame.backdrop[1], "again678timed out ");
        assert_eq!(frame.backdrop[2], "1234567 completed ");
    }

    #[test]
    fn narrow_header_prioritizes_the_project_over_optional_fields() {
        let chat = Chat::default();
        let project = "nexi-agent-project";
        let mut pane = Workspace::new(PathBuf::from(project));
        pane.snapshot = Some(crate::chat::workspace::Snapshot {
            project: project.into(),
            branch: Some("feature/header".into()),
            root: Some(PathBuf::from(project)),
            files: Vec::new(),
            file_count: None,
            files_loaded: false,
            error: false,
        });
        let colors = Colors::new(shimmer::ShimmerStyle::default(), None);
        for cols in 31..=60 {
            pane.layout = pane.layout((cols, 18));
            let line = crate::team::strip_ansi(&header(&chat, &mut pane, &colors));
            assert!(line.contains(project), "{cols} columns: {line}");
            assert_eq!(line.width(), cols);
            assert!(!line.contains("00:00"), "{line}");
            if cols <= 40 {
                assert!(!line.contains("feature/header"), "{line}");
                assert!(!line.contains(SIDEBAR_ICON), "{line}");
            }
            if cols >= 48 {
                assert!(line.contains(" / feature/header"), "{line}");
            }
        }

        let mut chat = chat;
        chat.waiting = true;
        pane.elapsed = 42;
        let snapshot = pane.snapshot.as_mut().unwrap();
        snapshot.project = "nexi-agent".into();
        snapshot.branch = Some("main".into());
        pane.layout = pane.layout((40, 18));
        let line = crate::team::strip_ansi(&header(&chat, &mut pane, &colors));
        assert!(line.contains("nexi-agent / main"), "{line}");
        assert!(line.contains("● 00:42"), "{line}");
        assert!(!line.contains('›'), "{line}");
    }

    #[test]
    fn inset_badge_keeps_the_header_surface_and_excludes_blank_margin_from_clicks() {
        let (mut chat, mut renderer) = setup();
        let colors = Colors::new(
            shimmer::ShimmerStyle {
                level: shimmer::ColorLevel::TrueColor,
                ..Default::default()
            },
            Some([40, 44, 52]),
        );
        for cols in [120, 8] {
            renderer.render(&mut chat, (cols, 18));
            let mut pane = chat.workspace.take().unwrap();
            pane.hits.clear();
            let rendered = header(&chat, &mut pane, &colors);
            assert!(rendered.starts_with(&format!("{}  {}{BRAND}", colors.surface, colors.brand)));
            assert_eq!(
                pane.hits
                    .iter()
                    .find(|hit| hit.hit == Hit::Toggle)
                    .map(|hit| hit.span.clone()),
                Some(3..9)
            );
            chat.workspace = Some(pane);
            for col in [1, 2] {
                chat.input(format!("\x1b[<0;{col};1M").as_bytes());
                assert!(!chat.workspace_focused());
            }
            chat.input(b"\x1b[<0;3;1M");
            assert!(chat.workspace_focused());
            chat.input(b"\x1b[<0;8;1M");
            assert!(!chat.workspace_focused());
        }
    }

    #[test]
    fn wide_header_lays_out_the_breadcrumb_and_sidebar_on_the_same_grid() {
        let mut chat = Chat::default();
        chat.input(b"/name Audit the release archives and rebuild the entire distribution for all supported terminal families\r");
        let mut pane = Workspace::new(PathBuf::from("nexi-agent"));
        pane.snapshot = Some(crate::chat::workspace::Snapshot {
            project: "nexi-agent".into(),
            branch: Some("main".into()),
            root: Some(PathBuf::from("nexi-agent")),
            files: Vec::new(),
            file_count: None,
            files_loaded: false,
            error: false,
        });
        let colors = Colors::new(shimmer::ShimmerStyle::default(), None);
        pane.layout = pane.layout((120, 18));
        let rendered = header(&chat, &mut pane, &colors);
        assert!(rendered.contains("\x1b[1;33;7m NEXI "));
        assert_eq!(colors.accent, "\x1b[22;1;33m");
        assert!(rendered.contains(&format!("{NORMAL}Audit the release")));
        assert!(!rendered.contains("\x1b[22;1;34m"));
        let line = crate::team::strip_ansi(&rendered);
        let (breadcrumb, sidebar) = line.split_once('│').unwrap();
        assert_eq!(breadcrumb.width(), pane.layout.chat_cols);
        assert!(
            breadcrumb.starts_with("   NEXI   nexi-agent / main   ›   Audit the release"),
            "{line}"
        );
        assert!(breadcrumb.trim_end().ends_with('…'), "{line}");
        assert_eq!(
            sidebar.split_whitespace().collect::<Vec<_>>(),
            ["Workspace", "○", "Idle"]
        );
        assert!(!line.contains(SIDEBAR_ICON), "{line}");
        assert!(!line.contains("00:00"), "{line}");

        chat.waiting = true;
        pane.elapsed = 42;
        let rendered = header(&chat, &mut pane, &colors);
        assert!(rendered.contains(&format!("{}● Running 00:42", colors.accent)));
    }

    #[test]
    fn workspace_keys_preserve_composer_controls_and_resize() {
        let (mut chat, mut renderer) = setup();
        let frame = renderer.render(&mut chat, (122, 24));
        assert!(frame.contains(BRAND));
        assert!(frame.contains("No activity yet"));
        assert_eq!(chat.workspace.as_ref().unwrap().layout.chat_cols, 82);
        chat.input(b"draft\nline");
        assert_eq!(&chat.draft, "draft\nline");

        for shortcut in [b"\x18".as_slice(), b"\x1b[120;5u", b"\x1b[27;5;120~"] {
            chat.input(shortcut);
            chat.input(b"\t");
            assert_eq!(chat.workspace.as_ref().unwrap().tab, Tab::Files);
            chat.input(b"\x1b[Z");
            assert_eq!(chat.workspace.as_ref().unwrap().tab, Tab::Activity);
            chat.input(b"\x1b[27u");
            assert!(!chat.workspace_focused());
        }

        let frame = renderer.render(&mut chat, (60, 18));
        assert!(frame.contains(SIDEBAR_ICON));
        assert_eq!(chat.workspace.as_ref().unwrap().layout.chat_cols, 60);
        chat.input(b"\x18");
        let panel = renderer.render(&mut chat, (60, 18));
        assert!(panel.contains("No activity yet"));
        assert!(panel.contains("Workspace"));
        assert!(!panel.contains("\x1b[?25h"));
        assert_eq!(chat.workspace.as_ref().unwrap().layout.chat_cols, 0);

        chat.input(b"\x1b");
        assert!(chat.escape_pending());
        assert!(chat.expire_escape());
        let frame = renderer.render(&mut chat, (60, 18));
        assert!(frame.contains("draft"));
        assert!(frame.ends_with("\x1b[?25h"));
        assert!(chat.input(b"\x03"));
        assert!(chat.draft.is_empty());
        assert!(!chat.input(b"\x04"));
    }

    #[test]
    fn wide_status_and_narrow_icon_toggle_only_inside_their_rendered_cells() {
        let (mut chat, mut renderer) = setup();
        for (size, shown) in [((120, 24), true), ((60, 18), false)] {
            renderer.render(&mut chat, size);
            let pane = chat.workspace.as_ref().unwrap();
            assert_eq!(pane.layout.panel, shown);
            let icon = pane
                .hits
                .iter()
                .find(|hit| hit.hit == Hit::Visibility)
                .unwrap();
            let span = icon.span.clone();
            for col in [span.start - 1, span.end] {
                chat.input(format!("\x1b[<0;{col};1M").as_bytes());
                renderer.render(&mut chat, size);
                assert_eq!(chat.workspace.as_ref().unwrap().layout.panel, shown);
                assert!(!chat.workspace_focused());
            }
            chat.input(format!("\x1b[<0;{};1M", span.end - 1).as_bytes());
            renderer.render(&mut chat, size);
            assert_eq!(chat.workspace.as_ref().unwrap().layout.panel, !shown);
            assert_eq!(chat.workspace_focused(), !shown);
            if shown {
                chat.input(format!("\x1b[<0;{};1M", span.start).as_bytes());
                renderer.render(&mut chat, size);
                assert!(chat.workspace.as_ref().unwrap().layout.panel);
                assert!(chat.workspace_focused());
                chat.input(b"\x18");
                renderer.render(&mut chat, size);
                assert!(!chat.workspace.as_ref().unwrap().layout.panel);
            }
        }
        chat.input(b"\x18");
        renderer.render(&mut chat, (60, 18));
        assert!(!chat.workspace.as_ref().unwrap().layout.panel);
    }

    #[test]
    fn selected_tab_accent_and_underline_cover_the_count_in_both_focus_states() {
        let mut pane = Workspace::new(PathBuf::from("nexi-agent"));
        pane.layout = pane.layout((120, 18));
        pane.tab = Tab::Agents;
        for level in [shimmer::ColorLevel::Ansi16, shimmer::ColorLevel::NoColor] {
            let style = shimmer::ShimmerStyle {
                level,
                ..Default::default()
            };
            let colors = Colors::new(style, None);
            for focused in [false, true] {
                pane.focused = focused;
                let mut panel = Panel::new(pane.layout, &colors);
                panel.tabs(1, &mut pane, 12);
                let text = panel.lines[1].as_deref().unwrap();
                let underline = panel.lines[2].as_deref().unwrap();
                assert!(!text.contains(SELECTED), "{text:?}");
                assert!(text.contains(&format!("{}Agents 12", colors.accent)));
                assert!(underline.contains(&format!("{}─────────", colors.accent)));
                let text = crate::team::strip_ansi(text);
                let underline = crate::team::strip_ansi(underline);
                let start = text.split_once("Agents 12").unwrap().0.width();
                assert_eq!(text.split_once("Activity").unwrap().0.width(), 2);
                assert_eq!(underline.trim_start_matches('│').find('─'), Some(1));
                assert_eq!(underline.matches('─').count(), panel.width - 4);
                assert_eq!(
                    underline.chars().skip(start).take(9).collect::<String>(),
                    "─────────"
                );
            }
        }
    }

    #[test]
    fn recent_command_labels_reuse_the_working_directory_prefix_rule() {
        let mut action = Action {
            edit_ops: None,
            exec: None,
            mcp: None,
            diff: None,
            at_ms: None,
            name: "exec".into(),
            target: "cd '/work/nexi agent' && cargo test".into(),
            state: ActionState::Succeeded,
        };
        assert_eq!(action_label(&action), "cargo test");
        action.target = "cd /tmp; echo done && cargo test".into();
        assert_eq!(action_label(&action), "cd /tmp; echo done && cargo test");
    }

    #[test]
    fn activity_uses_real_action_times_and_leaves_legacy_rows_undated() {
        let mut chat = Chat::default();
        let mut pane = Workspace::new(PathBuf::from("nexi-agent"));
        pane.layout = pane.layout((162, 18));
        let old: Action = serde_json::from_str(
            r#"{"name":"exec","target":"git diff --stat","state":"Succeeded"}"#,
        )
        .unwrap();
        let time = chrono::DateTime::from_timestamp_millis(1_700_000_000_123).unwrap();
        let recent = Action {
            edit_ops: None,
            exec: None,
            mcp: None,
            diff: None,
            at_ms: Some(time.timestamp_millis()),
            name: "exec".into(),
            target: "cd /work/nexi-agent && cargo test".into(),
            state: ActionState::Running,
        };
        chat.activities.insert(
            0,
            crate::chat::Activity {
                actions: vec![old, recent],
                failures: 0,
            },
        );
        let colors = Colors::new(shimmer::ShimmerStyle::default(), None);
        let mut panel = Panel::new(pane.layout, &colors);
        panel.activity(&chat, &mut pane, 4, 17);
        let plain = |row: usize| crate::team::strip_ansi(panel.lines[row].as_deref().unwrap());
        let timed = plain(4);
        assert!(timed.starts_with("│ ● cargo test"), "{timed}");
        let clock = time.with_timezone(&chrono::Local).format("%H:%M:%S");
        assert!(timed.ends_with(&format!("{clock}  ")), "{timed}");
        assert_eq!(plain(5).trim_end(), "│ ✓ git diff --stat");
    }

    #[test]
    fn mouse_selects_sidebar_tabs_and_translates_chat_rows() {
        let (mut chat, mut renderer) = setup();
        renderer.render(&mut chat, (120, 24));
        let target = chat
            .workspace
            .as_ref()
            .unwrap()
            .hits
            .iter()
            .find(|hit| hit.hit == Hit::Tab(Tab::Files))
            .unwrap();
        chat.input(format!("\x1b[<0;{};{}M", target.span.start, target.row + 1).as_bytes());
        assert!(chat.workspace_focused());
        assert_eq!(chat.workspace.as_ref().unwrap().tab, Tab::Files);
        chat.input(b"\x1b[<64;12;4M");
        assert!(matches!(
            chat.scroll.last(),
            Some(crate::chat::Scroll::Wheel { row: 2, .. })
        ));
        chat.input(b"\x1b[<0;12;4M");
        assert!(!chat.workspace_focused());
        assert!(matches!(
            chat.scroll.last(),
            Some(crate::chat::Scroll::Press { row: 2, .. })
        ));
    }

    #[test]
    fn workspace_title_has_one_blank_row_before_tabs_in_split_and_overlay() {
        let (mut chat, mut renderer) = setup();
        for size in [(122, 18), (54, 6)] {
            renderer.render(&mut chat, size);
            if size.0 < 120 {
                chat.input(b"\x18");
                renderer.render(&mut chat, size);
            }
            let mut pane = chat.workspace.take().unwrap();
            let lines = rows(
                &chat,
                &mut pane,
                shimmer::ShimmerStyle::default(),
                None,
                &[],
                BackgroundSelectionContext {
                    selection: None,
                    feedback: None,
                    map: &mut selection::SelectionMap::default(),
                    cache: &mut BackgroundSelectionCache::default(),
                },
            );
            let plain = |index: usize| crate::team::strip_ansi(&lines[index]);
            assert!(plain(0).contains("Workspace"));
            assert!(plain(1).trim_matches(['│', ' ']).is_empty());
            assert!(plain(2).contains("Activity"));
            assert!(plain(3).contains('─'));
            assert!(plain(if size.1 < 11 { 4 } else { 5 }).contains("No activity yet"));
            let agents = pane
                .hits
                .iter()
                .find(|hit| hit.hit == Hit::Tab(Tab::Agents))
                .unwrap();
            assert_eq!(agents.row, 2);
            let col = agents.span.start;
            chat.workspace = Some(pane);
            chat.input(format!("\x1b[<0;{col};2M").as_bytes());
            assert_eq!(chat.workspace.as_ref().unwrap().tab, Tab::Activity);
            chat.input(format!("\x1b[<0;{col};3M").as_bytes());
            assert_eq!(chat.workspace.as_ref().unwrap().tab, Tab::Agents);
            chat.input(b"\x1b[Z\x1b[Z\x1b[27u");
        }
    }

    #[test]
    fn frame_holds_chat_erasure_inside_its_columns_and_translates_margins() {
        let mut frame = Frame {
            layout: Layout {
                cols: 120,
                rows: 20,
                header: 1,
                chat_cols: 80,
                panel: true,
            },
            ..Frame::default()
        };
        frame.draw(
            "\x1b[1;15r\x1b[2S\x1b[r\x1b[2;1H\x1b[Kchat\x1b[K\x1b[18;4H\x1b[?25h",
            vec!["header".into()],
            false,
            false,
        );
        assert!(frame.frame.contains("\x1b[2;16r\x1b[2S\x1b[r"));
        assert!(frame.frame.contains("\x1b[3;1H\x1b[80Xchat\x1b[76X"));
        assert!(frame.frame.ends_with("\x1b[19;4H\x1b[?25h"));
    }

    #[test]
    fn chat_scroll_with_open_sidebar_never_uses_scroll_margins_or_repaints_sidebar() {
        for tinted in [false, true] {
            let (mut chat, mut renderer) = setup();
            if tinted {
                renderer.set_color_level(shimmer::ColorLevel::TrueColor);
                renderer.set_background([30, 30, 46]);
            }
            for i in 0..40 {
                chat.messages
                    .push(('›', format!("prompt {i:02} filling the viewport")));
                chat.messages
                    .push(('●', format!("reply {i:02} with steady content")));
            }
            let size = (140, 40);
            let initial = renderer.render(&mut chat, size);
            let layout = chat.workspace.as_ref().unwrap().layout;
            assert!(layout.panel && layout.chat_cols > 0);
            assert!(initial.contains("Workspace"));
            assert!(initial.contains("No activity yet"));

            let sidebar_col = layout.chat_cols + 1;
            let sidebar_cursor = format!(";{sidebar_col}H");
            let scrollbar_col = layout.chat_cols - 1;
            let scroll_inputs: &[(&str, &[u8])] = &[
                ("wheel_up", b"\x1b[<64;20;15M"),
                ("page_up", b"\x1b[5~"),
                ("wheel_down", b"\x1b[<65;20;15M"),
                ("page_down", b"\x1b[6~"),
                ("wheel_up_2", b"\x1b[<64;20;15M"),
                ("scrollbar_drag", b"\x1b[<0;93;25M"),
            ];
            for &(label, input) in scroll_inputs {
                let top_before = renderer.viewport.top;
                let input = if label == "scrollbar_drag" {
                    format!("\x1b[<0;{scrollbar_col};25M\x1b[<32;{scrollbar_col};18M").into_bytes()
                } else {
                    input.to_vec()
                };
                chat.input(&input);
                let frame = renderer.render(&mut chat, size);
                assert!(
                    !frame.is_empty(),
                    "tinted={tinted} {label}: expected scroll frame"
                );
                assert!(
                    !frame.contains("\x1b[2J"),
                    "tinted={tinted} {label}: scroll cleared the screen"
                );
                assert!(
                    !frame.contains("\x1b[r") && !frame.contains("r\x1b["),
                    "tinted={tinted} {label}: scroll emitted DECSTBM margins: {frame:?}"
                );
                assert!(
                    !frame.contains(&sidebar_cursor),
                    "tinted={tinted} {label}: scroll repainted sidebar at col {sidebar_col}"
                );
                assert!(
                    !frame.contains("No activity yet") && !frame.contains("Ctrl+X focus workspace"),
                    "tinted={tinted} {label}: scroll rewrote sidebar content"
                );
                assert_ne!(
                    renderer.viewport.top, top_before,
                    "tinted={tinted} {label}: expected viewport.top to change"
                );
            }

            // Hiding the sidebar restores full-width hardware scroll margins.
            chat.input(b"\x18\x18");
            renderer.render(&mut chat, size);
            assert!(!chat.workspace.as_ref().unwrap().layout.panel);
            chat.input(b"\x1b[<64;20;15M");
            let unsplit = renderer.render(&mut chat, size);
            assert!(
                unsplit.contains("\x1b[3T\x1b[r"),
                "tinted={tinted}: expected hardware scroll when sidebar is hidden"
            );
        }
    }

    fn agent_view(name: &str, parent: Option<usize>) -> AgentView {
        AgentView {
            name: name.into(),
            path: name.into(),
            parent,
            status: Status::Idle,
            model: None,
            effort: None,
            log: Vec::new(),
        }
    }

    #[test]
    fn sidebar_tree_guides_join_branches_into_one_connected_column() {
        let agents = vec![
            agent_view("supervisor", None),
            agent_view("lead", Some(0)),
            agent_view("qa", Some(0)),
            agent_view("reader", Some(1)),
            agent_view("writer", Some(1)),
            agent_view("checker", Some(2)),
        ];
        let order = tree_order(&agents);
        let glyphs = tree_glyphs(&agents, &order);
        let rows: Vec<String> = order
            .iter()
            .zip(&glyphs)
            .map(|((id, _), glyph)| format!("{glyph}{}", agents[*id].name))
            .collect();
        assert_eq!(
            rows,
            ["├ lead", "│ ├ reader", "│ └ writer", "└ qa", "  └ checker"]
        );
        // Every row of a branch keeps the same width so names stay aligned.
        for glyph in &glyphs {
            assert_eq!(glyph.width() % 2, 0, "{glyph:?}");
        }
    }

    #[test]
    fn sidebar_tree_guides_stay_connected_for_a_wide_sibling_run() {
        let mut agents = vec![agent_view("supervisor", None)];
        for name in ["read_limits", "image_rules", "result_spill"] {
            agents.push(agent_view(name, Some(0)));
        }
        let glyphs = tree_glyphs(&agents, &tree_order(&agents));
        assert_eq!(glyphs, ["├ ", "├ ", "└ "]);
    }

    #[test]
    fn sidebar_tree_guides_handle_rootless_and_cyclic_parents() {
        let agents = vec![
            agent_view("supervisor", None),
            agent_view("orphan", None),
            agent_view("loop_a", Some(3)),
            agent_view("loop_b", Some(2)),
            agent_view("out_of_range", Some(99)),
        ];
        let order = tree_order(&agents);
        let glyphs = tree_glyphs(&agents, &order);
        assert_eq!(glyphs.len(), order.len());
        for glyph in &glyphs {
            assert!(glyph.ends_with("└ ") || glyph.ends_with("├ "), "{glyph:?}");
        }
    }

    #[test]
    fn selected_agent_row_highlights_only_the_name_and_not_the_tree_guide() {
        let colors = Colors::new(shimmer::ShimmerStyle::default(), None);
        let mut pane = Workspace::new(PathBuf::from("nexi-agent"));
        pane.layout = pane.layout((120, 18));
        pane.tab = Tab::Agents;
        pane.selected_agent = 1;
        let roster = vec![
            RosterEntry {
                id: 0,
                glyph: String::new(),
                name: "supervisor".into(),
                status: Status::Idle,
            },
            RosterEntry {
                id: 1,
                glyph: "└ ".into(),
                name: "result_spill".into(),
                status: Status::Idle,
            },
        ];
        let mut panel = Panel::new(pane.layout, &colors);
        panel.agents(&mut pane, &roster, 4, 16);
        let row = panel.lines[6].as_deref().unwrap();
        assert!(
            row.contains(&format!("{FAINT}└ {}", colors.surface)),
            "{row:?}"
        );
        assert!(row.contains(&format!("{SELECTED}result_spill")), "{row:?}");
        assert!(
            !row.contains(&format!("{SELECTED}└")),
            "tree guide joined the selection highlight: {row:?}"
        );
        let plain = crate::team::strip_ansi(row);
        assert!(plain.contains("└ result_spill"), "{plain:?}");
    }

    fn sidebar_team(dir: &std::path::Path) -> crate::team::Team {
        use crate::{
            config::Provider,
            llm::{Llm, tools::Tools},
            storage::SessionDir,
        };
        use serde_json::json;

        let session = SessionDir::pending(dir, chrono::Local::now().date_naive());
        let agents: Vec<_> = (0..83).map(|id| {
            let name = match id {
                0 => "supervisor".to_owned(),
                1 => "lead".to_owned(),
                2 => "qa".to_owned(),
                33 => "phase2-impl".to_owned(),
                _ => format!("agent-{id}"),
            };
            json!({"name": name, "parent": (id != 0).then_some(0), "status": "Idle", "log": [], "inbox": [], "draft": ""})
        }).collect();
        std::fs::write(
            session.writable_path().unwrap().join("agents.json"),
            serde_json::to_vec(&agents).unwrap(),
        )
        .unwrap();
        let provider: Provider = serde_json::from_value(json!({
            "api": "responses",
            "base_url": "http://127.0.0.1:1/v1",
            "models": ["test"]
        }))
        .unwrap();
        let team = crate::team::Team::new(Llm::new(&provider, "test").unwrap(), dir.into());
        team.attach(&session, &mut Tools::new(dir).unwrap())
            .unwrap();
        team
    }

    #[test]
    fn sidebar_agent_click_opens_the_panel_while_the_wheel_only_selects() {
        let temp = tempfile::tempdir().unwrap();
        let mut chat = Chat::default();
        chat.team = Some(sidebar_team(temp.path()));
        let mut pane = Workspace::new(temp.path().to_owned());
        pane.tab = Tab::Agents;
        pane.focused = true;
        chat.workspace = Some(pane);
        let mut renderer = Renderer::default();
        renderer.render(&mut chat, (120, 24));

        let (col, qa_row) = {
            let hit = chat
                .workspace
                .as_ref()
                .unwrap()
                .hits
                .iter()
                .find(|hit| hit.hit == Hit::Agent(2))
                .unwrap();
            (hit.span.start, hit.row + 1)
        };

        // One wheel notch moves exactly one row and never opens the panel.
        for (button, expected) in [(65, 1), (65, 2), (64, 1)] {
            chat.input(format!("\x1b[<{button};{col};{qa_row}M").as_bytes());
            assert!(chat.panel.is_none(), "wheel opened the agent panel");
            assert_eq!(chat.workspace.as_ref().unwrap().selected_agent, expected);
        }
        assert!(chat.workspace_focused());

        // Press only highlights the row and keeps the panel closed.
        chat.input(format!("\x1b[<0;{col};{qa_row}M").as_bytes());
        assert!(chat.panel.is_none(), "press opened the panel");
        assert_eq!(chat.workspace.as_ref().unwrap().selected_agent, 2);
        let frame = renderer.render(&mut chat, (120, 24));
        assert!(
            frame.contains(&format!("{SELECTED}qa")),
            "pressed row is not highlighted: {frame:?}"
        );

        // Releasing over the same row opens that agent.
        chat.input(format!("\x1b[<0;{col};{qa_row}m").as_bytes());
        let panel = chat.panel.as_ref().unwrap();
        assert_eq!(panel.selected, 2);
    }

    #[test]
    fn clicking_a_visible_agent_in_a_scrolled_sidebar_keeps_the_hit_target() {
        let temp = tempfile::tempdir().unwrap();
        let mut chat = Chat::default();
        chat.team = Some(sidebar_team(temp.path()));
        let mut pane = Workspace::new(temp.path().to_owned());
        pane.tab = Tab::Agents;
        pane.selected_agent = 41;
        pane.agent_ids = (0..83).collect();
        chat.workspace = Some(pane);
        let mut renderer = Renderer::default();
        let size = (192, 41);
        renderer.render(&mut chat, size);
        let pane = chat.workspace.as_ref().unwrap();
        let top = pane.agent_top;
        assert!(top > 0);
        let hit = pane
            .hits
            .iter()
            .find(|hit| hit.hit == Hit::Agent(33))
            .unwrap();
        let pointer = format!("\x1b[<0;{};{}", hit.span.start, hit.row + 1);
        chat.input(format!("{pointer}M").as_bytes());
        renderer.render(&mut chat, size);
        let pane = chat.workspace.as_ref().unwrap();
        assert_eq!(pane.selected_agent, 33);
        assert_eq!(pane.agent_top, top);
        chat.input(format!("{pointer}m").as_bytes());
        assert_eq!(chat.panel.as_ref().unwrap().selected, 33);
    }
    #[test]
    fn releasing_an_agent_press_elsewhere_never_opens_it() {
        let temp = tempfile::tempdir().unwrap();
        let mut chat = Chat::default();
        chat.team = Some(sidebar_team(temp.path()));
        let mut pane = Workspace::new(temp.path().to_owned());
        pane.tab = Tab::Agents;
        pane.focused = true;
        chat.workspace = Some(pane);
        let mut renderer = Renderer::default();
        renderer.render(&mut chat, (120, 24));
        let hit_at = |chat: &Chat, index: usize| {
            let hit = chat
                .workspace
                .as_ref()
                .unwrap()
                .hits
                .iter()
                .find(|hit| hit.hit == Hit::Agent(index))
                .unwrap();
            (hit.span.start, hit.row + 1)
        };
        let (col, qa_row) = hit_at(&chat, 2);
        let (_, lead_row) = hit_at(&chat, 1);

        // Dragging off the pressed row cancels the click.
        chat.input(format!("\x1b[<0;{col};{qa_row}M").as_bytes());
        chat.input(format!("\x1b[<0;{col};{lead_row}m").as_bytes());
        assert!(chat.panel.is_none(), "release on another row opened it");

        // A release with no press in flight does nothing either.
        chat.input(format!("\x1b[<0;{col};{qa_row}m").as_bytes());
        assert!(chat.panel.is_none(), "release without press opened it");

        // A full press and release on the row still opens it afterwards.
        chat.input(format!("\x1b[<0;{col};{qa_row}M").as_bytes());
        chat.input(format!("\x1b[<0;{col};{qa_row}m").as_bytes());
        assert_eq!(chat.panel.as_ref().unwrap().selected, 2);
    }

    fn dirty_files(names: &[&str]) -> Vec<crate::chat::workspace::ChangedFile> {
        names
            .iter()
            .map(|name| crate::chat::workspace::ChangedFile {
                path: (*name).into(),
                state: 'M',
                untracked: false,
                stats: Default::default(),
                untracked_stamp: None,
            })
            .collect()
    }

    #[test]
    fn files_tab_wheel_moves_one_row_per_notch() {
        use crate::chat::workspace::Snapshot;

        let mut chat = Chat::default();
        let mut pane = Workspace::new(PathBuf::from("/work/nexi"));
        pane.snapshot = Some(Snapshot {
            project: "nexi".into(),
            branch: Some("main".into()),
            root: Some(PathBuf::from("/work/nexi")),
            files: dirty_files(&["a.rs", "b.rs", "c.rs", "d.rs"]),
            file_count: None,
            files_loaded: true,
            error: false,
        });
        pane.tab = Tab::Files;
        pane.focused = true;
        chat.workspace = Some(pane);
        let mut renderer = Renderer::default();
        renderer.render(&mut chat, (120, 24));
        let (col, row) = {
            let hit = chat
                .workspace
                .as_ref()
                .unwrap()
                .hits
                .iter()
                .find(|hit| hit.hit == Hit::File(1))
                .unwrap();
            (hit.span.start, hit.row + 1)
        };
        // The chat wheel step stays at `scroll_lines`, so a sidebar notch that
        // reused it would jump three files at a time.
        assert_eq!(chat.config.scroll_lines, 3);
        for (button, expected) in [(65, 1), (65, 2), (65, 3), (64, 2)] {
            chat.input(format!("\x1b[<{button};{col};{row}M").as_bytes());
            let pane = chat.workspace.as_ref().unwrap();
            assert_eq!(pane.selected_file, expected);
        }
        assert!(chat.scroll.is_empty(), "sidebar wheel leaked to the chat");
    }

    #[test]
    fn repeated_wheel_events_in_one_read_move_a_single_row() {
        use crate::chat::workspace::Snapshot;

        let mut chat = Chat::default();
        let mut pane = Workspace::new(PathBuf::from("/work/nexi"));
        pane.snapshot = Some(Snapshot {
            project: "nexi".into(),
            branch: Some("main".into()),
            root: Some(PathBuf::from("/work/nexi")),
            files: dirty_files(&["a.rs", "b.rs", "c.rs", "d.rs", "e.rs"]),
            file_count: None,
            files_loaded: true,
            error: false,
        });
        pane.tab = Tab::Files;
        pane.focused = true;
        chat.workspace = Some(pane);
        let mut renderer = Renderer::default();
        renderer.render(&mut chat, (120, 24));
        let (col, row) = {
            let hit = chat
                .workspace
                .as_ref()
                .unwrap()
                .hits
                .iter()
                .find(|hit| hit.hit == Hit::File(1))
                .unwrap();
            (hit.span.start, hit.row + 1)
        };
        let selected = |chat: &Chat| chat.workspace.as_ref().unwrap().selected_file;

        // Ghostty reports one physical notch as three wheel events in a single
        // read; the run counts once so the list does not jump.
        for (button, expected) in [(65, 1), (65, 2), (64, 1)] {
            let burst = format!("\x1b[<{button};{col};{row}M").repeat(3);
            chat.input(burst.as_bytes());
            assert_eq!(selected(&chat), expected);
        }

        // Separate reads are separate notches and each moves one row.
        for expected in [2, 3, 4] {
            chat.input(format!("\x1b[<65;{col};{row}M").as_bytes());
            assert_eq!(selected(&chat), expected);
        }
    }

    #[test]
    fn wheel_burst_over_the_chat_scrolls_one_step() {
        let (mut chat, mut renderer) = setup();
        renderer.render(&mut chat, (120, 24));
        let burst = "\x1b[<65;10;5M".repeat(3);
        chat.input(burst.as_bytes());
        assert_eq!(chat.scroll.len(), 1, "{:?}", chat.scroll);
        assert!(
            matches!(
                chat.scroll.last(),
                Some(crate::chat::Scroll::Wheel { delta: 3, .. })
            ),
            "{:?}",
            chat.scroll
        );
    }

    #[test]
    fn memory_actions_render_friendly_labels_in_sidebar() {
        for (tool, target, expected) in [
            ("list_memory", "memories", "List memory memories"),
            ("read_memory", "MEMORY.md", "Read memory MEMORY.md"),
            ("write_memory", "topic.md", "Write memory topic.md"),
            ("edit_memory", "MEMORY.md", "Edit memory MEMORY.md"),
            ("delete_memory", "topic.md", "Delete memory topic.md"),
        ] {
            let action = Action::started(tool.into(), target.into(), None);
            assert_eq!(action_label(&action), expected);
        }
    }
}
