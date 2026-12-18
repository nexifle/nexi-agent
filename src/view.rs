#[path = "view/agents.rs"]
mod agents;
#[path = "view/choices.rs"]
mod choices;
#[path = "view/exec.rs"]
mod exec;
#[path = "view/resume.rs"]
mod resume;
#[path = "view/shimmer.rs"]
pub(crate) mod shimmer;
use crate::chat::{Chat, Scroll, clean, draft_rows, prefix, wrap, wrap_words};
use crate::markdown::{self, Document};
use std::collections::BTreeMap;
use std::{
    fmt::Write,
    ops::Range,
    path::{Path, PathBuf},
};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

const TEXT_COL: usize = 4;
const COPY_GUTTER: usize = 3;

fn copy_column(cols: usize) -> Option<usize> {
    (cols >= 16).then(|| cols - 2)
}
const BASE: &str = RESET;
const COMMAND: &str = "\x1b[1;32m";
pub(crate) const ACCENT: &str = "\x1b[22;33m";
pub(crate) const MUTED: &str = "\x1b[39;2m";
const RESET: &str = "\x1b[0m";

fn prompt(frame: &mut String, base: &str) {
    write!(frame, " {ACCENT}›{base} ").unwrap();
}

/// One-line hint shown while no model is configured (local mode).
pub(crate) const LOCAL_NOTE: &str = "No model configured — run /provider to add one";

/// Composer placeholder. A configuration that resolves to no model explains the
/// one thing the user has to do; the hint lives only here, so it is never
/// repeated into the history and disappears once a model is configured.
pub(crate) fn placeholder(chat: &Chat) -> &'static str {
    if chat.status.is_none() && !chat.config.providers.is_empty() {
        LOCAL_NOTE
    } else {
        "Type a message…"
    }
}

fn decimal(value: f64) -> String {
    format!("{value:.1}").trim_end_matches(".0").to_owned()
}

fn format_bytes(bytes: usize) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = 1024.0 * 1024.0;
    let value = bytes as f64;
    if value < KB {
        format!("{bytes} B")
    } else if value < MB {
        format!("{} KB", decimal(value / KB))
    } else {
        format!("{} MB", decimal(value / MB))
    }
}

fn tokens(count: u64) -> String {
    let mut value = count as f64;
    for unit in ["", "K", "M", "B", "T", "P", "E"] {
        if value < 999.95 {
            return format!("{}{unit}", decimal(value));
        }
        value /= 1000.0;
    }
    count.to_string()
}

// Build the footer only when the session data or terminal dimensions change.
pub(crate) fn footer(frame: &mut String, chat: &Chat, cols: usize, rows: usize) -> usize {
    if rows < 8 || cols < 28 {
        return 0;
    }
    let width = cols - 4;
    let output = chat.usage.output.or(chat.estimate.output);
    let totals = chat.displayed_totals();
    let marked = |value: String, estimated: bool| {
        if estimated {
            format!("~{value}")
        } else {
            value
        }
    };
    let model = compact(chat.status.as_deref().unwrap_or("local"), width);
    let mut used = model.width();
    let mut lines = vec![format!("{ACCENT}{model}{MUTED}")];
    // Measure plain text only. Escape sequences never consume terminal cells.
    let mut field = |gap: &str, label: &str, number: &str, suffix: &str| {
        let cells = label.width() + number.width() + suffix.width();
        if used + gap.width() + cells > width {
            lines.push(String::new());
            used = 0;
        }
        let line = lines.last_mut().unwrap();
        if used > 0 {
            line.push_str(gap);
            used += gap.width();
        }
        line.push_str(label);
        if !number.is_empty() {
            write!(line, "{BASE}{number}{MUTED}").unwrap();
        }
        line.push_str(suffix);
        used += cells;
    };
    let sep = " · ";
    if chat.waiting {
        field(
            sep,
            if chat.steers.is_empty() {
                "Enter steer · Esc stop"
            } else {
                "Enter steer · Alt+↑ cancel · Esc stop"
            },
            "",
            "",
        );
    }
    if chat.running_agents > 0 {
        field(sep, "Ctrl+T agents ", &chat.running_agents.to_string(), "");
    }
    if let Some(effort) = chat
        .effort
        .as_deref()
        .or(chat.status.as_ref().map(|_| "default"))
    {
        field(sep, &format!("thinking {}", compact(effort, 12)), "", "");
    }
    // Live prompt and output estimates do not measure the model's context.
    if let (Some(n), Some(window)) = (totals.last_input, chat.context_window.filter(|w| *w > 0)) {
        let percent = decimal(100.0 * n.min(window) as f64 / window as f64);
        field(sep, "ctx ", &compact(&percent, width - 5), "%");
    }
    if let Some(n) = totals.input {
        field(sep, "↑ ", &marked(tokens(n), totals.input_estimated), "");
    }
    if let Some(n) = totals.output {
        field(
            if totals.input.is_some() { "  " } else { sep },
            "↓ ",
            &marked(tokens(n), totals.output_estimated),
            "",
        );
    }
    if let Some(n) = totals.total() {
        field(
            sep,
            "",
            &marked(tokens(n), totals.total_estimated()),
            if n == 1 { " token" } else { " tokens" },
        );
    }
    if let Some(rate) = output.and_then(|n| chat.estimate.rate(n)) {
        field(
            sep,
            "",
            &marked(decimal(rate), chat.usage.output.is_none()),
            " tok/s",
        );
    }
    // A partial usage event may report input before it reports cache reads.
    for (label, rate) in [
        ("cache", chat.totals.cache_rate()),
        ("hit", chat.totals.hit_rate()),
    ] {
        let Some(rate) = rate.filter(|rate| *rate > 0.0) else {
            continue;
        };
        let percent = if rate < 0.05 {
            "<0.1".to_owned()
        } else {
            decimal(rate)
        };
        field(sep, &format!("{label} "), &percent, "%");
    }

    // Give the project directory the free space at the right edge.
    let max_lines = rows - rows / 3 - 2 - 2 * usize::from(rows >= 12);
    if !chat.workdir.is_empty() {
        let mut room = width.saturating_sub(used + 3);
        if room < 12.min(chat.workdir.width()) && lines.len() < max_lines {
            lines.push(String::new());
            used = 0;
            room = width;
        }
        if room > 0 {
            let path = compact(&chat.workdir, room);
            let gap = width - used - path.width();
            write!(lines.last_mut().unwrap(), "{:gap$}{path}", "").unwrap();
        }
    }
    lines.truncate(max_lines);
    for (i, line) in lines.iter().enumerate() {
        write!(
            frame,
            "\x1b[{};1H{BASE}\x1b[K  {MUTED}{line}{RESET}",
            rows - lines.len() + i + 1
        )
        .unwrap();
    }
    lines.len()
}

fn compact(text: &str, limit: usize) -> String {
    let text = clean(text).replace('\n', " ");
    if text.width() <= limit {
        return text;
    }
    if limit == 0 {
        return String::new();
    }
    let mut start = text.len();
    let mut used = 1;
    for (i, part) in text.grapheme_indices(true).rev() {
        used += part.width();
        if used > limit {
            break;
        }
        start = i;
    }
    format!("…{}", &text[start..])
}

fn wrap_message(mark: char, text: &str, width: usize, start: impl FnMut(usize)) {
    if matches!(mark, '›' | '●' | '!') && width >= 12 {
        wrap_words(text, width, start);
    } else {
        wrap(text, width, start);
    }
}

pub(crate) fn has_fullscreen_overlay(chat: &Chat) -> bool {
    chat.panel.is_some()
        || chat
            .picker
            .as_ref()
            .is_some_and(|picker| picker.inline_command().is_none())
}

fn spinner_glyph(shimmer: shimmer::ShimmerFrame) -> &'static str {
    let tick = if shimmer.style.level.is_animated() {
        shimmer.tick
    } else {
        0
    };
    shimmer::spinner(tick)
}

fn write_gutter(frame: &mut String, color: &str, icon: &str) {
    write!(frame, " {color}{icon}{BASE} ").unwrap();
}

fn merged_pending_id(chat: &Chat) -> Option<usize> {
    (!chat.pending_calls.is_empty())
        .then(|| chat.last_activity().map(|(id, _)| id))
        .flatten()
}

fn merges_pending_into_last_activity(chat: &Chat) -> bool {
    merged_pending_id(chat).is_some()
}

fn activity_row_is_animated(group: &crate::chat::Activity, pending_len: usize, row: usize) -> bool {
    if row == usize::MAX {
        return false;
    }
    let tree = group.actions.len() + pending_len > 1;
    if tree && row == 0 {
        return group.running() || pending_len > 0;
    }
    let index = row - usize::from(tree);
    if index >= group.actions.len() {
        return index < group.actions.len() + pending_len;
    }
    group.actions[index].state == crate::chat::ActionState::Running
}

fn activity_row_is_pending(group_len: usize, pending_len: usize, row: usize) -> bool {
    if pending_len == 0 || row == usize::MAX {
        return false;
    }
    let tree = group_len + pending_len > 1;
    if tree && row == 0 {
        return false;
    }
    let index = row - usize::from(tree);
    index >= group_len && index < group_len + pending_len
}

fn activity_row_count(count: usize) -> usize {
    count + usize::from(count > 1)
}

fn pending_actions(calls: &[crate::llm::StreamingCall]) -> Vec<crate::chat::Action> {
    calls
        .iter()
        .map(|call| {
            let show_size = call.bytes >= 256
                && ((call.name_ready && matches!(call.name.as_str(), "write" | "edit"))
                    || call.target.is_empty());
            let size = show_size.then(|| format_bytes(call.bytes));
            let target = match (call.target.is_empty(), size) {
                (true, None) => String::new(),
                (true, Some(size)) => size,
                (false, None) => call.target.clone(),
                (false, Some(size)) => format!("{} · {size}", call.target),
            };
            crate::chat::Action {
                exec: None,
                name: if call.name_ready {
                    call.name.clone()
                } else {
                    String::new()
                },
                target,
                state: crate::chat::ActionState::Running,
            }
        })
        .collect()
}

fn draw_activity(
    frame: &mut String,
    group: &crate::chat::Activity,
    pending: &[crate::chat::Action],
    row: usize,
    width: usize,
    shimmer: shimmer::ShimmerFrame,
) {
    // The sentinel offset marks the blank padding rows around the block.
    if row == usize::MAX {
        return;
    }
    use crate::chat::ActionState::*;
    let count = group.actions.len() + pending.len();
    let tree = count > 1;
    let is_running = group.running() || !pending.is_empty();
    let failed = "\x1b[31m";
    let success = "\x1b[32m";
    if tree && row == 0 {
        let (icon, color) = if is_running {
            (spinner_glyph(shimmer), ACCENT)
        } else if group.failures > 0 {
            ("!", failed)
        } else {
            ("✓", success)
        };
        let mut title = format!("{count} actions");
        let failure_note = if group.failures > 0 {
            format!(" · {} failed", group.failures)
        } else {
            String::new()
        };
        if !is_running {
            let mut counts = [0usize; 4];
            for action in &group.actions {
                match action.name.as_str() {
                    "read" => counts[0] += 1,
                    "exec" => counts[1] += 1,
                    "write" => counts[2] += 1,
                    "edit" => counts[3] += 1,
                    _ => {}
                }
            }
            let summary = counts
                .into_iter()
                .zip(["read", "command", "write", "edit"])
                .filter(|(n, _)| *n > 0)
                .map(|(n, label)| format!("{n} {label}{}", if n == 1 { "" } else { "s" }))
                .collect::<Vec<_>>()
                .join(" · ");
            if !summary.is_empty() && summary.width() + failure_note.width() <= width {
                title = summary;
            }
        }
        title.push_str(&failure_note);
        write_gutter(frame, color, icon);
        write!(frame, "{MUTED}{}{RESET}", prefix(&title, width)).unwrap();
        return;
    }
    let index = row - usize::from(tree);
    let (action, is_pending) = if let Some(action) = group.actions.get(index) {
        (action, false)
    } else {
        (&pending[index - group.actions.len()], true)
    };
    let (icon, color) = match &action.state {
        Running => (spinner_glyph(shimmer), ACCENT),
        Failed(_) => ("×", failed),
        Succeeded => ("✓", success),
    };
    if tree {
        let branch = if index + 1 == count { "└" } else { "├" };
        write_gutter(frame, MUTED, branch);
    } else {
        write_gutter(frame, color, icon);
    }
    let (active, done) = match action.name.as_str() {
        "read" => ("Reading", "Read"),
        "exec" => ("Running", "Ran"),
        "write" => ("Writing", "Wrote"),
        "edit" => ("Editing", "Edited"),
        "spawn_agent" => ("Starting", "Started"),
        "send_message" => ("Messaging", "Messaged"),
        "stop_agent" => ("Stopping", "Stopped"),
        "list_agents" | "list_models" => ("Listing", "Listed"),
        "wait_agent" => ("Waiting for", "Checked"),
        "receive_mail" => ("Receiving", "Received"),
        "complete_agent" => ("Completing", "Completed"),
        _ => ("Calling", "Called"),
    };
    let label = match &action.state {
        Running => active,
        Failed(reason) => reason.as_str(),
        Succeeded => done,
    };
    let target = if action.target.is_empty() && !is_pending {
        &action.name
    } else {
        &action.target
    };
    let remaining = width.saturating_sub(label.width() + 1);
    let visible_label = prefix(label, width);
    match &action.state {
        Running => shimmer::write_shimmer(frame, visible_label, shimmer),
        Failed(_) => write!(frame, "{failed}{visible_label}{RESET}").unwrap(),
        Succeeded => write!(frame, "{MUTED}{visible_label}{RESET}").unwrap(),
    }
    if remaining > 0 && !target.is_empty() {
        frame.push(' ');
        if target.width() <= remaining {
            frame.push_str(target)
        } else if action.name == "exec" {
            frame.push_str(prefix(target, remaining - 1));
            frame.push('…')
        } else {
            frame.push_str(&compact(target, remaining))
        }
    }
    frame.push_str(RESET);
}

#[derive(Default)]
struct History {
    inspector: exec::Inspector,
    surface: Option<String>,
    width: usize,
    padded: bool,
    // Largest unwrapped paragraph. Wider terminals can reuse the same offsets.
    max_width: usize,
    indexed: usize,
    stream: Option<(usize, usize, usize)>,
    parsed: usize,
    documents: BTreeMap<usize, Document>,
    // Each message already implies one line. Only continuations need offsets.
    extra: Vec<(usize, usize)>,
    // None follows the live end. Otherwise keep the first visible line pinned.
    top: Option<usize>,
    grab: Option<(bool, usize)>,
}

fn has_padding(role: char) -> bool {
    matches!(role, '›' | '●' | '!' | '◆')
}

impl History {
    // Continuation k of the index occupies visual row message_id + k + 1.
    fn start(&self, row: usize) -> (usize, usize) {
        let (mut lo, mut hi) = (0, self.extra.len());
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            let (id, offset) = self.extra[mid];
            match (id + mid + 1).cmp(&row) {
                std::cmp::Ordering::Equal => return (id, offset),
                std::cmp::Ordering::Less => lo = mid + 1,
                std::cmp::Ordering::Greater => hi = mid,
            }
        }
        (row - lo, 0)
    }

    fn update(&mut self, chat: &Chat, width: usize, padded: bool) {
        let mut anchor = None;
        if self.padded != padded || (self.width != width && self.width.min(width) < self.max_width)
        {
            anchor = self.top.map(|i| self.start(i));
            if let Some((id, offset)) = &mut anchor
                && self.padded != padded
                && chat
                    .messages
                    .get(*id)
                    .is_some_and(|(mark, _)| has_padding(*mark))
            {
                *offset = if padded {
                    offset.saturating_add(1)
                } else {
                    offset.saturating_sub(1)
                };
            }
            self.extra.clear();
            self.indexed = 0;
            self.parsed = 0;
            self.max_width = 0;
        }
        // Only the current text or activity block changes in place.
        let stream = chat
            .streaming
            .map(|id| (id, chat.messages[id].1.len(), 0))
            .or_else(|| {
                chat.last_activity().map(|(id, group)| {
                    (
                        id,
                        group.actions.len() * 2 + usize::from(group.running()),
                        chat.pending_calls.len(),
                    )
                })
            });
        let dirty = self.inspector.dirty_from.take();
        if let Some(id) = dirty {
            self.indexed = self.indexed.min(id);
            self.parsed = self.parsed.min(id);
        }
        if self.stream != stream || dirty.is_some() {
            for &(id, _, _) in self.stream.iter().chain(stream.iter()) {
                self.indexed = self.indexed.min(id);
                self.parsed = self.parsed.min(id);
            }
            let cut = self.parsed;
            self.extra
                .truncate(self.extra.partition_point(|&(msg, _)| msg < cut));
            let _ = self.documents.split_off(&cut);
            self.stream = stream;
        }
        self.width = width;
        self.padded = padded;
        let merged_id = merged_pending_id(chat);
        for (id, (mark, text)) in chat.messages.iter().enumerate().skip(self.parsed) {
            let pad = padded && has_padding(*mark);
            // Share padding only on the same background. A user bubble's
            // tinted padding cannot replace a blank row outside the bubble.
            if pad && id > 0 {
                let prev = id - 1;
                let (role, source) = &chat.messages[prev];
                if has_padding(*role) && (*role == '›') == (*mark == '›') {
                    let separator = if *role == '◆' {
                        usize::MAX
                    } else {
                        self.documents
                            .get(&prev)
                            .map_or(source.len(), |d| d.text.len())
                            + 2
                    };
                    // A streamed reply may have already consumed the separator.
                    if self.extra.last() == Some(&(prev, separator)) {
                        self.extra.pop();
                    }
                }
            }
            if let Some(group) = chat.activities.get(&id) {
                let pending = if merged_id == Some(id) {
                    chat.pending_calls.len()
                } else {
                    0
                };
                // The implicit row is either the first activity row or top padding.
                let rows =
                    activity_row_count(group.actions.len() + pending) + self.inspector.rows(id);
                self.extra
                    .extend((1..rows + usize::from(pad)).map(|row| (id, row)));
                if pad {
                    self.extra.push((id, usize::MAX));
                }
                continue;
            }
            if (id >= self.parsed || self.documents.get(&id).is_some_and(|d| d.has_table))
                && matches!(mark, '›' | '●')
            {
                if let Some(doc) =
                    markdown::parse(text, width, chat.images(Some(id)).map(|(range, _)| range))
                {
                    self.documents.insert(id, doc);
                } else {
                    self.documents.remove(&id);
                }
            }
            let doc = self.documents.get(&id);
            let visible = doc.map_or(text.as_str(), |d| d.text.as_str());
            self.max_width = self.max_width.max(visible.len());
            if !pad && visible.len() <= width && visible.is_ascii() && !visible.contains('\n') {
                continue;
            }
            let len = visible.len();
            let line = |start| {
                if pad || start > 0 {
                    self.extra.push((id, start + usize::from(pad)));
                }
            };
            if let Some(doc) = self.documents.get_mut(&id) {
                doc.wrap(width, line);
            } else {
                wrap_message(*mark, text, width, line);
            }
            if pad {
                self.extra.push((id, len + 2));
            }
        }
        self.indexed = chat.messages.len();
        self.parsed = chat.messages.len();
        if let Some(anchor) = anchor {
            self.top = Some(anchor.0 + self.extra.partition_point(|&line| line <= anchor));
        }
    }
    fn virtual_tail_count(&self, chat: &Chat) -> (usize, usize) {
        if merges_pending_into_last_activity(chat) {
            return (0, 0);
        }
        let rows = if !chat.pending_calls.is_empty() {
            activity_row_count(chat.pending_calls.len())
        } else if chat.is_waiting_row() {
            1
        } else {
            return (0, 0);
        };
        let sep = usize::from(self.padded && !self.last_row_blank_on_base(chat));
        (sep, rows)
    }

    fn virtual_row(&self, chat: &Chat, i: usize) -> Option<VirtualRow> {
        let base = self.indexed + self.extra.len();
        let rel = i.checked_sub(base)?;
        let (sep, rows) = self.virtual_tail_count(chat);
        if rel < sep {
            return Some(VirtualRow::Separator);
        }
        let row = rel - sep;
        if row >= rows {
            return None;
        }
        if !chat.pending_calls.is_empty() {
            Some(VirtualRow::Pending(row))
        } else {
            Some(VirtualRow::Waiting)
        }
    }

    fn position(
        &mut self,
        chat: &mut Chat,
        height: usize,
        draft_area: std::ops::Range<usize>,
    ) -> (usize, usize) {
        // The waiting ("Thinking...") row or transient pending_calls block sits
        // as a virtual tail after the last message. In padded mode it needs one
        // blank row above it unless the block above already ends in a
        // base-background blank row (a user bubble's tinted bottom padding does
        // not count).
        let (sep, tail) = self.virtual_tail_count(chat);
        let total = self.indexed + self.extra.len() + sep + tail;
        let max = total.saturating_sub(height);
        let mut top = self.top.unwrap_or(max).min(max);
        let composer = &mut chat.composer;
        for action in chat.scroll.drain(..) {
            match action {
                Scroll::Wheel { row, delta, .. } if draft_area.contains(&row) => {
                    composer.top = composer
                        .top
                        .saturating_add_signed(delta)
                        .min(composer.max_top);
                    composer.manual = true;
                    continue;
                }
                Scroll::Press { col, row, .. } => {
                    self.grab = None;
                    if col != composer.width + TEXT_COL {
                        continue;
                    }
                    let in_draft = draft_area.contains(&row);
                    let (pos, len, limit, y) = if in_draft {
                        (
                            composer.top,
                            draft_area.len(),
                            composer.max_top,
                            row - draft_area.start,
                        )
                    } else if row < height {
                        (top, height, max, row)
                    } else {
                        continue;
                    };
                    if limit == 0 {
                        continue;
                    }
                    let bar = thumb(pos, len + limit, len);
                    let inside = bar.contains(&y);
                    let offset = if inside { y - bar.start } else { bar.len() / 2 };
                    self.grab = Some((in_draft, offset));
                    if inside {
                        continue;
                    }
                }
                Scroll::Release => self.grab = None,
                _ => {}
            }
            top = match action {
                Scroll::Lines(n) | Scroll::Wheel { delta: n, .. } => top.saturating_add_signed(n),
                Scroll::Page(n) | Scroll::PanelPage(n) => {
                    top.saturating_add_signed(n * height.saturating_sub(1).max(1) as isize)
                }
                Scroll::Top => 0,
                Scroll::Bottom => max,
                Scroll::Release => continue,
                Scroll::Press { row, .. } | Scroll::Drag(row) => {
                    let Some((in_draft, offset)) = self.grab else {
                        continue;
                    };
                    if in_draft {
                        let len = draft_area.len();
                        let size = thumb(0, composer.max_top + len, len).len();
                        composer.top = scroll_target(
                            row.saturating_sub(draft_area.start),
                            offset,
                            len,
                            size,
                            composer.max_top,
                        );
                        composer.manual = true;
                        continue;
                    }
                    scroll_target(row, offset, height, thumb(top, total, height).len(), max)
                }
            }
            .min(max);
        }

        self.top = (top < max).then_some(top);
        (top, total)
    }

    fn copy_row(&self, chat: &Chat, id: usize, start: usize, row: usize) -> bool {
        let Some((role, source)) = chat.messages.get(id) else {
            return false;
        };
        if !matches!(role, '›' | '●') {
            return false;
        }
        if self.padded {
            let len = self
                .documents
                .get(&id)
                .map_or(source.len(), |d| d.text.len());
            if start == 0 || start == len + 2 {
                return false;
            }
            return start == 1 || row == 0;
        }
        start == 0 || row == 0
    }

    // Whether the last virtual row already renders as a blank
    // separator on the base background (activity sentinel, or the
    // bottom padding of an assistant/notice block). A user bubble's
    // padding rows are painted on the surface background instead, so
    // they deliberately do not count here: sharing them would leave
    // the waiting row visually stuck to the grey bubble. This must not
    // consult the waiting separator itself, so it resolves the row
    // directly instead of going through `line`.
    fn last_row_blank_on_base(&self, chat: &Chat) -> bool {
        let last = self.indexed + self.extra.len();
        if last == 0 {
            return false;
        }
        let i = last - 1;
        let (id, start) = self.start(i);
        let Some((mark, _)) = chat.messages.get(id) else {
            return false;
        };
        if start == usize::MAX {
            return true;
        }
        if chat.activities.contains_key(&id) {
            return self.padded && start == 0;
        }
        if !self.padded || !matches!(mark, '●' | '!') {
            return false;
        }
        let text = self
            .documents
            .get(&id)
            .map_or(chat.messages[id].1.as_str(), |d| d.text.as_str());
        start == 0 || start == text.len() + 2
    }

    fn line<'a>(&'a self, chat: &'a Chat, i: usize) -> (char, &'a str) {
        if let Some(virtual_row) = self.virtual_row(chat, i) {
            return match virtual_row {
                VirtualRow::Separator => (' ', ""),
                VirtualRow::Waiting => ('…', ""),
                VirtualRow::Pending(_) => ('◆', ""),
            };
        }
        let (id, start) = self.start(i);
        let Some((mark, text)) = chat.messages.get(id) else {
            return ('…', "");
        };
        if start == usize::MAX {
            return (' ', "");
        }
        // Activity blocks are drawn from their group, not their text.
        // In padded mode their implicit row (offset 0) is the leading
        // blank row above the block.
        if chat.activities.contains_key(&id) {
            if self.padded && start == 0 {
                return (' ', "");
            }
            return ('◆', "");
        }
        let text = self
            .documents
            .get(&id)
            .map_or(text.as_str(), |d| d.text.as_str());
        let padded = self.padded && has_padding(*mark);
        let end = match self.extra.get(i - id) {
            Some(&(next, offset)) if next == id => offset,
            _ => text.len() + usize::from(padded),
        };
        if padded {
            if start == 0 || start == text.len() + 2 {
                return (' ', "");
            }
            let end = (end - 1).min(text.len());
            return (
                if start == 1 { *mark } else { ' ' },
                text[start - 1..end].trim_end_matches('\n'),
            );
        }
        (
            if start == 0 { *mark } else { ' ' },
            text[start..end.min(text.len())].trim_end_matches('\n'),
        )
    }
}

fn scroll_target(row: usize, offset: usize, height: usize, size: usize, max: usize) -> usize {
    let travel = height.saturating_sub(size);
    if travel == 0 {
        return 0;
    }
    (row.saturating_sub(offset).min(travel) * max + travel / 2) / travel
}

fn thumb(top: usize, total: usize, height: usize) -> std::ops::Range<usize> {
    if height == 0 || total <= height {
        return 0..0;
    }
    let size = (height * height / total).max(1);
    let start = (height - size) * top / (total - height);
    start..start + size
}
// Rows are zero-based and columns one-based, like decoded mouse events.
struct ImageLink {
    row: usize,
    columns: Range<usize>,
    path: PathBuf,
}

fn linked_text<'a>(
    frame: &mut String,
    links: &mut Vec<ImageLink>,
    (row, col, base): (usize, usize, &str),
    text: &str,
    offset: usize,
    images: impl Iterator<Item = (&'a Range<usize>, &'a Path)>,
    document: Option<&Document>,
) {
    let mut written = 0;
    let draw = |frame: &mut String, range: Range<usize>| {
        if let Some(doc) = document {
            doc.draw(frame, &text[range.clone()], offset + range.start, base);
        } else {
            frame.push_str(&text[range]);
        }
    };
    for (index, (raw_range, path)) in images.enumerate() {
        let range = document.map_or(raw_range, |d| &d.images[index]);
        if range.start >= offset + text.len() {
            break;
        }
        if range.end <= offset {
            continue;
        }
        let start = range.start.saturating_sub(offset);
        let end = (range.end - offset).min(text.len());
        let Ok(url) = reqwest::Url::from_file_path(path) else {
            continue;
        };
        draw(frame, written..start);
        let label = &text[start..end];
        write!(
            frame,
            "{ACCENT}\x1b[4m\x1b]8;;{url}\x1b\\{label}\x1b]8;;\x1b\\{RESET}{base}"
        )
        .unwrap();
        let column = col + text[..start].width();
        links.push(ImageLink {
            row,
            columns: column..column + label.width(),
            path: path.to_owned(),
        });
        written = end;
    }
    draw(frame, written..text.len());
}

fn draw_waiting_row(
    frame: &mut String,
    retry: Option<&str>,
    width: usize,
    shimmer: shimmer::ShimmerFrame,
) {
    if let Some(message) = retry {
        write_gutter(frame, ACCENT, "◦");
        write!(frame, "{MUTED}{}{RESET}", prefix(message, width)).unwrap();
        return;
    }
    write_gutter(frame, ACCENT, spinner_glyph(shimmer));
    shimmer::write_shimmer(frame, prefix("Thinking…", width), shimmer);
    frame.push_str(RESET);
}

fn bar_glyph(active: bool) -> &'static str {
    if active {
        "\x1b[33m┃\x1b[0m"
    } else {
        "\x1b[2m│\x1b[0m"
    }
}

fn draw_bar_cell(frame: &mut String, cols: usize, active: bool) {
    write!(frame, "\x1b[{cols}G{BASE}{}", bar_glyph(active)).unwrap();
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum VirtualRow {
    Separator,
    Waiting,
    Pending(usize),
}

#[derive(Clone, Copy, Default, PartialEq)]
struct Viewport {
    exec_epoch: u64,
    top: usize,
    total: usize,
    height: usize,
    waiting: bool,
    retry_epoch: usize,
    stream: Option<(usize, usize, usize)>,
    feedback: Option<(usize, bool)>,
    shimmer_tick: u64,
    pending_epoch: u64,
}

impl Viewport {
    fn same_content(self, other: Self) -> bool {
        other.exec_epoch == self.exec_epoch
            && other.height == self.height
            && other.total == self.total
            && other.waiting == self.waiting
            && other.retry_epoch == self.retry_epoch
            && other.stream == self.stream
            && other.feedback == self.feedback
    }

    fn only_animated_changed(self, previous: Self) -> bool {
        self.same_content(previous)
            && previous.top == self.top
            && (previous.shimmer_tick != self.shimmer_tick
                || previous.pending_epoch != self.pending_epoch)
    }

    fn draw_animated_rows(
        self,
        cols: usize,
        history: &History,
        chat: &Chat,
        frame: &mut String,
        shimmer: shimmer::ShimmerFrame,
        pending_changed: bool,
    ) -> bool {
        let animate = shimmer.style.level.is_animated();
        if (!animate && !pending_changed) || !chat.has_animated_indicator() {
            return false;
        }
        let blank = self.height.saturating_sub(self.total);
        let bar = thumb(self.top, self.total, self.height);
        let merged_id = merged_pending_id(chat);
        let empty = crate::chat::Activity::default();
        let mut pending_buf = None;
        let mut painted = false;
        for row in blank..self.height {
            let index = self.top + row - blank;
            if let Some(virtual_row) = history.virtual_row(chat, index) {
                match virtual_row {
                    VirtualRow::Separator => continue,
                    VirtualRow::Waiting if chat.retry.is_none() && (animate || pending_changed) => {
                        write!(frame, "\x1b[{};1H{BASE}", row + 1).unwrap();
                        draw_waiting_row(frame, None, history.width, shimmer);
                    }
                    VirtualRow::Pending(pending_row) => {
                        if !animate
                            && !activity_row_is_pending(0, chat.pending_calls.len(), pending_row)
                        {
                            continue;
                        }
                        write!(frame, "\x1b[{};1H{BASE}", row + 1).unwrap();
                        let pending = pending_buf
                            .get_or_insert_with(|| pending_actions(&chat.pending_calls))
                            .as_slice();
                        draw_activity(frame, &empty, pending, pending_row, history.width, shimmer);
                    }
                    VirtualRow::Waiting => continue,
                }
            } else {
                let (id, start) = history.start(index);
                let Some(group) = chat.activities.get(&id) else {
                    continue;
                };
                if start == usize::MAX || (history.padded && start == 0) {
                    continue;
                }
                let offset = start - usize::from(history.padded);
                let row_pending_len = if merged_id == Some(id) {
                    chat.pending_calls.len()
                } else {
                    0
                };
                let Ok(offset) =
                    history
                        .inspector
                        .row(id, group.actions.len() + row_pending_len > 1, offset)
                else {
                    continue;
                };
                let should_paint = (animate
                    && activity_row_is_animated(group, row_pending_len, offset))
                    || (pending_changed
                        && activity_row_is_pending(group.actions.len(), row_pending_len, offset));
                if !should_paint {
                    continue;
                }
                let pending = if row_pending_len > 0 {
                    pending_buf
                        .get_or_insert_with(|| pending_actions(&chat.pending_calls))
                        .as_slice()
                } else {
                    &[]
                };
                write!(frame, "\x1b[{};1H{BASE}", row + 1).unwrap();
                draw_activity(frame, group, pending, offset, history.width, shimmer);
            }
            frame.push_str("\x1b[K");
            if !bar.is_empty() {
                draw_bar_cell(frame, cols, bar.contains(&row));
            }
            painted = true;
        }
        painted
    }

    fn draw(
        self,
        previous: Self,
        cols: usize,
        history: &History,
        chat: &Chat,
        (frame, links): (&mut String, &mut Vec<ImageLink>),
        shimmer: shimmer::ShimmerFrame,
    ) {
        if self.only_animated_changed(previous) {
            self.draw_animated_rows(
                cols,
                history,
                chat,
                frame,
                shimmer,
                previous.pending_epoch != self.pending_epoch,
            );
            return;
        }
        let surface = history.surface.as_deref().unwrap_or(BASE);
        let Self {
            top, total, height, ..
        } = self;
        let blank = height.saturating_sub(total);
        let bar = thumb(top, total, height);
        let old_bar = thumb(previous.top, previous.total, previous.height);
        // Repaint the old and new top rows so a clipped message keeps one copy icon.
        let delta = top as isize - previous.top as isize;
        let shift = self.same_content(previous)
            && previous.shimmer_tick == self.shimmer_tick
            && previous.pending_epoch == self.pending_epoch
            && delta != 0
            && delta.unsigned_abs() < height;
        if shift {
            links.retain_mut(|link| {
                if link.row == 0 {
                    return false;
                }
                link.row = link.row.wrapping_add_signed(-delta);
                link.row > 0 && link.row < height
            });
            let op = if delta > 0 { 'S' } else { 'T' };
            write!(
                frame,
                "\x1b[1;{height}r\x1b[{}{op}\x1b[r",
                delta.unsigned_abs()
            )
            .unwrap();
        } else {
            links.clear();
        }
        let merged_id = merged_pending_id(chat);
        let empty = crate::chat::Activity::default();
        let mut pending_buf = None;
        for row in 0..height {
            let old = row.wrapping_add_signed(delta);
            if shift && old < height && old != 0 && row != 0 {
                if old_bar.contains(&old) == bar.contains(&row) {
                    continue;
                }
                write!(frame, "\x1b[{};{cols}H", row + 1).unwrap();
            } else {
                write!(frame, "\x1b[{};1H{BASE}\x1b[K", row + 1).unwrap();
                if row < blank {
                    continue;
                }
                let index = top + row - blank;
                if let Some(virtual_row) = history.virtual_row(chat, index) {
                    match virtual_row {
                        VirtualRow::Separator => {}
                        VirtualRow::Waiting => {
                            draw_waiting_row(frame, chat.retry.as_deref(), history.width, shimmer);
                        }
                        VirtualRow::Pending(pending_row) => {
                            let pending = pending_buf
                                .get_or_insert_with(|| pending_actions(&chat.pending_calls))
                                .as_slice();
                            draw_activity(
                                frame,
                                &empty,
                                pending,
                                pending_row,
                                history.width,
                                shimmer,
                            );
                        }
                    }
                    if !bar.is_empty() {
                        draw_bar_cell(frame, cols, bar.contains(&row));
                    }
                    continue;
                }
                let (mark, text) = history.line(chat, index);
                let text = text.trim_end_matches(' ');
                let (id, start) = history.start(index);
                let doc = history.documents.get(&id);
                let offset = start.saturating_sub(usize::from(history.padded));
                let indent = doc
                    .and_then(|d| d.indents.get(&offset))
                    .copied()
                    .unwrap_or(0);
                let user = mark == '›' || (mark == ' ' && chat.messages[id].0 == '›');
                if let Some(group) = chat.activities.get(&id) {
                    if mark == '◆' {
                        let pending = if merged_id == Some(id) {
                            pending_buf
                                .get_or_insert_with(|| pending_actions(&chat.pending_calls))
                                .as_slice()
                        } else {
                            &[]
                        };
                        let count = group.actions.len() + pending.len();
                        let tree = count > 1;
                        match history.inspector.row(id, tree, offset) {
                            Err(line) => history.inspector.draw(frame, line, shimmer.style, count),
                            Ok(row) => {
                                let action = row
                                    .checked_sub(usize::from(tree))
                                    .and_then(|i| group.actions.get(i).map(|a| (i, a)));
                                let width = if action.is_some_and(|(_, a)| a.exec.is_some()) {
                                    exec::command_width(cols, history.width)
                                } else {
                                    history.width
                                };
                                draw_activity(frame, group, pending, row, width, shimmer);
                                if let Some((index, action)) = action {
                                    history
                                        .inspector
                                        .icon(frame, (id, index), action, cols, width);
                                }
                            }
                        }
                    }
                } else if user {
                    write!(frame, "{surface}\x1b[K").unwrap();
                    if mark == '›' {
                        prompt(frame, surface);
                    } else {
                        frame.push_str("   ");
                    }

                    frame.extend(std::iter::repeat_n(' ', indent));
                    linked_text(
                        frame,
                        links,
                        (row, TEXT_COL + indent, surface),
                        text,
                        offset,
                        chat.images(Some(id)),
                        doc,
                    );
                    frame.push_str(RESET);
                } else {
                    let commentary = chat.activities.contains_key(&(id + 1));
                    let (mark, color) = match mark {
                        '!' => ('!', "\x1b[31m"),
                        '●' if commentary => ('◦', MUTED),
                        _ => (mark, ACCENT),
                    };
                    write!(frame, " {color}{mark}{BASE} ").unwrap();
                    frame.extend(std::iter::repeat_n(' ', indent));
                    if let Some(doc) = doc {
                        doc.draw(frame, text, offset, BASE)
                    } else {
                        frame.push_str(text)
                    }
                }
                if let Some(col) = copy_column(cols)
                    && history.copy_row(chat, id, start, row)
                {
                    let base = if user { surface } else { BASE };
                    let (color, icon) = match self.feedback {
                        Some((target, true)) if target == id => ("\x1b[32m", '✓'),
                        Some((target, false)) if target == id => ("\x1b[31m", '×'),
                        _ => (MUTED, '⧉'),
                    };
                    write!(frame, "\x1b[{col}G{base}{color}{icon}{RESET}").unwrap();
                }
                if bar.is_empty() {
                    continue;
                }
                write!(frame, "\x1b[{cols}G").unwrap();
            }
            frame.push_str(BASE);
            frame.push_str(bar_glyph(bar.contains(&row)));
        }
    }
}

#[derive(Default)]
struct ChromeCache {
    draft: String,
    cursor: usize,
    composer_top: usize,
    steers: Vec<String>,
    suggestion: usize,
    suggestion_count: usize,
    empty_providers: bool,
    draft_images: Vec<(Range<usize>, PathBuf)>,
}

impl ChromeCache {
    fn matches(
        &self,
        chat: &Chat,
        composer_top: usize,
        suggestion: usize,
        suggestion_count: usize,
    ) -> bool {
        self.draft == chat.draft
            && self.cursor == chat.cursor
            && self.composer_top == composer_top
            && self.suggestion == suggestion
            && self.suggestion_count == suggestion_count
            && self.empty_providers == chat.config.providers.is_empty()
            && self
                .steers
                .iter()
                .map(String::as_str)
                .eq(chat.steers.iter().map(|steer| steer.draft.as_str()))
            && self
                .draft_images
                .iter()
                .map(|(range, path)| (range, path.as_path()))
                .eq(chat.images(None))
    }

    fn update(
        &mut self,
        chat: &Chat,
        composer_top: usize,
        suggestion: usize,
        suggestion_count: usize,
    ) {
        self.draft.clone_from(&chat.draft);
        self.cursor = chat.cursor;
        self.composer_top = composer_top;
        self.suggestion = suggestion;
        self.suggestion_count = suggestion_count;
        self.empty_providers = chat.config.providers.is_empty();
        self.steers.clear();
        self.steers
            .extend(chat.steers.iter().map(|steer| steer.draft.clone()));
        self.draft_images.clear();
        self.draft_images
            .extend(chat.images(None).map(|(r, p)| (r.clone(), p.to_path_buf())));
    }
}

#[derive(Default)]
pub struct Renderer {
    history: History,
    links: Vec<ImageLink>,
    frame: String,
    agents_frame: Option<agents::PanelFrame>,
    resume_frame: Option<String>,
    shimmer_style: shimmer::ShimmerStyle,
    shimmer_tick: u64,
    chrome: Option<ChromeCache>,
    draft: Vec<usize>,
    size: (usize, usize),
    viewport: Viewport,
    pub feedback: Option<(usize, bool)>,
    usage: crate::usage::Usage,
    estimate: crate::usage::Estimate,
    totals: crate::usage::SessionUsage,
    committed_requests: u64,
    footer_lines: usize,
    choices_open: bool,
    running_agents: usize,
    pending_steers: usize,
    steer_height: usize,
    menu_height: usize,
    hidden: (usize, usize),
    effort: Option<String>,
    /// Session label the last footer was built from. Part of the cache key: a
    /// runtime drop to local mode (status -> `None`) must repaint `local`.
    status: Option<String>,
    /// Context window the last footer was built from. A live reconfigure can
    /// change only this, and the `ctx %` item must not stay stale.
    context_window: Option<u64>,
}

fn draw_steers(frame: &mut String, chat: &Chat, top: usize, height: usize, cols: usize) {
    let count = chat.steers.len();
    let header = usize::from(height >= 2);
    let items = height - header;
    if header > 0 {
        let label = if count == 1 {
            if cols >= 34 {
                " ─ Pending steer · Alt+↑ cancel "
            } else if cols >= 20 {
                " ─ Pending steer "
            } else if cols >= 12 {
                " ─ Steer "
            } else {
                " "
            }
            .to_owned()
        } else if cols >= 54 {
            format!(" ─ {count} pending steers (sent together) · Alt+↑ cancel ")
        } else if cols >= 38 {
            format!(" ─ {count} pending steers · Alt+↑ cancel ")
        } else if cols >= 22 {
            format!(" ─ {count} pending steers ")
        } else if cols >= 14 {
            format!(" ─ Steer ({count}) ")
        } else {
            " ".to_owned()
        };
        let label = crate::wizard::fit(&label, cols.saturating_sub(1));
        write!(frame, "\x1b[{top};1H{BASE}\x1b[K{MUTED}{label}").unwrap();
        let fill = cols.saturating_sub(label.width() + 1);
        frame.extend(std::iter::repeat_n('─', fill));
        frame.push_str(RESET);
    }
    let text_width = cols - TEXT_COL;
    let overflow = count > items && items > 1;
    let shown = items - usize::from(overflow);
    let skip = count - shown;
    let mut row = top + header;
    if overflow {
        let note = format!("+{skip} earlier (all sent together)");
        let note = if note.width() <= text_width {
            note
        } else {
            format!("+{skip} earlier")
        };
        write!(
            frame,
            "\x1b[{row};1H{BASE}\x1b[K   {MUTED}{}{RESET}",
            crate::wizard::fit(&note, text_width)
        )
        .unwrap();
        row += 1;
    }
    for steer in &chat.steers[skip..] {
        let single = clean(&steer.draft).replace('\n', " ↵ ");
        let body = if count > 1 && items == 1 {
            format!("+{skip} {}", single.trim())
        } else {
            single.trim().to_owned()
        };
        let line = crate::wizard::fit(&body, text_width);
        write!(
            frame,
            "\x1b[{row};1H{BASE}\x1b[K {ACCENT}↳{BASE} {MUTED}{line}{RESET}"
        )
        .unwrap();
        row += 1;
    }
}

fn draw_suggestions(
    frame: &mut String,
    chat: &Chat,
    top: usize,
    height: usize,
    cols: usize,
    count: usize,
) {
    let selected = chat.selected_suggestion();
    // Keep the command first on short screens, then shortcuts and the heading.
    let header = usize::from(height >= 3);
    let items = height.saturating_sub(1 + header).clamp(1, 6).min(count);
    let gaps = height.saturating_sub(header + items + 1);
    let start = top + header + usize::from(gaps >= 3);
    let footer = start + items + usize::from(gaps >= 1);
    for row in top..top + height {
        if !(start..start + items).contains(&row) {
            write!(frame, "\x1b[{row};1H{BASE}\x1b[K").unwrap();
        }
    }
    if header > 0 {
        let prefix = if cols >= 18 { " ─ Commands " } else { " " };
        write!(frame, "\x1b[{top};1H{MUTED}{prefix}").unwrap();
        frame.extend(std::iter::repeat_n('─', cols - prefix.width() - 1));
        frame.push_str(RESET);
    }
    let first = (selected + 1).saturating_sub(items);
    let rows = chat.suggestions().skip(first).take(items);
    for (i, (name, description)) in rows.enumerate() {
        let active = first + i == selected;
        let marker = if active { "›" } else { " " };
        let style = if active { "\x1b[1;33m" } else { BASE };
        let name = crate::wizard::fit(name, cols - TEXT_COL);
        write!(
            frame,
            "\x1b[{};1H{BASE}\x1b[K{style} {marker} {name}",
            start + i
        )
        .unwrap();
        let space = cols.saturating_sub(TEXT_COL + name.width() + 3);
        if space >= 8 {
            let desc = crate::wizard::fit(description, space);
            write!(frame, "{BASE}{MUTED}   {desc}").unwrap();
        }
        frame.push_str(RESET);
    }
    if height > items {
        write!(frame, "\x1b[{footer};4H{BASE}").unwrap();
        let position = if count > 1 {
            format!("{}/{count}", selected + 1)
        } else {
            String::new()
        };
        let width = cols - TEXT_COL;
        let budget = width.saturating_sub(if count > 1 { position.len() + 3 } else { 0 });
        let hints = [
            ("↑↓", "select"),
            ("Tab", "complete"),
            ("Enter", "run"),
            ("Esc", "close"),
        ];
        let hints = &hints[usize::from(count == 1)..];
        let full_width = hints
            .iter()
            .map(|(key, label)| key.width() + 1 + label.len())
            .sum::<usize>()
            + 3 * (hints.len() - 1);
        let mut used = 0;
        for &(key, label) in hints {
            let gap = if used == 0 {
                ""
            } else if full_width <= budget {
                "   "
            } else {
                " "
            };
            if used + gap.len() + key.width() > budget {
                break;
            }
            write!(frame, "{gap}{key}").unwrap();
            used += gap.len() + key.width();
            if full_width <= budget {
                write!(frame, "{MUTED} {label}{BASE}").unwrap();
                used += label.len() + 1;
            }
        }
        if count > 1 && position.len() <= width {
            let gap = if used > 0 { "   " } else { "" };
            write!(frame, "{gap}\x1b[1m{position}").unwrap();
        }
        frame.push_str(RESET);
    }
}

fn composer_limit(rows: usize) -> usize {
    match rows {
        0..=5 => 1,
        6..=11 => 2,
        12..=19 => 3,
        _ => rows * 2 / 5,
    }
}

impl Renderer {
    pub fn reset_session(&mut self) {
        let surface = self.history.surface.take();
        let shimmer_style = self.shimmer_style;
        *self = Self::default();
        self.history.surface = surface;
        self.shimmer_style = shimmer_style;
    }

    pub fn set_color_level(&mut self, level: shimmer::ColorLevel) {
        if self.shimmer_style.level != level {
            self.shimmer_style.level = level;
            self.size = (0, 0);
        }
    }

    pub fn set_shimmer_tick(&mut self, tick: u64) {
        self.shimmer_tick = tick;
    }

    pub fn set_accent(&mut self, rgb: [u8; 3]) {
        if self.shimmer_style.accent != Some(rgb) {
            self.shimmer_style.accent = Some(rgb);
            self.size = (0, 0);
        }
    }

    // Match Codex's user message and composer tint, preserving the terminal foreground.
    pub fn set_background(&mut self, [r, g, b]: [u8; 3]) {
        let light = shimmer::is_light_rgb([r, g, b]);
        self.shimmer_style.light = light;
        let [r, g, b] = [r, g, b].map(|c| {
            let c = u16::from(c);
            if light {
                c * 96 / 100
            } else {
                (c * 88 + 255 * 12) / 100
            }
        });
        self.history.surface = Some(format!("\x1b[0;48;2;{r};{g};{b}m"));
        self.size = (0, 0); // Repaint history if the reply came after the first frame.
    }

    // Resolve clicks against the frame the user saw, before processing scroll.
    pub fn copy_target(&self, chat: &mut Chat) -> Option<usize> {
        let latest = std::mem::take(&mut chat.copy_latest);
        let view = self.viewport;
        let first = view.height.saturating_sub(view.total);
        let message = |row: usize| {
            if !(first..view.height).contains(&row) {
                return None;
            }
            let (id, start) = self.history.start(view.top + row - first);
            self.history.copy_row(chat, id, start, row).then_some(id)
        };
        if latest {
            return (first..view.height).rev().find_map(message);
        }
        let col = copy_column(self.size.0)?;
        chat.scroll.iter().rev().find_map(|action| match *action {
            Scroll::Press {
                col: x,
                row,
                ctrl: false,
            } if x.abs_diff(col) <= 1 => message(row),
            _ => None,
        })
    }

    pub fn image_at(&self, col: usize, row: usize) -> Option<&Path> {
        self.links
            .iter()
            .find(|link| link.row == row && link.columns.contains(&col))
            .map(|link| link.path.as_path())
    }

    pub fn render(&mut self, chat: &mut Chat, size: (usize, usize)) -> &str {
        let (cols, rows) = size;
        let frame = &mut self.frame;
        frame.clear();
        let inline = chat.picker.as_ref().and_then(|p| p.inline_command());
        let choices_open = inline.is_some();
        let mut resized = self.size != size || self.choices_open != choices_open;
        self.choices_open = choices_open;
        self.size = size;
        let too_small = cols < 8 || rows < 3;
        let fullscreen_picker = chat.picker.is_some() && !choices_open;
        if !too_small && !fullscreen_picker && chat.panel.is_some() {
            self.resume_frame = None;
            self.chrome = None;
            self.links.clear();
            frame.push_str("\x1b[?25l");
            let next = agents::draw(chat, cols, rows);
            next.paint(frame, self.agents_frame.as_ref().filter(|_| !resized));
            self.agents_frame = Some(next);
            return frame;
        }
        if !too_small && fullscreen_picker {
            self.agents_frame = None;
            self.chrome = None;
            self.links.clear();
            let mut next = String::new();
            resume::draw(&mut next, chat, cols, rows);
            if !resized && self.resume_frame.as_deref() == Some(next.as_str()) {
                return frame;
            }
            frame.push_str("\x1b[?25l");
            frame.push_str(&next);
            self.resume_frame = Some(next);
            return frame;
        }
        if self.agents_frame.take().is_some() || self.resume_frame.take().is_some() {
            resized = true; // Restore the underlying screen after leaving the overlay.
        }
        if resized {
            self.chrome = None;
            self.links.clear();
            frame.push_str("\x1b[?25l");
            frame.push_str(BASE);
            frame.push_str("\x1b[H\x1b[2J");
            frame.push_str(RESET);
        }
        if too_small {
            self.chrome = None;
            if frame.is_empty() {
                frame.push_str("\x1b[?25l");
            }
            return frame;
        }
        let width = cols - TEXT_COL;
        let draft = &mut self.draft;
        chat.composer.width = width;
        draft_rows(&chat.draft, width, draft);
        let line = draft.partition_point(|&start| start <= chat.cursor) - 1;
        let column = TEXT_COL + chat.draft[draft[line]..chat.cursor].width();
        let old_lines = self.footer_lines;
        let totals = chat.displayed_totals();
        let footer_dirty = resized
            || self.viewport.waiting != chat.waiting
            || self.pending_steers != chat.steers.len()
            || self.running_agents != chat.running_agents
            || self.usage != chat.usage
            || self.estimate != chat.estimate
            || self.committed_requests != chat.totals.cache_requests
            || self.totals != totals
            || self.effort != chat.effort
            || self.status != chat.status
            || self.context_window != chat.context_window;
        if let Some(picker) = &mut chat.picker {
            if frame.is_empty() {
                frame.push_str("\x1b[?25l");
            }
            self.footer_lines = choices::draw(frame, picker, cols, rows);
        } else if footer_dirty {
            if frame.is_empty() {
                frame.push_str("\x1b[?25l");
            }
            self.pending_steers = chat.steers.len();
            self.running_agents = chat.running_agents;
            self.footer_lines = footer(frame, chat, cols, rows);
            self.usage = chat.usage;
            self.estimate = chat.estimate;
            self.committed_requests = chat.totals.cache_requests;
            self.totals = totals;
            self.effort.clone_from(&chat.effort);
            self.status.clone_from(&chat.status);
            self.context_window = chat.context_window;
        }
        let pad = usize::from(rows >= 12);
        let panel_cap = {
            // At most 60% of the terminal, and always leave the divider,
            // the pad rows and one history row above the footer.
            let cap = (rows * 6 / 10).max(1);
            let available = rows.saturating_sub(self.footer_lines + 2 * pad + 1);
            cap.min(available).max(1)
        };
        // The panel clamps an over-tall page to a scrollable window sized from
        // the exact remaining budget; report it before asking for the frame.
        let panel_height = chat.composer_panel.as_mut().map(|panel| {
            panel.set_rows(rows);
            panel.set_max_height(panel_cap);
            panel.desired_height_at(width)
        });
        let height = match panel_height {
            Some(desired) => desired.min(panel_cap).max(1),
            None => draft.len().min(composer_limit(rows)),
        };
        let divider = rows - self.footer_lines - height - pad;
        let composer = &mut chat.composer;
        composer.area = divider..divider + height;
        composer.padding = pad;
        composer.max_top = match panel_height {
            Some(desired) => desired.saturating_sub(height),
            None => draft.len() - height,
        };
        composer.top = composer.top.min(composer.max_top);
        if resized {
            composer.manual = false;
        }
        if panel_height.is_some() {
            // The panel owns its own scroll offset; never follow the caret.
            composer.manual = false;
            composer.top = 0;
        } else if !composer.manual {
            composer.top = composer.top.clamp((line + 1).saturating_sub(height), line);
        }
        // Reuse the divider for the menu footer and keep one history row.
        let available = divider - 1 - pad;
        let count = chat.suggestions().count();
        let menu_height = if count == 0 {
            0
        } else {
            (count.min(6) + 5).min(available)
        };
        let steer_height = if panel_height.is_none() && menu_height == 0 && !chat.steers.is_empty()
        {
            let budget = available.saturating_sub(1);
            if budget == 0 {
                0
            } else if budget == 1 {
                1
            } else {
                (1 + chat.steers.len().min(4)).min(budget)
            }
        } else {
            0
        };
        let visible = available - menu_height.saturating_sub(1) - steer_height;
        let layout_changed = resized
            || old_lines != self.footer_lines
            || self.viewport.height != visible
            || self.menu_height != menu_height
            || self.steer_height != steer_height;
        self.menu_height = menu_height;
        self.steer_height = steer_height;
        let chat_width = if copy_column(cols).is_some() {
            width - COPY_GUTTER
        } else {
            width
        };
        // A replacement stream may reuse the same message ID and byte length.
        if self.viewport.retry_epoch != chat.retry_epoch && self.history.stream.is_some() {
            self.history = History {
                surface: self.history.surface.take(),
                top: self.history.top,
                ..Default::default()
            };
        }
        self.history.layout_exec(chat, cols, visible, chat_width);
        self.history
            .update(chat, chat_width, rows >= 8 && cols >= 10 && visible > 1);
        self.history.reveal_exec(chat, visible);
        let (top, total) = self
            .history
            .position(chat, visible, divider..divider + height);
        let first = chat.composer.top;
        let bar = thumb(first, draft.len(), height);
        let viewport = Viewport {
            exec_epoch: self.history.inspector.epoch,
            top,
            total,
            height: visible,
            waiting: chat.waiting,
            retry_epoch: chat.retry_epoch,
            stream: self.history.stream,
            feedback: self.feedback,
            shimmer_tick: self.shimmer_tick,
            pending_epoch: chat.pending_epoch,
        };
        let shimmer = shimmer::ShimmerFrame {
            tick: self.shimmer_tick,
            style: self.shimmer_style,
        };
        let hidden = if panel_height.is_some() {
            // The panel renders its own headers and hints: no draft markers.
            (0, 0)
        } else {
            (first, chat.composer.max_top - first)
        };
        let selected_suggestion = chat.selected_suggestion();
        if !footer_dirty
            && !choices_open
            && panel_height.is_none()
            && !layout_changed
            && self.hidden == hidden
            && viewport.only_animated_changed(self.viewport)
            && self
                .chrome
                .as_ref()
                .is_some_and(|cached| cached.matches(chat, first, selected_suggestion, count))
        {
            let pending_changed = self.viewport.pending_epoch != viewport.pending_epoch;
            self.viewport = viewport;
            frame.push_str("\x1b[?25l");
            if !viewport.draw_animated_rows(
                cols,
                &self.history,
                chat,
                frame,
                shimmer,
                pending_changed,
            ) {
                frame.clear();
                return frame;
            }
            if (first..first + height).contains(&line) {
                write!(
                    frame,
                    "\x1b[{};{column}H\x1b[?25h",
                    divider + 1 + line - first
                )
                .unwrap();
            }
            return frame;
        }
        if frame.is_empty() {
            frame.push_str("\x1b[?25l");
        }
        // Draft rows are always redrawn. History links move with retained scroll rows.
        self.links.retain(|link| link.row < self.viewport.height);
        if resized || self.viewport != viewport {
            let previous = if resized {
                Viewport::default()
            } else {
                self.viewport
            };
            viewport.draw(
                previous,
                cols,
                &self.history,
                chat,
                (frame, &mut self.links),
                shimmer,
            );
            self.viewport = viewport;
        }
        let surface = self.history.surface.as_deref().unwrap_or(BASE);
        let sep_row = visible + steer_height + 1;
        if layout_changed && pad > 0 {
            write!(frame, "\x1b[{sep_row};1H{BASE}\x1b[K{RESET}").unwrap();
        }
        if layout_changed || self.hidden != hidden {
            self.hidden = hidden;
            if pad > 0 {
                for (row, arrow, count) in [
                    (divider, '↑', hidden.0),
                    (divider + height + 1, '↓', hidden.1),
                ] {
                    write!(frame, "\x1b[{row};1H{surface}\x1b[K").unwrap();
                    if count > 0 {
                        let label = if cols >= 20 {
                            format!(
                                "{arrow} {count} {}",
                                if count == 1 { "line" } else { "lines" }
                            )
                        } else {
                            format!("{arrow}{count}")
                        };
                        let col = cols.saturating_sub(label.width() + 1).max(1);
                        write!(frame, "\x1b[{col}G{MUTED}{label}").unwrap();
                    }
                    frame.push_str(RESET);
                }
            } else {
                write!(frame, "\x1b[{sep_row};1H{BASE}\x1b[K").unwrap();
                if hidden != (0, 0) {
                    let label = format!("↑{} ↓{}", hidden.0, hidden.1);
                    if label.width() < cols {
                        write!(frame, "{MUTED} {label}").unwrap();
                    }
                }
                frame.push_str(RESET);
            }
        }
        if steer_height > 0 {
            draw_steers(frame, chat, visible + 1, steer_height, cols);
        }
        if menu_height > 0 {
            draw_suggestions(frame, chat, visible + 1, menu_height, cols, count);
        }
        if let Some(panel) = &mut chat.composer_panel {
            self.chrome = None;
            // The panel replaces the whole composer block: background and
            // erase-to-eol per row, no prompt gutter, no placeholder, no
            // caret. Its own lines already carry header/hints/status.
            let lines = panel.lines(width);
            // A page clamped to the window still has hidden lines: draw the
            // scrollbar strictly beside the panel's scrollable row range.
            let sb = panel.scrollbar(width, height);
            panel.set_bounds(divider, height, sb.top, width);
            let bar = thumb(sb.top, sb.total, sb.visible);
            for row in 0..height {
                write!(frame, "\x1b[{};1H{surface}\x1b[K", divider + 1 + row).unwrap();
                if let Some(text) = lines.get(row) {
                    frame.push_str(text);
                }
                if !bar.is_empty() && row >= sb.start_row && row < sb.start_row + sb.visible {
                    let glyph = if bar.contains(&(row - sb.start_row)) {
                        "┃"
                    } else {
                        "│"
                    };
                    write!(frame, "\x1b[{cols}G{MUTED}{glyph}").unwrap();
                }
                frame.push_str(RESET);
            }
            return frame;
        }
        let command = chat.command_range();
        for i in first..first + height {
            let end = draft.get(i + 1).copied().unwrap_or(chat.draft.len());
            write!(frame, "\x1b[{};1H{surface}\x1b[K", divider + 1 + i - first).unwrap();
            if i == first {
                prompt(frame, surface);
            } else {
                frame.push_str("   ");
            }
            if let Some(command) = inline {
                write!(
                    frame,
                    "{COMMAND}{}{surface}",
                    crate::wizard::fit(command, width)
                )
                .unwrap();
                if width >= 20 {
                    let active = compact(chat.status.as_deref().unwrap_or("local"), width - 10);
                    write!(frame, "{MUTED}   {active}").unwrap();
                }
            } else if chat.draft.is_empty() {
                // Local mode (a configuration exists but resolves to no model)
                // shows a one-line hint instead of the plain placeholder.
                let placeholder = placeholder(chat);
                if width >= placeholder.width() + 2 {
                    write!(frame, "\x1b[2m{placeholder}").unwrap();
                }
            } else {
                let text = chat.draft[draft[i]..end].trim_end_matches('\n');
                // Only leading whitespace can precede a command. Keep the rest
                // of the row on the normal attachment/link rendering path.
                let mut consumed = 0;
                if let Some(token) = &command
                    && token.start < draft[i] + text.len()
                    && token.end > draft[i]
                {
                    let start = token.start.saturating_sub(draft[i]);
                    consumed = (token.end - draft[i]).min(text.len());
                    frame.push_str(&text[..start]);
                    frame.push_str(COMMAND);
                    frame.push_str(&text[start..consumed]);
                    frame.push_str(surface);
                }
                linked_text(
                    frame,
                    &mut self.links,
                    (
                        divider + i - first,
                        TEXT_COL + text[..consumed].width(),
                        surface,
                    ),
                    &text[consumed..],
                    draft[i] + consumed,
                    chat.images(None),
                    None,
                );
            }
            if !bar.is_empty() {
                let glyph = if bar.contains(&(i - first)) {
                    "┃"
                } else {
                    "│"
                };
                write!(frame, "\x1b[{cols}G{MUTED}{glyph}").unwrap();
            }
            frame.push_str(RESET);
        }
        if choices_open {
            self.chrome = None;
        } else {
            self.chrome.get_or_insert_with(ChromeCache::default).update(
                chat,
                first,
                selected_suggestion,
                count,
            );
        }
        if choices_open || !(first..first + height).contains(&line) {
            return frame;
        }
        write!(
            frame,
            "\x1b[{};{column}H\x1b[?25h",
            divider + 1 + line - first
        )
        .unwrap();
        frame
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SURFACE: &str = "\x1b[0;48;2;30;30;30m";

    #[test]
    fn slash_suggestions_use_the_divider_and_restore_history() {
        let mut chat = Chat::default();
        chat.messages.push(('●', "latest".into()));
        let mut renderer = Renderer::default();
        let size = (100, 20);
        renderer.render(&mut chat, size);
        let height = renderer.viewport.height;
        chat.input(b"/");
        let frame = renderer.render(&mut chat, size);
        assert!(frame.contains("› /agents"));
        assert!(frame.contains("Compact the supervisor's context now"));
        assert!(frame.contains("Edit global configuration settings"));
        assert!(frame.contains("Adjust thinking effort for the active model"));
        assert!(frame.contains("Exit Nexi"));
        let heading = format!(" ─ Commands {}{RESET}", "─".repeat(87));
        assert!(frame.find(&heading).unwrap() < frame.find("› /agents").unwrap());
        assert!(frame.contains(&format!("Tab{MUTED} complete")));
        assert!(frame.contains("↑↓"));
        assert!(frame.contains(&format!("\x1b[{height};4H{BASE}")));
        assert!(frame.contains(&format!("\x1b[1m1/11{RESET}")));
        assert!(!frame.contains(&format!("\x1b[1m1/1{RESET}")));
        assert!(!frame.contains(COMMAND));
        chat.input(b"\x1b[A");
        assert!(
            renderer
                .render(&mut chat, size)
                .contains("Manage providers and models")
        );
        chat.input(b"\x1b[B");
        for n in 0..9 {
            chat.commands.register(&format!("/test{n}"), "test", |_| {});
        }
        chat.input(b"\x1b[A");
        let frame = renderer.render(&mut chat, size);
        assert!(frame.contains("\x1b[1;33m › /test8"));
        let total = chat.suggestions().count();
        assert!(frame.contains(&format!("\x1b[1m{total}/{total}")));
        assert!(!frame.contains("/test2"));
        let footer = format!("\x1b[{height};4H{BASE}↑↓{MUTED} select");
        assert!(frame.contains(&footer));
        assert_eq!(renderer.viewport.height, height - 10);
        chat.input(b"\x1b[B");
        let frame = renderer.render(&mut chat, size);
        assert!(frame.contains(&footer));
        assert!(frame.contains(&format!("\x1b[1m1/{total}")));
        assert!(frame.contains("› /agents"));
        let narrow = renderer.render(&mut chat, (30, 12));
        assert!(narrow.contains("─ Commands ─"));
        assert!(narrow.contains("↑↓ Tab Enter Esc"));
        assert!(narrow.contains(&format!("\x1b[1m1/{total}")));
        renderer.render(&mut chat, size);
        chat.input(b"\x1b");
        assert!(chat.expire_escape());
        let frame = renderer.render(&mut chat, size);
        assert!(frame.contains("latest"));
        assert!(!frame.contains("─ Commands"));
        assert_eq!(renderer.viewport.height, height);
        for rows in 3..=20 {
            chat.input(b"\x03/");
            assert!(renderer.render(&mut chat, (8, rows)).contains("› /ag…"));
        }
    }

    #[test]
    fn slash_highlight_preserves_wrap_arguments_and_attachment_columns() {
        let mut chat = Chat::default();
        let mut renderer = Renderer::default();
        renderer.set_background([0; 3]);
        chat.input(b"/prov\t");
        let frame = renderer.render(&mut chat, (9, 20));
        assert!(frame.contains(&format!("{COMMAND}/prov{SURFACE}")));
        assert!(frame.contains(&format!("{COMMAND}ider{SURFACE}")));
        assert!(!frame.contains("Manage providers"));
        chat.input(b" arg ");
        chat.attach_image(1, "/tmp/s.png".into());
        let frame = renderer.render(&mut chat, (80, 24));
        assert!(frame.contains(&format!("{COMMAND}/provider{SURFACE} arg ")));
        assert_eq!(
            renderer.links[0].columns.start,
            TEXT_COL + "/provider arg ".len()
        );
        assert_eq!(chat.draft, "/provider arg [#image 1]");
    }

    #[test]
    fn terminal_background_is_default_until_a_reply_repaints_both_surfaces() {
        let mut chat = Chat::default();
        chat.input(b"hello\r");
        chat.messages.push(('●', "`answer`".into()));
        let mut renderer = Renderer::default();
        let size = (60, 20);
        let plain = renderer.render(&mut chat, size);
        assert!(!plain.contains("48;") && !plain.contains("38;2;"));
        for (color, tint) in [
            ([255; 3], "\x1b[0;48;2;244;244;244m"),
            ([10, 20, 30], "\x1b[0;48;2;39;48;57m"),
        ] {
            renderer.set_background(color);
            let frame = renderer.render(&mut chat, size);
            assert_eq!(frame.matches(&format!("{ACCENT}›{tint} ")).count(), 2);
            assert!(frame.contains(&format!("●{BASE} \x1b[1;32manswer")));
            assert!(frame.contains(&format!("{BASE}\x1b[H\x1b[2J")));
        }
    }

    #[test]
    fn copy_targets_only_message_icons_and_shows_feedback() {
        let mut chat = Chat::default();
        chat.input(b"**test**\r");
        chat.messages.push(('●', "hello\nworld".into()));
        chat.messages.push(('!', "error".into()));
        let mut r = Renderer::default();
        let size = (50, 20);
        assert_eq!(r.render(&mut chat, size).matches('⧉').count(), 2);
        let first = r.viewport.height - r.viewport.total;
        for (offset, col, expected) in [
            (1, 48, Some(0)),
            (2, 48, None),
            (3, 48, None),
            (4, 47, Some(1)),
            (4, 50, None),
            (5, 48, None),
            (6, 48, None),
            (7, 48, None),
        ] {
            chat.input(
                format!(
                    "\x1b[<0;{col};{}M\x1b[<0;{col};{}m",
                    first + offset + 1,
                    first + offset + 1
                )
                .as_bytes(),
            );
            assert_eq!(r.copy_target(&mut chat), expected);
            r.render(&mut chat, size);
        }
        assert_eq!(chat.copy_text(0), "**test**");
        assert_eq!(chat.copy_text(1), "hello\nworld");
        r.feedback = Some((1, true));
        let frame = r.render(&mut chat, size);
        assert_eq!(frame.matches('✓').count(), 1);
        assert_eq!(frame.matches('⧉').count(), 1);
        r.feedback = Some((0, false));
        assert!(r.render(&mut chat, size).contains('×'));
        r.feedback = None;
        assert_eq!(r.render(&mut chat, size).matches('⧉').count(), 2);
    }

    #[test]
    fn copy_scrolled_message_includes_full_paste_and_preserves_image_label() {
        let mut chat = Chat::default();
        let pasted = "a\n".repeat(40);
        chat.insert_paste(pasted.clone().into_bytes());
        chat.attach_image(1, "/tmp/a.png".into());
        chat.input(b"\r");
        chat.messages.push(('●', "test\n".repeat(40)));
        let mut r = Renderer::default();
        assert_eq!(r.render(&mut chat, (40, 15)).matches('⧉').count(), 1);
        chat.input(b"\x1b[<0;38;1M");
        assert_eq!(r.copy_target(&mut chat), Some(1));
        chat.scroll.push(Scroll::Top);
        r.render(&mut chat, (40, 15));
        chat.input(b"\x1b[<0;38;2M");
        assert_eq!(r.copy_target(&mut chat), Some(0));
        assert_eq!(chat.copy_text(0), format!("{pasted}[#image 1]"));
        r.render(&mut chat, (40, 15));
        for key in ["\x07", "\x1b[103;5u", "\x1b[27;5;103~"] {
            chat.input(key.as_bytes());
            assert_eq!(r.copy_target(&mut chat), Some(1));
        }
    }

    #[test]
    fn tables_resize_for_both_roles_with_bubble_padding() {
        let mut chat = Chat::default();
        let mut renderer = Renderer::default();
        for role in ['›', '●'] {
            chat.messages.push((
                role,
                "Name | Result\n---|---\n`abcdefghijk` | **Done**".into(),
            ));
        }
        for cols in [60, 22, 14, 60] {
            renderer.render(&mut chat, (cols, 32));
            for id in 0..2 {
                let doc = &renderer.history.documents[&id];
                assert_eq!(doc.text.contains('┼'), cols != 14);
                if cols != 14 {
                    assert_eq!(
                        doc.text.lines().next().unwrap().width(),
                        20.min(cols - TEXT_COL - COPY_GUTTER)
                    );
                }
            }
        }
    }

    #[test]
    fn markdown_formats_both_roles_without_changing_the_prompt() {
        let mut chat = Chat::default();
        chat.status = Some("test".into());
        let mut r = Renderer::default();
        r.set_background([0; 3]);
        chat.input(b"**hello**");
        assert!(r.render(&mut chat, (60, 24)).contains("**hello**"));
        chat.input(b"\r");
        assert_eq!(chat.submission.as_ref().unwrap().text, "**hello**");
        chat.waiting = false;
        chat.messages.push(('●', "*answer*".into()));
        let frame = r.render(&mut chat, (60, 24));
        assert!(frame.contains(&format!("\x1b[1mhello{RESET}{SURFACE}")));
        assert!(frame.contains(&format!("\x1b[3manswer{RESET}{BASE}")));
        assert_eq!(chat.messages[1].1, "*answer*");
    }

    #[test]
    fn image_scroll_keeps_the_click_target_on_the_label() {
        let mut chat = Chat::default();
        let mut r = Renderer::default();
        chat.messages.push(('●', "line\n".repeat(30)));
        chat.attach_image(1, "/tmp/image.png".into());
        chat.input(b"\r");
        r.render(&mut chat, (60, 24));
        let row = r.links[0].row;
        chat.scroll.push(Scroll::Lines(-1));
        r.render(&mut chat, (60, 24));
        assert!(r.image_at(4, row).is_none());
        assert_eq!(r.image_at(4, row + 1), Some(Path::new("/tmp/image.png")));
    }

    #[test]
    fn list_continuations_align_for_both_roles_and_preserve_copy_text() {
        let mut chat = Chat::default();
        let mut renderer = Renderer::default();
        let source = "- **alpha** beta gamma delta epsilon zeta";
        for mark in ['›', '●'] {
            chat.messages.push((mark, source.into()));
        }
        for cols in [24, 100, 24] {
            renderer.render(&mut chat, (cols, 24));
            for id in 0..2 {
                let doc = &renderer.history.documents[&id];
                assert_eq!(doc.indents.is_empty(), cols == 100);
                assert!(doc.indents.values().all(|&n| n == 2));
                assert_eq!(chat.copy_text(id), source);
            }
        }
    }

    #[test]
    fn list_image_hitbox_includes_the_hanging_indent() {
        let mut chat = Chat::default();
        let mut r = Renderer::default();
        chat.input(b"- see this image ");
        chat.attach_image(1, "/tmp/list.png".into());
        chat.input(b"\r");
        r.render(&mut chat, (26, 24));
        assert_eq!(r.links[0].columns.start, TEXT_COL + 2);
        let row = r.links[0].row;
        assert_eq!(r.image_at(TEXT_COL, row), None);
        assert_eq!(
            r.image_at(TEXT_COL + 2, row),
            Some(Path::new("/tmp/list.png"))
        );
    }

    #[test]
    fn image_hitboxes_follow_markdown_wrap_and_resize() {
        let mut chat = Chat::default();
        let mut r = Renderer::default();
        r.set_background([0; 3]);
        let path = Path::new("/tmp/a #b.png");
        chat.input("**界** ".as_bytes());
        chat.attach_image(1, path.into());
        chat.input(b" [#image 1]");
        assert!(
            r.render(&mut chat, (60, 24))
                .contains("file:///tmp/a%20%23b.png")
        );
        assert_eq!(r.links.len(), 1);
        assert_eq!(r.frame.matches("\x1b[4m").count(), 1);
        assert!(r.frame.contains(&format!("{RESET}{SURFACE} [#image 1]")));
        assert_eq!(r.links[0].columns, 11..21);
        chat.input(b"\r");
        r.render(&mut chat, (60, 24));
        assert_eq!(r.links.len(), 1);
        assert_eq!(r.frame.matches("\x1b[4m").count(), 1);
        assert!(r.frame.contains(&format!("{RESET}{SURFACE} [#image 1]")));
        assert_eq!(r.links[0].columns, 7..17);
        let row = r.links[0].row;
        assert_eq!(r.image_at(17, row), None);
        chat.input(format!("\x1b[<16;7;{}M", row + 1).as_bytes());
        let (col, row) = chat.link_click.unwrap();
        assert_eq!(r.image_at(col, row), Some(path));
        r.render(&mut chat, (13, 24));
        assert!(r.links.len() > 1);
        assert_eq!(r.links.iter().map(|l| l.columns.len()).sum::<usize>(), 10);
        r.render(&mut chat, (6, 2));
        assert!(r.links.is_empty());
    }
    #[test]
    fn page_keys_move_in_overflowing_composer_and_leave_history_alone() {
        let mut chat = Chat::default();
        let mut r = Renderer::default();
        chat.input(b"aa\nbb\ncc\ndd\nee\nff");
        r.render(&mut chat, (60, 16));
        chat.input(b"\x1b[5;129~");
        assert_eq!(chat.cursor, 11);
        r.render(&mut chat, (60, 16));
        chat.input(b"\x1b[57354u");
        assert_eq!(chat.cursor, 5);
        chat.input(b"\x1b[6~\x1b[57355u");
        assert_eq!(chat.cursor, chat.draft.len());
        assert!(chat.scroll.is_empty());
        chat.input(b"\x1b[5;5~\x1b[6;5~");
        assert_eq!(chat.scroll, [Scroll::Page(-1), Scroll::Page(1)]);
    }
    #[test]
    fn composer_grows_with_terminal_height_before_scrolling() {
        let mut chat = Chat::default();
        let mut r = Renderer::default();
        chat.input(format!("\x1b[200~{}last\x1b[201~", "line\n".repeat(19)).as_bytes());
        for (rows, height) in [(43, 17), (60, 20), (24, 9)] {
            r.render(&mut chat, (191, rows));
            assert_eq!(chat.composer.area.len(), height);
            assert_eq!(r.hidden, (20 - height, 0));
        }
    }

    #[test]
    fn composer_hidden_counts_and_click_after_scrolling() {
        let mut chat = Chat::default();
        let mut r = Renderer::default();
        chat.input(b"one\ntwo\nthree\nfour\nfive\nsix\nseven\neight");
        let size = (60, 16);
        assert!(r.render(&mut chat, size).contains("↑ 5 lines"));
        chat.input(b"\x1b[<64;5;13M");
        let frame = r.render(&mut chat, size);
        assert!(frame.contains("↑ 2 lines") && frame.contains("↓ 3 lines"));
        chat.input(b"\x1b[<0;5;13M\x1b[<0;5;13mX");
        assert!(chat.draft.contains("fXour"));
        assert!(r.render(&mut chat, size).ends_with("\x1b[13;6H\x1b[?25h"));
        chat.input(b"\x1b[1;129A\x1b[1;129C\x1b[1;129B\x1b[1;129D");
        assert_eq!(chat.cursor, "one\ntwo\nthree\nfX".len());
        chat.input(b"\r");
        let frame = r.render(&mut chat, size);
        assert!(!frame.contains("lines"));
        assert_eq!(r.hidden, (0, 0));
    }
    #[test]
    fn composer_arrow_variants() {
        for left in [
            "\x1b[D",
            "\x1bOD",
            "\x1b[1;129D",
            "\x1b[1;129:2D",
            "\x1b[57350;129u",
        ] {
            let mut chat = Chat::default();
            chat.input(b"abcd");
            chat.input(left.as_bytes());
            assert_eq!(chat.cursor, 3, "{left:?}");
        }
    }

    #[test]
    fn composer_click_scrolled_text_and_type() {
        let mut chat = Chat::default();
        let mut r = Renderer::default();
        chat.input("a\nb\nc\nd\ne\n界ab".as_bytes());
        r.render(&mut chat, (80, 24));
        chat.input(b"\x1b[<0;6;22M\x1b[<0;6;22mX");
        r.render(&mut chat, (80, 24));
        assert!(chat.draft.ends_with("界Xab"), "{}", chat.draft);
    }
    #[test]
    fn multiline_input_and_submission_preserve_indentation() {
        for key in [
            "\n",
            "\x1b[13;2u",
            "\x1b[27;2;13~",
            "\x1b[106;5u",
            "\x1b[27;5;106~",
        ] {
            let mut chat = Chat::default();
            chat.status = Some("test".into());
            let mut r = Renderer::default();
            for byte in format!("  hello{key}{key}  世界").bytes() {
                assert!(chat.input(&[byte]));
            }
            assert!(chat.messages.is_empty());
            let frame = r.render(&mut chat, (50, 24));
            assert!(!frame.contains('\n'));
            chat.input(b"\r");
            assert_eq!(
                chat.submission.as_ref().map(|p| p.text.as_str()),
                Some("  hello\n\n  世界")
            );
            assert_eq!(chat.messages.len(), 1);
            let frame = r.render(&mut chat, (50, 24));
            assert!(!frame.contains('\n'));
            assert_eq!(r.history.line(&chat, 2).1, "");
            assert_eq!(r.history.line(&chat, 3).1, "  世界");
            assert!(chat.draft.is_empty());
        }
    }

    #[test]
    fn composer_scroll_follows_edits_and_resize() {
        let mut chat = Chat::default();
        let mut r = Renderer::default();
        chat.input(b"1\n2\n3\n4\n5\n6\n7\n8\n9\n10\n11\n12");
        let size = (80, 24);
        r.render(&mut chat, size);
        assert_eq!(chat.composer.top, 3);
        chat.input(b"\x1b[<64;3;20M");
        assert!(!r.render(&mut chat, size).contains("\x1b[?25h"));
        assert_eq!(chat.composer.top, 0);
        assert_eq!(r.viewport.top, 0);
        chat.input(b"x");
        r.render(&mut chat, size);
        assert_eq!(chat.composer.top, 3);
        chat.input(b"\x1b[<0;80;22M\x1b[<32;78;18M\x1b[<0;78;18m");
        r.render(&mut chat, size);
        assert_eq!(chat.composer.top, 0);
        r.render(&mut chat, (80, 40));
        assert_eq!(chat.composer.max_top, 0);
        r.render(&mut chat, (80, 12));
        assert_eq!(chat.composer.top, 9);
        chat.input(b"\x1b[A\x1b[A\x1b[A");
        r.render(&mut chat, (80, 12));
        assert_eq!(chat.composer.top, 8);
    }

    #[test]
    fn moves_by_display_columns_and_handles_soft_wraps() {
        let mut r = Renderer::default();
        let mut chat = Chat::default();
        r.render(&mut chat, (10, 14));
        chat.input("界z\n\nabc\x1b[A\x1b[A".as_bytes());
        assert_eq!(chat.cursor, "界z".len());
        chat.input(b"\x1b[B\x1b[B");
        assert_eq!(chat.cursor, chat.draft.len());
        chat.input(b"\rabcdefgh\x1b[A");
        assert_eq!(chat.cursor, 2);
        chat.input(b"\x1b[B");
        assert_eq!(chat.cursor, 8);
    }
    #[test]
    fn agent_replies_share_one_spacer_and_keep_wrapped_markdown_aligned() {
        let mut chat = Chat::default();
        let mut r = Renderer::default();
        chat.messages.push(('●', "first".into()));
        r.render(&mut chat, (12, 20));
        chat.messages.push(('●', "**abcdefghij**".into()));
        let frame = r.render(&mut chat, (12, 20));
        assert!(frame.contains("\x1b[1mabcdefgh\x1b[0m"));
        assert!(frame.contains("\x1b[1mij\x1b[0m"));
        let lines = (0..r.viewport.total)
            .map(|row| r.history.line(&chat, row))
            .collect::<Vec<_>>();
        assert_eq!(
            lines,
            [
                (' ', ""),
                ('●', "first"),
                (' ', ""),
                ('●', "abcdefgh"),
                (' ', "ij"),
                (' ', ""),
            ]
        );
        assert_eq!(chat.copy_text(1), "**abcdefghij**");
        r.render(&mut chat, (12, 6));
        assert_eq!(r.viewport.total, 3);
        assert_eq!(r.history.line(&chat, 1), ('●', "abcdefgh"));
        r.render(&mut chat, (80, 24));
        assert_eq!(r.viewport.total, 5);
        assert_eq!(r.history.line(&chat, 3), ('●', "abcdefghij"));
    }

    #[test]
    fn adjacent_user_messages_share_one_padding_row() {
        let mut chat = Chat::default();
        let mut history = History::default();
        for (mark, text) in [
            ('›', "abc界"),
            ('›', "b\nc"),
            ('›', "d"),
            ('●', "ok"),
            ('›', "e"),
        ] {
            chat.messages.push((mark, text.into()));
            history.update(&chat, 10, true);
        }
        for width in [10, 4, 10] {
            history.update(&chat, width, true);
            let lines: Vec<_> = (0..history.indexed + history.extra.len())
                .map(|row| history.line(&chat, row))
                .collect();
            let mut expected = vec![(' ', "")];
            if width == 4 {
                expected.extend([('›', "abc"), (' ', "界")]);
            } else {
                expected.push(('›', "abc界"));
            }
            expected.extend([
                (' ', ""),
                ('›', "b"),
                (' ', "c"),
                (' ', ""),
                ('›', "d"),
                (' ', ""),
                (' ', ""),
                ('●', "ok"),
                (' ', ""),
                (' ', ""),
                ('›', "e"),
                (' ', ""),
            ]);
            assert_eq!(lines, expected);
        }
    }

    #[test]
    fn bubble_padding_wraps_once_and_leaves_original_message_intact() {
        let mut chat = Chat::default();
        chat.input("abcde界d\r".as_bytes());
        let mut r = Renderer::default();
        r.set_background([0; 3]);
        let frame = r.render(&mut chat, (10, 12));
        let (history, composer) = frame.split_once("\x1b[9;1H").unwrap();
        let fill = format!("{SURFACE}\x1b[K");
        assert_eq!(history.matches(&fill).count(), 4);
        assert_eq!(composer.matches(&fill).count(), 3);
        assert!(frame.contains(&format!("\x1b[K {ACCENT}›{SURFACE} abcde")));
        assert!(frame.contains(&format!("\x1b[K {ACCENT}›{SURFACE} ")));
        assert_eq!(r.history.line(&chat, 0), (' ', ""));
        assert_eq!(r.history.line(&chat, 2), (' ', "界d"));
        assert_eq!(r.history.line(&chat, 3), (' ', ""));
        r.render(&mut chat, (80, 12));
        assert_eq!(r.viewport.total, 3);
        assert_eq!(chat.messages[0].1, "abcde界d");
    }
    #[test]
    fn footer_compacts_token_counts_and_keeps_usage_on_the_left() {
        assert_eq!(tokens(999), "999");
        assert_eq!(tokens(1000), "1K");
        assert_eq!(tokens(125400), "125.4K");
        assert_eq!(tokens(999999), "1M");
        let mut chat = Chat::default();
        chat.status = Some("(Riksa) flash".into());
        chat.commit_usage(
            crate::usage::Usage {
                input: Some(31),
                output: Some(32),
                total: Some(63),
                cached: Some(0),
            },
            Default::default(),
        );
        chat.workdir = "~/project".into();
        let mut frame = String::new();
        assert_eq!(footer(&mut frame, &chat, 180, 20), 1);
        assert!(frame.contains(&format!("{ACCENT}(Riksa) flash{MUTED} · thinking default · ↑ {BASE}31{MUTED}  ↓ {BASE}32{MUTED} · {BASE}63{MUTED} tokens")));
        assert!(frame.ends_with(&format!("~/project{RESET}")));
        assert!(!frame.contains("cache"));
    }

    #[test]
    fn context_percentage_saturates_without_altering_token_counts() {
        let mut chat = Chat::default();
        chat.context_window = Some(100);
        chat.update_usage(
            Default::default(),
            crate::usage::Estimate {
                input: Some(110),
                output: Some(2),
                elapsed: Default::default(),
            },
        );
        let mut frame = String::new();
        footer(&mut frame, &chat, 160, 24);
        let plain = frame.replace(BASE, "").replace(MUTED, "");
        assert!(!plain.contains("ctx "), "{plain}");
        assert!(plain.contains("~112 tokens"), "{plain}");

        let mut chat = Chat::default();
        chat.context_window = Some(100);
        chat.commit_usage(
            crate::usage::Usage {
                input: Some(120),
                output: Some(3),
                total: Some(123),
                cached: None,
            },
            Default::default(),
        );
        frame.clear();
        footer(&mut frame, &chat, 160, 24);
        let plain = frame.replace(BASE, "").replace(MUTED, "");
        assert!(plain.contains("ctx 100%"), "{plain}");
        assert!(plain.contains("123 tokens"), "{plain}");
    }

    #[test]
    fn streaming_keeps_reported_context_until_provider_updates_input() {
        use crate::usage::{Estimate, Usage};
        let mut chat = Chat::default();
        chat.context_window = Some(1000);
        chat.commit_usage(
            Usage {
                input: Some(550),
                output: Some(0),
                total: Some(550),
                cached: Some(440),
            },
            Estimate::default(),
        );
        chat.input(b"again\r");
        chat.append_delta("Next");
        chat.update_usage(
            Usage::default(),
            Estimate::fallback(Usage::default(), Some(899), 4, Default::default()),
        );
        let mut frame = String::new();
        footer(&mut frame, &chat, 180, 24);
        let plain = frame.replace(BASE, "").replace(MUTED, "");
        assert!(plain.contains("ctx 55%"), "{plain}");
        assert!(plain.contains("cache 80% · hit 100%"), "{plain}");
        let next = Usage {
            input: Some(560),
            ..Default::default()
        };
        chat.update_usage(next, Estimate::fallback(next, None, 50, Default::default()));
        frame.clear();
        footer(&mut frame, &chat, 180, 24);
        let plain = frame.replace(BASE, "").replace(MUTED, "");
        assert!(plain.contains("ctx 56%"), "{plain}");
        assert!(plain.contains("cache 80% · hit 100%"), "{plain}");
        chat.commit_usage(next, Estimate::default());
        assert_eq!(chat.totals.hit_rate(), Some(50.0));
    }

    #[test]
    fn live_footer_keeps_last_snapshot_until_new_data_arrives() {
        let mut chat = Chat::default();
        chat.status = Some("model".into());
        chat.context_window = Some(1000);
        chat.input(b"hi\r");
        chat.append_delta("Hi!");
        let estimate = crate::usage::Estimate {
            input: Some(2),
            output: Some(5),
            elapsed: std::time::Duration::from_millis(500),
        };
        chat.update_usage(Default::default(), estimate);

        let render = |chat: &mut Chat| {
            Renderer::default()
                .render(chat, (140, 20))
                .replace(BASE, "")
                .replace(MUTED, "")
        };
        let live = render(&mut chat);
        assert!(!live.contains("ctx "));
        assert!(live.contains("↑ ~2  ↓ ~5 · ~7 tokens · ~10 tok/s"));
        chat.update_usage(
            crate::usage::Usage {
                input: Some(31),
                ..Default::default()
            },
            estimate,
        );
        assert!(render(&mut chat).contains("↑ 31  ↓ ~5 · ~36 tokens · ~10 tok/s"));
        chat.finish(Ok(crate::usage::Reply {
            estimate,
            text: "Hi!".into(),
            usage: crate::usage::Usage {
                input: Some(31),
                output: Some(4),
                total: Some(35),
                cached: None,
            },
            effort: None,
        }));
        assert!(render(&mut chat).contains("ctx 3.1% · ↑ 31  ↓ 4 · 35 tokens · 8 tok/s"));
        chat.input(b"again\r");
        assert!(render(&mut chat).contains("ctx 3.1% · ↑ 31  ↓ 4 · 35 tokens · 8 tok/s"));
        chat.finish(Ok(crate::usage::Reply {
            estimate: Default::default(),
            text: "Done".into(),
            usage: crate::usage::Usage {
                input: Some(42),
                ..Default::default()
            },
            effort: None,
        }));
        let fresh = render(&mut chat);
        assert!(fresh.contains("↑ 73  ↓ 4 · 77 tokens"), "{fresh}");
        assert!(
            fresh.contains("ctx 4.2%") && !fresh.contains("tok/s"),
            "{fresh}"
        );

        // A first turn reporting only input hides output, total tokens, and tok/s.
        let mut first_only = Chat::default();
        first_only.status = Some("model".into());
        first_only.finish(Ok(crate::usage::Reply {
            estimate: Default::default(),
            text: "Done".into(),
            usage: crate::usage::Usage {
                input: Some(42),
                ..Default::default()
            },
            effort: None,
        }));
        let only = render(&mut first_only);
        assert!(only.contains("↑ 42"), "{only}");
        assert!(!only.contains("↓ ") && !only.contains("tokens") && !only.contains("tok/s"));
    }

    #[test]
    fn footer_wraps_whole_fields_and_preserves_reported_zeroes() {
        let mut chat = Chat::default();
        chat.status = Some("(Cloud) model".into());
        chat.workdir = "~/project".into();
        let mut frame = String::new();
        assert_eq!(footer(&mut frame, &chat, 80, 24), 1);
        assert!(
            !frame.contains("ctx ")
                && !frame.contains("cache ")
                && !frame.contains("↑ ")
                && !frame.contains("↓ ")
                && !frame.contains("token")
        );
        chat.commit_usage(
            crate::usage::Usage {
                input: Some(100),
                output: Some(0),
                total: None,
                cached: Some(0),
            },
            Default::default(),
        );
        frame.clear();
        assert_eq!(footer(&mut frame, &chat, 100, 24), 1);
        assert!(frame.contains(&format!("↑ {BASE}100{MUTED}  ↓ {BASE}0{MUTED}")));
        assert!(!frame.contains("cache"));
        assert!(!frame.contains("total "));
        frame.clear();
        assert!(footer(&mut frame, &chat, 36, 24) > 1);
        assert!(!frame.contains("cache"));
    }

    #[test]
    fn grabs_thumb_and_releases_outside_track() {
        let mut chat = Chat::default();
        let mut r = Renderer::default();
        for _ in 0..8 {
            chat.input(b"line\r");
        }
        let size = (80, 17);
        r.render(&mut chat, size);
        assert_eq!(r.viewport.top, 5);
        chat.input(b"\x1b[<0;80;9M\x1b[<32;73;3M");
        r.render(&mut chat, size);
        assert_eq!(r.viewport.top, 0);
        chat.input(b"\x1b[<0;73;3m\x1b[<32;80;12M");
        r.render(&mut chat, size);
        assert_eq!(r.viewport.top, 0);
        chat.input(b"\x1b[<0;80;12M");
        r.render(&mut chat, size);
        assert_eq!(r.viewport.top, 5);
        assert!(chat.draft.is_empty());
    }

    #[test]
    fn footer_reports_last_usage_and_escapes_terminal_controls() {
        let mut chat = Chat::default();
        chat.status = Some("(Cloud) model".into());
        chat.workdir = "/test/\x1b[2Jdir".into();
        chat.context_window = Some(2000);
        let mut r = Renderer::default();
        r.set_background([0; 3]);
        chat.input(b"user\r");
        let frame = r.render(&mut chat, (100, 20));
        assert!(frame.matches(SURFACE).count() >= 2);
        assert!(!frame.contains("cache") && !frame.contains("—"));
        chat.finish(Ok(crate::usage::Reply {
            estimate: Default::default(),
            text: "hello".into(),
            effort: Some("high".into()),
            usage: crate::usage::Usage {
                input: Some(400),
                output: Some(100),
                total: Some(500),
                cached: Some(80),
            },
        }));
        let frame = r.render(&mut chat, (100, 20));
        let frame = frame.replace(BASE, "").replace(MUTED, "");
        for part in [
            "ctx 20%",
            "↑ 400",
            "↓ 100",
            "500 tokens",
            "cache 20%",
            "thinking high",
            "(Cloud) model",
            "dir",
        ] {
            assert!(frame.contains(part), "{part}");
        }
        assert!(!frame.contains("\x1b[2J"));
    }

    #[test]
    fn footer_accumulates_multi_turn_totals_and_keeps_per_request_metrics() {
        let mut chat = Chat::default();
        chat.status = Some("(Riksa) model".into());
        chat.context_window = Some(200_000);
        chat.finish(Ok(crate::usage::Reply {
            estimate: crate::usage::Estimate {
                input: None,
                output: None,
                elapsed: std::time::Duration::from_secs(2),
            },
            text: "one".into(),
            usage: crate::usage::Usage {
                input: Some(52_000),
                output: Some(1_000),
                total: Some(53_000),
                cached: Some(26_000),
            },
            effort: None,
        }));
        chat.finish(Ok(crate::usage::Reply {
            estimate: crate::usage::Estimate {
                input: None,
                output: None,
                elapsed: std::time::Duration::from_secs(2),
            },
            text: "two".into(),
            usage: crate::usage::Usage {
                input: Some(52_000),
                output: Some(1_400),
                total: Some(53_400),
                cached: Some(5_200),
            },
            effort: None,
        }));
        let mut frame = String::new();
        footer(&mut frame, &chat, 180, 24);
        let plain = frame.replace(BASE, "").replace(MUTED, "");
        assert!(
            plain.contains(
                "ctx 26% · ↑ 104K  ↓ 2.4K · 106.4K tokens · 700 tok/s · cache 30% · hit 100%"
            ),
            "{plain}"
        );
    }

    #[test]
    fn footer_repaints_when_only_cumulative_cache_changes_and_formats_weighted_rate() {
        let mut chat = Chat::default();
        chat.status = Some("(Riksa) model".into());
        chat.commit_usage(
            crate::usage::Usage {
                input: Some(2_200_000),
                output: Some(100),
                total: Some(2_200_100),
                cached: Some(2_090_000),
            },
            Default::default(),
        );
        chat.commit_usage(
            crate::usage::Usage {
                input: Some(71_800),
                output: Some(20),
                total: Some(71_820),
                cached: Some(3_800),
            },
            Default::default(),
        );
        let mut renderer = Renderer::default();
        let plain = |frame: &str| frame.replace(BASE, "").replace(MUTED, "");
        let first = plain(renderer.render(&mut chat, (180, 24)));
        assert!(first.contains("cache 92.2%"), "{first}");

        // Identical state does not repaint the footer.
        let unchanged = plain(renderer.render(&mut chat, (180, 24)));
        assert!(!unchanged.contains("cache "), "{unchanged}");

        // Changing only totals.cached triggers a footer repaint without changing usage or ↑/↓.
        chat.totals.cached = Some(2_271_800 / 2);
        let updated = plain(renderer.render(&mut chat, (180, 24)));
        assert!(updated.contains("cache 50%"), "{updated}");

        // Changing only totals.actual_input triggers a footer repaint too.
        chat.totals.actual_input = Some(2_271_800 * 2);
        let diluted = plain(renderer.render(&mut chat, (180, 24)));
        assert!(diluted.contains("cache 25%"), "{diluted}");

        // Resetting only cache counters repaints the footer and hides cache while keeping ↑/↓.
        chat.reset_cache();
        assert_eq!(chat.usage.cached, Some(3_800));
        let cleared = plain(renderer.render(&mut chat, (180, 24)));
        assert!(cleared.contains("↑ 2.3M  ↓ 120"), "{cleared}");
        assert!(!cleared.contains("cache "), "{cleared}");
    }

    #[test]
    fn footer_marks_only_estimated_cumulative_fields_and_repaints_on_totals_change() {
        let mut chat = Chat::default();
        chat.status = Some("(Riksa) model".into());
        chat.context_window = Some(100_000);
        let same_usage = crate::usage::Usage {
            input: Some(1_000),
            output: Some(200),
            total: Some(1_200),
            cached: None,
        };
        let mut renderer = Renderer::default();
        chat.commit_usage(same_usage, Default::default());
        let first = renderer
            .render(&mut chat, (160, 24))
            .replace(BASE, "")
            .replace(MUTED, "");
        assert!(first.contains("↑ 1K  ↓ 200 · 1.2K tokens"), "{first}");

        // Identical per-request usage on the next request must still repaint the footer.
        chat.commit_usage(same_usage, Default::default());
        let second = renderer
            .render(&mut chat, (160, 24))
            .replace(BASE, "")
            .replace(MUTED, "");
        assert!(second.contains("↑ 2K  ↓ 400 · 2.4K tokens"), "{second}");

        // Missing provider output marks ↓ and tokens with ~ while leaving ↑ exact.
        chat.finish(Ok(crate::usage::Reply {
            estimate: crate::usage::Estimate {
                input: None,
                output: Some(100),
                elapsed: std::time::Duration::from_secs(1),
            },
            text: "est".into(),
            usage: crate::usage::Usage {
                input: Some(500),
                output: None,
                total: None,
                cached: None,
            },
            effort: None,
        }));
        let third = renderer
            .render(&mut chat, (160, 24))
            .replace(BASE, "")
            .replace(MUTED, "");
        assert!(third.contains("↑ 2.5K  ↓ ~500 · ~3K tokens"), "{third}");
    }
    #[test]
    fn sparse_offsets_across_messages() {
        let mut chat = Chat::default();
        let mut history = History::default();
        for msg in ["abc", "12345", "x", "y\n", "z"] {
            chat.messages.push(('›', msg.into()));
            history.update(&chat, 4, false);
        }
        assert_eq!(history.extra, [(1, 4), (3, 2)]);
        let expected = ["abc", "1234", "5", "x", "y", "", "z"];
        for (i, text) in expected.into_iter().enumerate() {
            assert_eq!(history.line(&chat, i).1, text);
        }
        history.top = Some(5);
        history.update(&chat, 10, false);
        assert_eq!(history.top, Some(4));
        assert_eq!(history.line(&chat, 5).1, "z");
    }

    #[test]
    fn wraps_by_cells_and_preserves_empty_lines() {
        let mut chat = Chat::default();
        chat.messages.push(('●', "abc界d\n\n12345".into()));
        let mut history = History::default();
        history.update(&chat, 4, false);
        let lines: Vec<_> = (0..history.indexed + history.extra.len())
            .map(|i| history.line(&chat, i))
            .collect();
        assert_eq!(
            lines,
            [
                ('●', "abc"),
                (' ', "界d"),
                (' ', ""),
                (' ', "1234"),
                (' ', "5")
            ]
        );
    }

    #[test]
    fn cursor_wraps_and_moves_back() {
        let mut chat = Chat::default();
        let mut renderer = Renderer::default();
        chat.input(b"abcd");
        assert!(
            renderer
                .render(&mut chat, (8, 6))
                .ends_with("\x1b[6;4H\x1b[?25h")
        );
        chat.input(b"\x1b[D");
        assert!(
            renderer
                .render(&mut chat, (8, 6))
                .ends_with("\x1b[5;7H\x1b[?25h")
        );
    }

    #[test]
    fn scroll_with_keyboard_and_split_mouse_events() {
        let mut chat = Chat::default();
        let mut r = Renderer::default();
        chat.input(b"1\r2\r3\r4\r5\r6\r7\r8\rdraft");
        let size = (30, 6);
        assert!(r.render(&mut chat, size).contains('┃'));
        assert_eq!(r.viewport.top, 4);
        chat.input(b"\x1b[<64;1");
        chat.input(b"2;3M");
        assert!(r.render(&mut chat, size).contains("\x1b[3T"));
        assert_eq!(r.viewport.top, 1);
        chat.input(b"\x1b[5~");
        r.render(&mut chat, size);
        assert_eq!(r.viewport.top, 0);
        chat.input(b"\x1b[6~");
        r.render(&mut chat, size);
        assert_eq!(r.viewport.top, 3);
        chat.input(b"\x1b[<65;12;3M");
        r.render(&mut chat, size);
        assert_eq!(r.history.top, None);
        assert_eq!(chat.draft, "draft");
    }

    #[test]
    fn anchors_on_reflow_and_reply_then_follows_on_submit() {
        let mut chat = Chat::default();
        let mut r = Renderer::default();
        chat.input(b"abcdefghi\rsecond\rthird\rlast\r\x1b[1;5H\x1b[B");
        r.render(&mut chat, (8, 5));
        assert_eq!(r.viewport.top, 1);
        chat.finish(Ok(crate::usage::Reply {
            estimate: Default::default(),
            text: "another".into(),
            usage: Default::default(),
            effort: None,
        }));
        r.render(&mut chat, (8, 5));
        assert_eq!(r.viewport.top, 1);
        r.render(&mut chat, (10, 5));
        assert_eq!(r.viewport.top, 0);
        chat.input(b"new\r");
        r.render(&mut chat, (10, 5));
        assert_eq!(r.history.top, None);
    }

    #[test]
    fn retry_replaces_partial_stream_and_shows_last_error() {
        use crate::llm::Progress::Retrying;
        let mut chat = Chat::default();
        chat.status = Some("test".into());
        chat.input(b"inspect\r");
        let mut renderer = Renderer::default();
        chat.append_delta("stale");
        renderer.render(&mut chat, (80, 24));
        chat.progress(Retrying("Retry 1/2 · busy\x1b[2J".into()));
        let frame = renderer.render(&mut chat, (80, 24));
        assert!(frame.contains("Retry 1/2") && !frame.contains("stale"));
        assert!(!frame.contains("busy\x1b"));
        chat.progress(Retrying("Retry 2/2".into()));
        assert!(renderer.render(&mut chat, (80, 24)).contains("Retry 2/2"));
        chat.append_delta("fresh");
        assert!(renderer.render(&mut chat, (38, 12)).contains("fresh"));
        chat.finish(Err(anyhow::anyhow!(
            "Request failed after 2 retries: overloaded"
        )));
        let frame = renderer.render(&mut chat, (80, 24));
        assert!(frame.contains("overloaded") && !frame.contains("Retry 2/2"));
        assert_eq!(chat.messages[1].1, "fresh");
    }

    #[test]
    fn tool_progress_survives_streaming_resize_and_copy() {
        use crate::llm::Progress::*;
        let mut chat = Chat::default();
        chat.status = Some("test".into());
        chat.input(b"inspect\r");
        let mut renderer = Renderer::default();
        chat.append_delta("Checking");
        renderer.render(&mut chat, (80, 24));
        chat.progress(Commentary("Checking files".into()));
        chat.progress(Started {
            name: "read".into(),
            target: "src/main.rs".into(),
        });
        let frame = renderer.render(&mut chat, (80, 24));
        let plain = crate::team::strip_ansi(frame);
        assert!(plain.contains("Reading") && !plain.contains("Thinking"));
        assert_eq!(frame.matches("Checking files").count(), 1);
        chat.progress(Finished {
            error: None,
            name: None,
            target: None,
        });
        assert!(crate::team::strip_ansi(renderer.render(&mut chat, (80, 24))).contains("Thinking"));
        chat.progress(Started {
            name: "exec".into(),
            target: "git status\x1b[2J\nprivate".into(),
        });
        let frame = renderer.render(&mut chat, (80, 24));
        let plain = crate::team::strip_ansi(frame);
        assert!(plain.contains("Running") && frame.contains("git status"));
        assert!(!frame.contains("private") && !frame.contains("\x1b[2J"));
        chat.progress(Finished {
            error: Some("Command failed (exit code 7)".into()),
            name: None,
            target: None,
        });
        chat.append_delta("**Do");
        renderer.render(&mut chat, (12, 8));
        chat.finish(Ok(crate::usage::Reply {
            estimate: Default::default(),
            text: "**Done**".into(),
            usage: Default::default(),
            effort: None,
        }));
        let frame = renderer.render(&mut chat, (80, 24));
        assert!(frame.contains("1 read · 1 command · 1 failed"));
        assert!(frame.contains("Command failed (exit code 7)") && frame.contains("src/main.rs"));
        assert_eq!(frame.matches("Done").count(), 1);
        assert_eq!(chat.copy_text(3), "**Done**");
        chat.copy_latest = true;
        assert_eq!(renderer.copy_target(&mut chat), Some(3));
        assert_eq!(chat.activities.len(), 1);
        assert_eq!(chat.messages.len(), 4);
    }

    #[test]
    fn replies_wrap_at_spaces_and_keep_grapheme_boundaries() {
        let text = "Checking the wider layout\n界界界界界界界";
        let mut offsets = vec![];
        wrap_message('●', text, 14, |offset| offsets.push(offset));
        offsets.push(text.len());
        let rows: Vec<_> = offsets
            .windows(2)
            .map(|pair| text[pair[0]..pair[1]].trim_end())
            .collect();
        assert_eq!(rows, ["Checking the", "wider layout", "界界界界界界界"]);
        assert_eq!(prefix("a🧑‍💻b", 2), "a");
    }

    #[test]
    fn waiting_hints_follow_turn_state_even_without_usage_updates() {
        let mut chat = Chat::default();
        chat.status = Some("test".into());
        let mut renderer = Renderer::default();
        let size = (70, 20);
        assert!(!renderer.render(&mut chat, size).contains("Esc stop"));
        chat.input(b"hello\r");
        let frame = renderer.render(&mut chat, size);
        assert!(frame.contains("Enter steer · Esc stop"));
        assert!(!frame.contains("Alt+↑ cancel"));

        chat.input(b"first steer\r");
        let frame = renderer.render(&mut chat, size);
        assert!(frame.contains("Pending steer"));
        assert!(frame.contains("Alt+↑ cancel"));
        assert!(frame.contains("first steer"));

        chat.input(b"second\nline\r");
        let frame = renderer.render(&mut chat, size);
        assert!(frame.contains("2 pending steers (sent together)"));
        assert!(frame.contains("second ↵ line"));

        chat.input(b"\x1b[1;3A");
        assert_eq!(chat.draft, "second\nline");
        chat.input(b"\x03\x1b[1;3A\x03");
        let frame = renderer.render(&mut chat, size);
        assert!(frame.contains("Enter steer · Esc stop"));
        assert!(!frame.contains("Alt+↑ cancel"));

        chat.finish(Err(anyhow::anyhow!("Stopped")));
        let frame = renderer.render(&mut chat, size);
        assert!(frame.contains("thinking default") && !frame.contains("Esc stop"));
    }

    #[test]
    fn pending_steer_strip_handles_overflow_unicode_menus_and_small_terminals() {
        let mut chat = Chat::default();
        chat.status = Some("test".into());
        chat.input(b"hello\r");
        for i in 1..=6 {
            chat.input(format!("steer {i} 界\r").as_bytes());
        }
        let mut renderer = Renderer::default();
        let frame = renderer.render(&mut chat, (80, 20));
        assert!(frame.contains("6 pending steers"));
        assert!(frame.contains("+3 earlier"));
        assert!(frame.contains("steer 6 界"));

        for size in [(8, 3), (12, 5), (20, 6), (40, 12), (80, 20)] {
            let _ = renderer.render(&mut chat, size);
        }
        chat.input(b"/");
        let frame = renderer.render(&mut chat, (80, 20));
        assert!(frame.contains("Commands"));
    }

    #[test]
    fn streaming_updates_one_message_through_wrap_resize_and_final_markdown() {
        let mut chat = Chat::default();
        chat.status = Some("test".into());
        let mut renderer = Renderer::default();
        chat.input(b"hello\r");
        renderer.render(&mut chat, (60, 20));
        chat.append_delta("**Hel");
        assert!(renderer.render(&mut chat, (60, 20)).contains("Hel"));
        chat.input(b"next");
        assert_eq!(chat.draft, "next");
        chat.append_delta("lo** 🌎");
        let frame = renderer.render(&mut chat, (60, 20));
        assert!(frame.contains("\x1b[1mHello"));
        assert!(frame.contains("🌎"));
        chat.append_delta("\nmore text that wraps");
        renderer.render(&mut chat, (10, 8));
        chat.finish(Ok(crate::usage::Reply {
            estimate: Default::default(),
            text: "**Hello** 🌎\nmore text that wraps".into(),
            usage: Default::default(),
            effort: None,
        }));
        let frame = renderer.render(&mut chat, (60, 20));
        assert_eq!(frame.matches("Hello").count(), 1);
        assert_eq!(chat.messages.len(), 2);
        assert_eq!(chat.copy_text(1), "**Hello** 🌎\nmore text that wraps");
        assert!(!chat.waiting);
        assert_eq!(chat.draft, "next");
    }

    #[test]
    fn interrupted_stream_preserves_safe_partial_text_and_allows_a_new_prompt() {
        let mut chat = Chat::default();
        chat.status = Some("test".into());
        chat.input(b"hello\r");
        chat.append_delta("partial\x1b[2J");
        chat.finish(Err(anyhow::anyhow!("Disconnected")));
        assert_eq!(chat.messages[1].1, "partial[2J");
        assert_eq!(chat.messages[2].0, '!');
        chat.input(b"retry\r");
        assert!(chat.waiting);
        assert_eq!(chat.submission.unwrap().text, "retry");
    }

    #[test]
    fn typing_skips_history_and_one_line_reply_replaces_wait_marker() {
        let mut chat = Chat::default();
        chat.status = Some("test".into());
        let mut r = Renderer::default();
        chat.input(b"hello\r");
        assert!(r.render(&mut chat, (30, 6)).contains('…'));
        chat.finish(Ok(crate::usage::Reply {
            estimate: Default::default(),
            text: "reply".into(),
            usage: Default::default(),
            effort: None,
        }));
        assert!(r.render(&mut chat, (30, 6)).contains("reply"));
        chat.input(b"x");
        let frame = r.render(&mut chat, (30, 6));
        assert!(!frame.contains("reply") && !frame.contains("\x1b[2J"));
    }

    #[test]
    fn bar_tracks_edges_and_hides_when_content_fits() {
        assert!(thumb(0, 4, 4).is_empty());
        assert_eq!(thumb(0, 8, 4), 0..2);
        assert_eq!(thumb(4, 8, 4), 2..4);
        assert_eq!(thumb(999, 1000, 1), 0..1);
    }

    fn provider(name: &str) -> crate::config::Provider {
        crate::config::Provider {
            name: Some(name.to_owned()),
            api: crate::llm::Api::ChatCompletions,
            base_url: "https://example.com/v1".to_owned(),
            api_key: None,
            api_key_env: None,
            models: vec![],
            headers: std::collections::BTreeMap::new(),
            settings: std::collections::BTreeMap::new(),
        }
    }

    #[test]
    fn footer_repaints_local_after_a_runtime_drop_to_local_mode() {
        // A live session names the model in the footer.
        let mut chat = history_chat();
        chat.status = Some("openai/gpt-4.1".to_owned());
        let mut renderer = Renderer::default();
        let size = (80, 24);
        let first = renderer.render(&mut chat, size).to_owned();
        assert!(first.contains("gpt-4.1"), "{first:?}");

        // Deleting the last model/provider drops the session: `main` clears the
        // status. The footer cache must notice and repaint `local` on the very
        // next frame (same size, same usage, same effort).
        chat.status = None;
        let second = renderer.render(&mut chat, size).to_owned();
        assert!(
            second.contains("local"),
            "the footer must fall back to local: {second:?}"
        );
        assert!(
            !second.contains("gpt-4.1"),
            "the stale model must be gone: {second:?}"
        );

        // A new model repaints just as eagerly.
        chat.status = Some("(Acme) m2".to_owned());
        let third = renderer.render(&mut chat, size).to_owned();
        assert!(third.contains("(Acme) m2"), "{third:?}");
        assert!(!third.contains("local"), "{third:?}");
    }

    fn history_chat() -> Chat {
        let mut chat = Chat::default();
        chat.messages.push(('›', "why is the sky blue?".into()));
        chat.messages
            .push(('●', "Rayleigh scattering explains it. ".repeat(6)));
        chat.messages.push(('›', "and at sunset?".into()));
        chat.messages
            .push(('●', "Longer optical paths scatter blue away. ".repeat(6)));
        chat
    }

    fn open_wizard(chat: &mut Chat) {
        chat.input(b"/provider\r");
        assert!(chat.composer_panel.is_some());
    }

    /// Byte prefix of `frame` before the composer's first row write.
    fn above_composer(frame: &str, divider: usize) -> &str {
        let marker = format!("\x1b[{};1H", divider + 1);
        let cut = frame.find(&marker).unwrap_or(frame.len());
        &frame[..cut]
    }

    #[test]
    fn wizard_replaces_only_the_composer_region() {
        let mut chat = history_chat();
        open_wizard(&mut chat);
        let mut r = Renderer::default();
        let size = (48, 40);
        let frame = r.render(&mut chat, size).to_owned();
        let area = chat.composer.area.clone();
        assert!(
            !frame.contains("Type a message…"),
            "no composer placeholder"
        );
        assert!(
            !frame.contains("\x1b[?25h"),
            "the caret stays hidden while the wizard is open"
        );
        assert!(frame.contains("Add provider"), "root menu label");
        assert!(frame.contains("↑↓ select"), "root hints");
        assert!(!frame.contains("lines"), "no hidden-line draft markers");
        assert_eq!(area.len(), 5, "root menu height follows the content");

        // Same history rendered without the wizard: everything above the
        // composer must be byte identical.
        let mut control = history_chat();
        // Five draft rows keep the composer at the wizard's height.
        control.input(b"1\n2\n3\n4\n5");
        let mut cr = Renderer::default();
        let cframe = cr.render(&mut control, size).to_owned();
        assert_eq!(control.composer.area, area, "same composer region");
        assert_eq!(
            above_composer(&frame, area.start),
            above_composer(&cframe, area.start),
            "chat history above the composer is untouched"
        );
    }

    #[test]
    fn wizard_height_is_capped_and_keeps_the_footer_consistent() {
        for rows in [9usize, 17, 40] {
            let mut chat = history_chat();
            for (index, name) in ["OpenAI", "OpenRouter", "Local"].iter().enumerate() {
                chat.config
                    .providers
                    .insert(format!("provider-{index}"), provider(name));
            }
            open_wizard(&mut chat);
            let mut r = Renderer::default();
            let frame = r.render(&mut chat, (60, rows)).to_owned();
            let area = chat.composer.area.clone();
            let cap = (rows * 6 / 10).max(1);
            assert!(!area.is_empty(), "rows {rows}: composer is never empty");
            assert!(
                area.len() <= cap,
                "rows {rows}: 60% cap, {} > {cap}",
                area.len()
            );
            assert!(
                area.end <= rows - r.footer_lines,
                "rows {rows}: composer stays above the footer"
            );
            assert!(
                area.start > 1 + chat.composer.padding,
                "rows {rows}: history keeps a row above the divider"
            );
            assert!(chat.composer.top <= chat.composer.max_top);
            assert!(!frame.contains("\x1b[?25h"), "rows {rows}: caret hidden");
            assert!(frame.contains("Add provider"), "rows {rows}: root visible");
        }
        // A tall menu is clamped at 60% of a short terminal.
        let mut chat = history_chat();
        for (index, name) in ["A", "B", "C"].iter().enumerate() {
            chat.config
                .providers
                .insert(format!("p{index}"), provider(name));
        }
        open_wizard(&mut chat);
        let mut r = Renderer::default();
        let frame = r.render(&mut chat, (40, 10)).to_owned();
        assert!(frame.contains("\x1b[22;33m"));
        assert_eq!(chat.composer.area.len(), 6, "clamped to 6/10 of 10 rows");
        assert!(
            frame.contains("\x1b[40G\x1b[39;2m┃"),
            "overflowing wizard content still draws the composer scrollbar"
        );
    }

    #[test]
    fn wizard_scrolls_tall_pages_on_short_terminals() {
        let dir = tempfile::tempdir().unwrap();
        let mut chat = history_chat();
        chat.config_path = dir.path().join("config.toml");
        chat.input(b"/provider\r");
        // Add flow to the review page with one manually added model.
        for bytes in [
            &b"\r"[..],
            b"\r",
            b"OpenRouter\r",
            b"https://openrouter.ai/api/v1\r",
            b"\r",
            b"sk-test-123\r",
            b"\x1b[B",
            b"\r",
            b"gpt-4.1\r",
            b"\r",
        ] {
            chat.input(bytes);
        }
        let mut r = Renderer::default();
        let frame = r.render(&mut chat, (60, 10)).to_owned();
        assert_eq!(chat.composer.area.len(), 6, "clamped to rows*3/5");
        assert!(frame.contains("› Save provider"), "selected row visible");
        let sb_before = chat.composer_panel.as_ref().unwrap().scrollbar(60, 6);
        assert_eq!((sb_before.start_row, sb_before.visible), (0, 6));
        let start_before = sb_before.top;
        chat.input(b"\x1b[B\x1b[B");
        let frame = r.render(&mut chat, (60, 10)).to_owned();
        assert!(
            frame.contains("› Discard"),
            "scrolling follows the selection: {frame:?}"
        );
        let start_after = chat.composer_panel.as_ref().unwrap().scrollbar(60, 6).top;
        assert!(
            start_after > start_before,
            "window scroll offset advances with selection ({start_before} -> {start_after})"
        );

        // On a tall terminal the whole review page is rendered again.
        let frame = r.render(&mut chat, (60, 24)).to_owned();
        for needle in ["Save provider", "Edit configuration", "Discard"] {
            assert!(frame.contains(needle), "missing {needle}: {frame:?}");
        }
    }

    #[test]
    fn wizard_click_rows_offset_by_divider_and_clamp_to_available_height() {
        let mut chat = history_chat();
        for (index, name) in ["OpenAI", "OpenRouter", "Local"].iter().enumerate() {
            chat.config
                .providers
                .insert(format!("provider-{index}"), provider(name));
        }
        // Long footer wraps on a narrow 28-col screen so `available` is tighter
        // than `rows * 6 / 10`.
        chat.workdir = "/very/long/project/path/that/wraps".into();
        chat.status = Some("(OpenRouter) long-model-name".into());
        open_wizard(&mut chat);
        let mut r = Renderer::default();
        let frame = r.render(&mut chat, (28, 12)).to_owned();
        let area = chat.composer.area.clone();
        let expected_available =
            12usize.saturating_sub(r.footer_lines + 2 * chat.composer.padding + 1);
        assert!(area.len() <= expected_available);
        assert!(frame.contains("Add provider"), "frame: {frame:?}");

        // On a taller screen the full root renders starting at `divider + 1`.
        let _ = r.render(&mut chat, (60, 24));
        let divider = chat.composer.area.start;
        assert!(divider > 5, "composer sits near the bottom: {divider}");
        // Click in chat history above the panel: ignored.
        chat.input(format!("\x1b[<0;3;{divider}M").as_bytes());
        let frame = r.render(&mut chat, (60, 24)).to_owned();
        assert!(frame.contains("› Add provider"));
        // Click on the third item (title=+1, blank=+2, add=+3, manage=+4, delete=+5).
        let delete_row = divider + 5;
        chat.input(format!("\x1b[<0;3;{delete_row}M").as_bytes());
        let frame = r.render(&mut chat, (60, 24)).to_owned();
        assert!(frame.contains("› Delete provider"), "frame: {frame:?}");
        // Click below the panel (in the footer): ignored.
        chat.input(b"\x1b[<0;3;24M");
        let frame = r.render(&mut chat, (60, 24)).to_owned();
        assert!(frame.contains("› Delete provider"));
    }

    #[test]
    fn config_panel_renders_responsively_and_handles_clicks_via_renderer() {
        let dir = tempfile::tempdir().unwrap();
        let mut chat = history_chat();
        chat.config_path = dir.path().join("config.toml");
        chat.workdir = "/very/long/project/path/that/wraps".into();
        chat.status = Some("(OpenRouter) long-model-name".into());
        chat.input(b"/config\r");
        assert!(chat.composer_panel.is_some());

        let mut r = Renderer::default();
        for (cols, rows) in [(120, 36), (80, 24), (50, 16), (32, 12), (28, 12), (8, 3)] {
            let _ = r.render(&mut chat, (cols, rows));
            let area = chat.composer.area.clone();
            let cap = (rows * 6 / 10).max(1);
            let available = rows.saturating_sub(r.footer_lines + 2 * chat.composer.padding + 1);
            assert!(
                area.len() <= cap.min(available).max(1),
                "{cols}x{rows}: area={} > cap={cap} avail={available}",
                area.len()
            );
        }

        // At 120x36 (no scroll), click section heading (ignored) and a setting row.
        let frame = r.render(&mut chat, (120, 36)).to_owned();
        assert!(frame.contains("why is the sky blue?"));
        let divider = chat.composer.area.start;
        // Row +1 = header, +2 = top gap, +3 = "Compaction" heading, +4 = row 0,
        // +5 = row 1 ("Auto-compact scope").
        chat.input(format!("\x1b[<0;5;{}M", divider + 3).as_bytes());
        assert!(
            r.render(&mut chat, (120, 36))
                .contains("› Auto-compact token limit")
        );
        chat.input(format!("\x1b[<0;5;{}M", divider + 5).as_bytes());
        assert!(
            r.render(&mut chat, (120, 36))
                .contains("› Auto-compact scope")
        );
        // Click above panel and in footer: ignored.
        chat.input(format!("\x1b[<0;5;{divider}M\x1b[<0;5;36M").as_bytes());
        assert!(
            r.render(&mut chat, (120, 36))
                .contains("› Auto-compact scope")
        );

        // Narrow stacked 32x12: verify clicking row 0's value line from row 1 moves back to 1/7.
        chat.status = Some("m".into());
        chat.workdir.clear();
        let _ = r.render(&mut chat, (32, 16));
        assert!(r.render(&mut chat, (32, 16)).contains("2/7"));
        let narrow_div = chat.composer.area.start;
        // Header (+1), "Compaction" (+2), row 0 label (+3), row 0 value (+4).
        chat.input(format!("\x1b[<0;4;{}M", narrow_div + 4).as_bytes());
        assert!(r.render(&mut chat, (32, 16)).contains("1/7"));
    }

    #[test]
    fn config_panel_scrollbar_stays_strictly_beside_body_rows() {
        let dir = tempfile::tempdir().unwrap();
        let mut chat = Chat::default();
        chat.config_path = dir.path().join("config.toml");
        chat.input(b"/config\r");
        let mut r = Renderer::default();
        let (cols, rows) = (80, 24);
        let width = cols - 4;

        let panel_row_has_bar = |frame: &str, divider: usize, row: usize| -> bool {
            let marker = format!("\x1b[{};1H", divider + 1 + row);
            let start = frame.find(&marker).expect("missing rendered panel row");
            let rest = &frame[start + marker.len()..];
            let next_row = format!("\x1b[{};1H", divider + 2 + row);
            let end = rest.find(&next_row).unwrap_or(rest.len());
            let slice = &rest[..end];
            let thumb_seq = format!("\x1b[{cols}G{MUTED}┃");
            let track_seq = format!("\x1b[{cols}G{MUTED}│");
            slice.contains(&thumb_seq) || slice.contains(&track_seq)
        };

        // Unfiltered 80x24: 10 body lines fit into 9 visible body rows (header at 0,
        // divider/desc/note/hints at 10..14).
        let frame = r.render(&mut chat, (cols, rows)).to_owned();
        let divider = chat.composer.area.start;
        let height = chat.composer.area.len();
        let sb = chat
            .composer_panel
            .as_ref()
            .unwrap()
            .scrollbar(width, height);
        assert_eq!(sb.start_row, 1);
        assert!(sb.total > sb.visible);
        assert!(
            !panel_row_has_bar(&frame, divider, 0),
            "header row must not have scrollbar"
        );
        for row in 0..height {
            let expected = row >= sb.start_row && row < sb.start_row + sb.visible;
            assert_eq!(
                panel_row_has_bar(&frame, divider, row),
                expected,
                "unfiltered row {row} (sb={sb:?})"
            );
        }

        // Entering search adds the sticky search row at index 1; scrollbar shifts to row 2.
        chat.input(b"/");
        let frame = r.render(&mut chat, (cols, rows)).to_owned();
        let divider = chat.composer.area.start;
        let height = chat.composer.area.len();
        let sb = chat
            .composer_panel
            .as_ref()
            .unwrap()
            .scrollbar(width, height);
        assert_eq!(sb.start_row, 2);
        assert!(sb.total > sb.visible);
        for row in 0..height {
            let expected = row >= sb.start_row && row < sb.start_row + sb.visible;
            assert_eq!(
                panel_row_has_bar(&frame, divider, row),
                expected,
                "search row {row} (sb={sb:?})"
            );
        }

        // Filtering to one match hides the scrollbar completely.
        chat.input(b"rto");
        let frame = r.render(&mut chat, (cols, rows)).to_owned();
        let divider = chat.composer.area.start;
        let height = chat.composer.area.len();
        let sb = chat
            .composer_panel
            .as_ref()
            .unwrap()
            .scrollbar(width, height);
        assert!(sb.total <= sb.visible);
        for row in 0..height {
            assert!(
                !panel_row_has_bar(&frame, divider, row),
                "row {row} should have no scrollbar"
            );
        }
    }

    #[test]
    fn user_bubble_keeps_a_base_row_between_activity_blocks() {
        use crate::llm::Progress::*;
        let mut chat = Chat::default();
        let mut renderer = Renderer::default();
        renderer.set_background([40, 44, 52]);
        for target in ["first", "second", "third"] {
            chat.progress(Started {
                name: "exec".into(),
                target: target.into(),
            });
            chat.progress(Finished {
                error: None,
                name: None,
                target: None,
            });
            renderer.render(&mut chat, (80, 24));
            if target == "second" {
                chat.messages.push(('›', "adjust".into()));
                renderer.render(&mut chat, (80, 24));
            }
        }
        for size in [(80, 24), (40, 6), (40, 24)] {
            let frame = renderer.render(&mut chat, size);
            if size == (40, 24) {
                assert_eq!(frame.matches("2 commands").count(), 1);
                assert_eq!(frame.matches("third").count(), 1);
            }
            let history = &renderer.history;
            let marks: String = (0..renderer.viewport.total)
                .map(|row| history.line(&chat, row).0)
                .collect();
            if size.1 == 6 {
                assert_eq!(marks, "◆◆◆›◆");
            } else {
                assert_eq!(marks, " ◆◆◆  ›  ◆ ");
                assert_eq!(history.start(4), (0, usize::MAX));
                assert_eq!(history.start(8), (2, 0));
            }
        }
    }

    #[test]
    fn bubble_after_activity_shares_its_trailing_blank_row() {
        use crate::llm::Progress::*;
        let mut chat = Chat::default();
        chat.status = Some("test".into());
        let mut renderer = Renderer::default();
        chat.input(b"check\r");
        renderer.render(&mut chat, (80, 24));
        // Commentary -> single-action activity -> commentary, twice, then
        // a final reply. Each transition gets exactly one blank row.
        for (commentary, command) in [("First", "git log"), ("Second", "git diff")] {
            chat.progress(Commentary(commentary.into()));
            renderer.render(&mut chat, (80, 24));
            chat.progress(Started {
                name: "exec".into(),
                target: command.into(),
            });
            renderer.render(&mut chat, (80, 24));
            chat.progress(Finished {
                error: None,
                name: None,
                target: None,
            });
            renderer.render(&mut chat, (80, 24));
        }
        chat.finish(Ok(crate::usage::Reply {
            estimate: Default::default(),
            text: "Done".into(),
            usage: Default::default(),
            effort: None,
        }));
        renderer.render(&mut chat, (80, 24));
        let lines: Vec<_> = (0..renderer.history.indexed + renderer.history.extra.len())
            .map(|row| renderer.history.line(&chat, row))
            .collect();
        assert_eq!(
            lines,
            [
                (' ', ""),
                ('›', "check"),
                (' ', ""),
                (' ', ""),
                ('●', "First"),
                (' ', ""),
                ('◆', ""),
                (' ', ""),
                ('●', "Second"),
                (' ', ""),
                ('◆', ""),
                (' ', ""),
                ('●', "Done"),
                (' ', ""),
            ]
        );
    }

    #[test]
    fn repeated_streaming_deltas_after_activity_match_fresh_history() {
        use crate::llm::Progress::*;
        let size = (24, 12);
        let mut chat = Chat::default();
        chat.status = Some("test".into());
        chat.input(b"inspect\r");
        let mut renderer = Renderer::default();
        renderer.render(&mut chat, size);
        chat.progress(Started {
            name: "exec".into(),
            target: "first command".into(),
        });
        chat.progress(Finished {
            error: None,
            name: None,
            target: None,
        });
        chat.progress(Started {
            name: "read".into(),
            target: "second file".into(),
        });
        chat.progress(Finished {
            error: None,
            name: None,
            target: None,
        });
        renderer.render(&mut chat, size);

        let mut check = |chat: &mut Chat| {
            renderer.render(chat, size);
            let mut fresh = Renderer::default();
            fresh.render(chat, size);
            assert_eq!(renderer.history.extra, fresh.history.extra);
        };
        for delta in ["a", "b", "c", "d"] {
            chat.append_delta(delta);
            check(&mut chat);
        }
        chat.progress(Commentary("abcd".into()));
        check(&mut chat);
        for delta in ["Next", " reply"] {
            chat.append_delta(delta);
            check(&mut chat);
        }
    }

    #[test]
    fn activity_renders_received_mail_alignment_truncation_and_round_trip() {
        use crate::{
            chat::{Action, ActionState, Activity},
            llm::Progress::*,
            storage::SessionDir,
        };

        let row_text = |group: &Activity, row: usize, width: usize| -> String {
            let mut buf = String::new();
            draw_activity(
                &mut buf,
                group,
                &[],
                row,
                width,
                shimmer::ShimmerFrame::default(),
            );
            crate::team::strip_ansi(&buf)
        };

        // Alignment: Received matches Messaged (both 8 chars, gap 1).
        let group = Activity {
            actions: vec![
                Action {
                    exec: None,
                    name: "send_message".into(),
                    target: "supervisor/rani".into(),
                    state: ActionState::Succeeded,
                },
                Action {
                    exec: None,
                    name: "receive_mail".into(),
                    target: "supervisor/rani".into(),
                    state: ActionState::Succeeded,
                },
            ],
            failures: 0,
        };
        let sent_row = row_text(&group, 1, 60);
        let recv_row = row_text(&group, 2, 60);
        assert!(
            sent_row.contains("Messaged supervisor/rani"),
            "{sent_row:?}"
        );
        assert!(
            recv_row.contains("Received supervisor/rani"),
            "{recv_row:?}"
        );
        assert_eq!(
            sent_row.find("supervisor/rani"),
            recv_row.find("supervisor/rani")
        );

        // Single-row empty wait_agent and legacy wait_agent/team rendering.
        let empty_group = Activity {
            actions: vec![Action {
                exec: None,
                name: "wait_agent".into(),
                target: "team · no updates".into(),
                state: ActionState::Succeeded,
            }],
            failures: 0,
        };
        assert!(
            row_text(&empty_group, 0, 60).contains("Checked team · no updates"),
            "{:?}",
            row_text(&empty_group, 0, 60)
        );

        let stop_group = Activity {
            actions: vec![
                Action {
                    exec: None,
                    name: "stop_agent".into(),
                    target: "supervisor/worker".into(),
                    state: ActionState::Running,
                },
                Action {
                    exec: None,
                    name: "stop_agent".into(),
                    target: "supervisor/worker".into(),
                    state: ActionState::Succeeded,
                },
            ],
            failures: 0,
        };
        assert!(
            row_text(&stop_group, 1, 60).contains("Stopping supervisor/worker"),
            "{:?}",
            row_text(&stop_group, 1, 60)
        );
        assert!(
            row_text(&stop_group, 2, 60).contains("Stopped supervisor/worker"),
            "{:?}",
            row_text(&stop_group, 2, 60)
        );

        // Narrow widths preserve trailing (failed), +N, and no updates via compact().
        let failed_group = Activity {
            actions: vec![Action {
                exec: None,
                name: "receive_mail".into(),
                target: "supervisor/long_worker_name (failed)".into(),
                state: ActionState::Succeeded,
            }],
            failures: 0,
        };
        let narrow_failed = row_text(&failed_group, 0, 24);
        assert!(
            narrow_failed.contains('…') && narrow_failed.ends_with("(failed)"),
            "{narrow_failed:?}"
        );

        let overflow_group = Activity {
            actions: vec![Action {
                exec: None,
                name: "receive_mail".into(),
                target: "supervisor/a, supervisor/b, supervisor/c +2".into(),
                state: ActionState::Succeeded,
            }],
            failures: 0,
        };
        let narrow_overflow = row_text(&overflow_group, 0, 24);
        assert!(
            narrow_overflow.contains('…') && narrow_overflow.ends_with("+2"),
            "{narrow_overflow:?}"
        );

        let narrow_empty = row_text(&empty_group, 0, 20);
        assert!(
            narrow_empty.contains('…') && narrow_empty.ends_with("no updates"),
            "{narrow_empty:?}"
        );

        // Incremental Renderer repaint on wait_agent -> receive_mail and Superseded -> Received.
        let mut chat = Chat::default();
        chat.status = Some("test".into());
        chat.input(b"check\r");
        let mut renderer = Renderer::default();
        chat.progress(Started {
            name: "wait_agent".into(),
            target: "team".into(),
        });
        let waiting = crate::team::strip_ansi(renderer.render(&mut chat, (80, 24)));
        assert!(waiting.contains("Waiting for team"), "{waiting}");

        chat.progress(Finished {
            error: None,
            name: Some("receive_mail"),
            target: Some("supervisor/rani".into()),
        });
        let updated = crate::team::strip_ansi(renderer.render(&mut chat, (80, 24)));
        assert!(updated.contains("Received supervisor/rani"), "{updated}");
        assert!(!updated.contains("Waiting for"), "{updated}");

        chat.append_delta("premature");
        let _ = renderer.render(&mut chat, (80, 24));
        chat.progress(Superseded);
        chat.progress(Received("supervisor/rani (failed)".into()));
        let after = crate::team::strip_ansi(renderer.render(&mut chat, (80, 24)));
        assert!(
            after.contains("Received supervisor/rani (failed)"),
            "{after}"
        );
        assert!(!after.contains("premature"), "{after}");
        let mut fresh = Renderer::default();
        assert_eq!(renderer.history.extra, {
            fresh.render(&mut chat, (80, 24));
            fresh.history.extra
        });

        // Legacy wait_agent/team and persisted receive_mail round-trip via save_chat/restore_chat.
        let temp = tempfile::tempdir().unwrap();
        let dir = SessionDir::pending(temp.path(), chrono::Local::now().date_naive());
        let mut persisted = Chat::default();
        persisted.directory = Some(dir.clone());
        persisted.messages.push(('›', "hi".into()));
        persisted.messages.push(('◆', String::new()));
        persisted.activities.insert(
            1,
            Activity {
                actions: vec![
                    Action {
                        exec: None,
                        name: "wait_agent".into(),
                        target: "team".into(),
                        state: ActionState::Succeeded,
                    },
                    Action {
                        exec: None,
                        name: "receive_mail".into(),
                        target: "supervisor/rani (failed)".into(),
                        state: ActionState::Succeeded,
                    },
                    Action {
                        exec: None,
                        name: "complete_agent".into(),
                        target: "supervisor/bima".into(),
                        state: ActionState::Succeeded,
                    },
                    Action {
                        exec: None,
                        name: "receive_mail".into(),
                        target: "supervisor/rani, supervisor/bima (completed)".into(),
                        state: ActionState::Succeeded,
                    },
                ],
                failures: 0,
            },
        );
        persisted.save_chat().unwrap();

        let mut restored = Chat::default();
        restored.restore_chat(dir).unwrap();
        let restored_group = &restored.activities[&1];
        assert_eq!(restored_group.failures, 0);
        assert!(
            row_text(restored_group, 1, 60).contains("Checked team"),
            "{:?}",
            row_text(restored_group, 1, 60)
        );
        let legacy_single = Activity {
            actions: vec![Action {
                exec: None,
                name: restored_group.actions[0].name.clone(),
                target: restored_group.actions[0].target.clone(),
                state: ActionState::Succeeded,
            }],
            failures: 0,
        };
        assert!(row_text(&legacy_single, 0, 60).contains("Checked team"));
        assert!(
            row_text(restored_group, 2, 60).contains("Received supervisor/rani (failed)"),
            "{:?}",
            row_text(restored_group, 2, 60)
        );
        assert!(
            row_text(restored_group, 3, 60).contains("Completed supervisor/bima"),
            "{:?}",
            row_text(restored_group, 3, 60)
        );
        assert!(
            row_text(restored_group, 4, 80)
                .contains("Received supervisor/rani, supervisor/bima (completed)"),
            "{:?}",
            row_text(restored_group, 4, 80)
        );
    }

    fn has_balanced_csi(text: &str) -> bool {
        let bytes = text.as_bytes();
        let mut i = 0;
        while i < bytes.len() {
            if bytes[i] == 0x1b {
                if bytes.get(i + 1) != Some(&b'[') {
                    return false;
                }
                i += 2;
                while i < bytes.len() && !(b'@'..=b'~').contains(&bytes[i]) {
                    i += 1;
                }
                if i >= bytes.len() {
                    return false;
                }
            }
            i += 1;
        }
        true
    }

    #[test]
    fn draw_activity_shimmers_only_running_labels_and_handles_truncation() {
        use crate::chat::{Action, ActionState, Activity};
        use shimmer::{ColorLevel, ShimmerFrame, ShimmerStyle};

        let render_row = |group: &Activity, row: usize, width: usize, tick: u64, level| {
            let mut out = String::new();
            draw_activity(
                &mut out,
                group,
                &[],
                row,
                width,
                ShimmerFrame {
                    tick,
                    style: ShimmerStyle {
                        level,
                        light: false,
                        accent: Some([240, 198, 116]),
                    },
                },
            );
            out
        };

        // Single running action: only the label shifts across ticks; icon, gap, and target stay fixed.
        let single = Activity {
            actions: vec![Action {
                exec: None,
                name: "exec".into(),
                target: "cargo test".into(),
                state: ActionState::Running,
            }],
            failures: 0,
        };
        let s0 = render_row(&single, 0, 40, 0, ColorLevel::TrueColor);
        let s1 = render_row(&single, 0, 40, 1, ColorLevel::TrueColor);
        let s3 = render_row(&single, 0, 40, 3, ColorLevel::TrueColor);
        assert_ne!(s0, s1);
        assert_ne!(s0, s3);
        let expected_suffix = format!("\x1b[22;39m cargo test{RESET}");
        assert!(s0.starts_with(&format!(" {ACCENT}⠋{BASE} ")), "{s0:?}");
        assert!(s1.starts_with(&format!(" {ACCENT}⠙{BASE} ")), "{s1:?}");
        assert!(s3.starts_with(&format!(" {ACCENT}⠸{BASE} ")), "{s3:?}");
        assert!(s0.ends_with(&expected_suffix), "{s0:?}");
        assert!(s1.ends_with(&expected_suffix), "{s1:?}");
        assert!(s3.ends_with(&expected_suffix), "{s3:?}");
        assert_eq!(crate::team::strip_ansi(&s0), " ⠋ Running cargo test");

        // NoColor keeps the spinner at static ⠋ and emits plain label text without ANSI.
        let nc0 = render_row(&single, 0, 40, 0, ColorLevel::NoColor);
        let nc3 = render_row(&single, 0, 40, 3, ColorLevel::NoColor);
        assert_eq!(nc0, nc3);
        assert_eq!(nc0, format!(" {ACCENT}⠋{BASE} Running cargo test{RESET}"));

        // Empty target falls back to action.name in the target slot and stays unstyled.
        let fallback = Activity {
            actions: vec![Action {
                exec: None,
                name: "context_recall".into(),
                target: String::new(),
                state: ActionState::Running,
            }],
            failures: 0,
        };
        let fb = render_row(&fallback, 0, 40, 0, ColorLevel::TrueColor);
        assert!(
            fb.ends_with(&format!("\x1b[22;39m context_recall{RESET}")),
            "{fb:?}"
        );

        // Grouped activity with non-tail Running action: header and succeeded/failed siblings stay static.
        let grouped = Activity {
            actions: vec![
                Action {
                    exec: None,
                    name: "read".into(),
                    target: "a.rs".into(),
                    state: ActionState::Succeeded,
                },
                Action {
                    exec: None,
                    name: "wait_agent".into(),
                    target: "team".into(),
                    state: ActionState::Running,
                },
                Action {
                    exec: None,
                    name: "edit".into(),
                    target: "b.rs".into(),
                    state: ActionState::Failed("Failed".into()),
                },
            ],
            failures: 1,
        };
        assert!(!grouped.running());
        assert!(grouped.has_running());
        assert_eq!(
            render_row(&grouped, 0, 50, 0, ColorLevel::TrueColor),
            render_row(&grouped, 0, 50, 4, ColorLevel::TrueColor)
        );
        assert_eq!(
            render_row(&grouped, 1, 50, 0, ColorLevel::TrueColor),
            render_row(&grouped, 1, 50, 4, ColorLevel::TrueColor)
        );
        let mid0 = render_row(&grouped, 2, 50, 0, ColorLevel::TrueColor);
        let mid4 = render_row(&grouped, 2, 50, 4, ColorLevel::TrueColor);
        assert_ne!(mid0, mid4);
        assert!(mid0.starts_with(&format!(" {MUTED}├{BASE} ")), "{mid0:?}");
        assert!(
            mid0.ends_with(&format!("\x1b[22;39m team{RESET}")),
            "{mid0:?}"
        );
        assert_eq!(
            render_row(&grouped, 3, 50, 0, ColorLevel::TrueColor),
            render_row(&grouped, 3, 50, 4, ColorLevel::TrueColor)
        );
        assert!(!activity_row_is_animated(&grouped, 0, 0));

        // Grouped running activity: header spinner rotates in ACCENT while title stays static MUTED;
        // branch chars and completed/failed siblings stay untouched.
        let running_group = Activity {
            actions: vec![
                Action {
                    exec: None,
                    name: "read".into(),
                    target: "a.rs".into(),
                    state: ActionState::Succeeded,
                },
                Action {
                    exec: None,
                    name: "exec".into(),
                    target: "exit 1".into(),
                    state: ActionState::Failed("Failed".into()),
                },
                Action {
                    exec: None,
                    name: "edit".into(),
                    target: "b.rs".into(),
                    state: ActionState::Running,
                },
            ],
            failures: 1,
        };
        assert!(activity_row_is_animated(&running_group, 0, 0));
        assert!(!activity_row_is_animated(&running_group, 0, 1));
        assert!(!activity_row_is_animated(&running_group, 0, 2));
        assert!(activity_row_is_animated(&running_group, 0, 3));
        assert_eq!(
            render_row(&running_group, 0, 50, 0, ColorLevel::TrueColor),
            format!(" {ACCENT}⠋{BASE} {MUTED}3 actions · 1 failed{RESET}")
        );
        assert_eq!(
            render_row(&running_group, 0, 50, 1, ColorLevel::TrueColor),
            format!(" {ACCENT}⠙{BASE} {MUTED}3 actions · 1 failed{RESET}")
        );
        assert_eq!(
            render_row(&running_group, 1, 50, 0, ColorLevel::TrueColor),
            render_row(&running_group, 1, 50, 1, ColorLevel::TrueColor)
        );
        let tail0 = render_row(&running_group, 3, 50, 0, ColorLevel::TrueColor);
        let tail1 = render_row(&running_group, 3, 50, 1, ColorLevel::TrueColor);
        assert!(tail0.starts_with(&format!(" {MUTED}└{BASE} ")), "{tail0:?}");
        assert_ne!(tail0, tail1);

        // Completed/failed group headers switch to ✓/! and stop animating.
        let done_group = Activity {
            actions: vec![
                Action {
                    exec: None,
                    name: "read".into(),
                    target: "a.rs".into(),
                    state: ActionState::Succeeded,
                },
                Action {
                    exec: None,
                    name: "read".into(),
                    target: "b.rs".into(),
                    state: ActionState::Succeeded,
                },
            ],
            failures: 0,
        };
        assert!(!activity_row_is_animated(&done_group, 0, 0));
        assert_eq!(
            render_row(&done_group, 0, 50, 0, ColorLevel::TrueColor),
            format!(" \x1b[32m✓{BASE} {MUTED}2 reads{RESET}")
        );
        assert_eq!(
            render_row(&done_group, 0, 50, 0, ColorLevel::TrueColor),
            render_row(&done_group, 0, 50, 3, ColorLevel::TrueColor)
        );
        assert_eq!(
            render_row(&grouped, 0, 50, 0, ColorLevel::TrueColor),
            format!(" \x1b[31m!{BASE} {MUTED}1 read · 1 edit · 1 failed{RESET}")
        );

        // Narrow truncation slices plain text before inserting ANSI escapes.
        for (width, expected) in [(0, " ⠙ "), (1, " ⠙ W"), (4, " ⠙ Wait"), (7, " ⠙ Waiting")]
        {
            let narrow = Activity {
                actions: vec![Action {
                    exec: None,
                    name: "wait_agent".into(),
                    target: "team".into(),
                    state: ActionState::Running,
                }],
                failures: 0,
            };
            let out = render_row(&narrow, 0, width, 1, ColorLevel::TrueColor);
            assert!(has_balanced_csi(&out), "width={width} {out:?}");
            assert_eq!(crate::team::strip_ansi(&out), expected, "width={width}");
        }

        // Non-ASCII failure reason uses display width rather than byte length.
        let wide_fail = Activity {
            actions: vec![Action {
                exec: None,
                name: "exec".into(),
                target: "ok".into(),
                state: ActionState::Failed("éé".into()),
            }],
            failures: 1,
        };
        let wf = crate::team::strip_ansi(&render_row(&wide_fail, 0, 5, 0, ColorLevel::Ansi16));
        assert_eq!(wf, " × éé ok");
    }

    #[test]
    fn shimmer_fast_path_repaints_only_visible_running_rows_and_respects_state() {
        use crate::chat::{Action, ActionState, Activity};
        use crate::llm::Progress::*;
        use shimmer::ColorLevel;

        let mut chat = Chat::default();
        chat.status = Some("model-x".into());
        chat.workdir = "/tmp/demo".into();
        chat.input(b"hello world\r");
        chat.progress(Commentary("Earlier note".into()));
        chat.progress(Started {
            name: "read".into(),
            target: "done.rs".into(),
        });
        chat.progress(Finished {
            error: None,
            name: None,
            target: None,
        });
        chat.progress(Started {
            name: "exec".into(),
            target: "sleep 1".into(),
        });
        chat.input(b"queued draft");

        let mut renderer = Renderer::default();
        renderer.set_color_level(ColorLevel::TrueColor);
        let size = (80, 20);
        let initial = renderer.render(&mut chat, size).to_owned();
        assert!(initial.contains("Earlier note") && initial.contains("queued draft"));
        assert!(chat.has_running_tool());

        // Find the exact 1-based animated rows (running group header + running action).
        let blank = renderer
            .viewport
            .height
            .saturating_sub(renderer.viewport.total);
        let animated_rows: Vec<usize> = (blank..renderer.viewport.height)
            .filter(|&row| {
                let index = renderer.viewport.top + row - blank;
                let (id, start) = renderer.history.start(index);
                chat.activities.get(&id).is_some_and(|group| {
                    start != usize::MAX
                        && (!renderer.history.padded || start > 0)
                        && activity_row_is_animated(
                            group,
                            0,
                            start - usize::from(renderer.history.padded),
                        )
                })
            })
            .map(|row| row + 1)
            .collect();
        assert_eq!(animated_rows.len(), 2, "{animated_rows:?}");
        let (header_row, running_row) = (animated_rows[0], animated_rows[1]);

        // Tick-only update repaints only the running header + running row and restores the cursor.
        renderer.set_shimmer_tick(2);
        let tick_frame = renderer.render(&mut chat, size).to_owned();
        let tick_plain = crate::team::strip_ansi(&tick_frame);
        assert!(
            tick_frame.contains(&format!("\x1b[{header_row};1H")),
            "{tick_frame:?}"
        );
        assert!(
            tick_frame.contains(&format!(" {ACCENT}⠹{BASE} {MUTED}2 actions{RESET}")),
            "{tick_frame:?}"
        );
        assert!(
            tick_frame.contains(&format!("\x1b[{running_row};1H")),
            "{tick_frame:?}"
        );
        assert!(tick_plain.contains("Running sleep 1"), "{tick_plain:?}");
        assert!(tick_frame.contains("sleep 1"), "{tick_frame:?}");
        assert!(tick_frame.contains("\x1b[?25h"), "{tick_frame:?}");
        assert!(!tick_frame.contains("\x1b[2J"), "{tick_frame:?}");
        assert!(!tick_frame.contains("Earlier note"), "{tick_frame:?}");
        assert!(!tick_frame.contains("done.rs"), "{tick_frame:?}");
        assert!(!tick_frame.contains("queued draft"), "{tick_frame:?}");
        assert!(!tick_frame.contains("model-x"), "{tick_frame:?}");
        assert!(!tick_frame.contains("/tmp/demo"), "{tick_frame:?}");

        // Simultaneous draft edit + shimmer tick still repaints the composer.
        chat.input(b"!");
        renderer.set_shimmer_tick(3);
        let both = renderer.render(&mut chat, size).to_owned();
        assert!(both.contains("queued draft!"), "{both:?}");
        assert!(both.contains(&format!("\x1b[{running_row};1H")), "{both:?}");

        // NoColor emits an empty frame on tick-only updates.
        renderer.set_color_level(ColorLevel::NoColor);
        let _ = renderer.render(&mut chat, size);
        renderer.set_shimmer_tick(4);
        assert_eq!(renderer.render(&mut chat, size), "");
        renderer.set_color_level(ColorLevel::TrueColor);
        let _ = renderer.render(&mut chat, size);

        // Finishing the tool stops tool shimmer; while chat.waiting is true,
        // Thinking… takes over and animates, then stops when retry/idle starts.
        chat.progress(Finished {
            error: None,
            name: None,
            target: None,
        });
        assert!(!chat.has_running_tool());
        assert!(chat.is_thinking());
        let finished = renderer.render(&mut chat, size).to_owned();
        assert!(crate::team::strip_ansi(&finished).contains("Ran sleep 1"));
        assert!(crate::team::strip_ansi(&finished).contains("Thinking…"));
        renderer.set_shimmer_tick(5);
        let thinking_tick = renderer.render(&mut chat, size).to_owned();
        let thinking_plain = crate::team::strip_ansi(&thinking_tick);
        assert!(thinking_plain.contains("⠴ Thinking…"), "{thinking_plain:?}");
        assert!(!thinking_tick.contains("sleep 1"), "{thinking_tick:?}");
        assert!(
            !thinking_tick.contains("queued draft!"),
            "{thinking_tick:?}"
        );

        // Same for Running -> Failed, then idle makes subsequent ticks empty.
        chat.progress(Started {
            name: "exec".into(),
            target: "false".into(),
        });
        let _ = renderer.render(&mut chat, size);
        chat.progress(Finished {
            error: Some("boom".into()),
            name: None,
            target: None,
        });
        let failed = renderer.render(&mut chat, size).to_owned();
        assert!(failed.contains("boom") && failed.contains("false"));
        chat.waiting = false;
        let _ = renderer.render(&mut chat, size);
        renderer.set_shimmer_tick(6);
        assert_eq!(renderer.render(&mut chat, size), "");

        // Non-tail running row in a grouped block is also repainted while header/sibling stay untouched.
        let mut non_tail = Chat::default();
        non_tail.messages.push(('◆', String::new()));
        non_tail.activities.insert(
            0,
            Activity {
                actions: vec![
                    Action {
                        exec: None,
                        name: "stop_agent".into(),
                        target: "worker-a".into(),
                        state: ActionState::Running,
                    },
                    Action {
                        exec: None,
                        name: "stop_agent".into(),
                        target: "worker-b".into(),
                        state: ActionState::Succeeded,
                    },
                ],
                failures: 0,
            },
        );
        let mut nt_renderer = Renderer::default();
        nt_renderer.set_color_level(ColorLevel::TrueColor);
        let _ = nt_renderer.render(&mut non_tail, (60, 12));
        nt_renderer.set_shimmer_tick(1);
        let nt_tick = nt_renderer.render(&mut non_tail, (60, 12));
        assert!(crate::team::strip_ansi(nt_tick).contains("Stopping worker-a"));
        assert!(!nt_tick.contains("worker-b") && !nt_tick.contains("2 actions"));
    }

    #[test]
    fn shimmer_fast_path_skips_offscreen_rows_and_keeps_scrollbar() {
        use crate::llm::Progress::Started;
        use shimmer::ColorLevel;

        let mut chat = Chat::default();
        for i in 0..30 {
            chat.messages.push(('●', format!("line {i}")));
        }
        chat.progress(Started {
            name: "read".into(),
            target: "tail.rs".into(),
        });
        let mut renderer = Renderer::default();
        renderer.set_color_level(ColorLevel::TrueColor);
        let size = (40, 10);
        let _ = renderer.render(&mut chat, size);

        // Visible at bottom with a scrollbar: tick repaints the running row and keeps the bar glyph.
        renderer.set_shimmer_tick(1);
        let visible_tick = renderer.render(&mut chat, size).to_owned();
        assert!(visible_tick.contains("tail.rs"), "{visible_tick:?}");
        assert!(
            visible_tick.contains('┃') || visible_tick.contains('│'),
            "scrollbar missing on repainted row: {visible_tick:?}"
        );

        // Scroll to the top so the running row is offscreen: tick emits an empty frame.
        chat.scroll.push(Scroll::Top);
        let _ = renderer.render(&mut chat, size);
        renderer.set_shimmer_tick(2);
        assert_eq!(renderer.render(&mut chat, size), "");
    }

    #[test]
    fn reset_session_preserves_color_level_accent_and_background_polarity() {
        use crate::llm::Progress::Started;
        use shimmer::ColorLevel;

        let mut renderer = Renderer::default();
        renderer.set_color_level(ColorLevel::TrueColor);
        renderer.set_background([250, 250, 250]);
        renderer.set_accent([240, 198, 116]);
        renderer.set_shimmer_tick(9);
        renderer.reset_session();
        assert_eq!(renderer.shimmer_style.level, ColorLevel::TrueColor);
        assert!(renderer.shimmer_style.light);
        assert_eq!(renderer.shimmer_style.accent, Some([240, 198, 116]));
        assert_eq!(renderer.shimmer_tick, 0);
        assert!(renderer.history.surface.is_some());

        let mut chat = Chat::default();
        chat.progress(Started {
            name: "read".into(),
            target: "x.rs".into(),
        });
        let light_frame = renderer.render(&mut chat, (60, 12)).to_owned();
        assert!(light_frame.contains("\x1b[22;38;2;"), "{light_frame:?}");

        // Calling set_accent with the same RGB keeps the cached size intact.
        assert_eq!(renderer.size, (60, 12));
        renderer.set_accent([240, 198, 116]);
        assert_eq!(renderer.size, (60, 12));
        renderer.set_accent([200, 150, 80]);
        assert_eq!(renderer.size, (0, 0));

        let mut dark = Renderer::default();
        dark.set_color_level(ColorLevel::TrueColor);
        dark.set_background([20, 20, 20]);
        dark.set_accent([240, 198, 116]);
        let dark_frame = dark.render(&mut chat, (60, 12)).to_owned();
        assert_ne!(light_frame, dark_frame);
        assert!(!shimmer::is_light_rgb([20, 20, 20]));
        assert!(shimmer::is_light_rgb([250, 250, 250]));
    }

    #[test]
    fn thinking_row_shimmers_with_spinner_while_retry_stays_static() {
        use shimmer::{ColorLevel, ShimmerFrame, ShimmerStyle};

        let style = ShimmerStyle {
            level: ColorLevel::TrueColor,
            light: false,
            accent: Some([240, 198, 116]),
        };
        for (tick, glyph) in shimmer::SPINNER.into_iter().enumerate() {
            let mut row = String::new();
            draw_waiting_row(
                &mut row,
                None,
                40,
                ShimmerFrame {
                    tick: tick as u64,
                    style,
                },
            );
            assert!(
                row.starts_with(&format!(" {ACCENT}{glyph}{BASE} ")),
                "tick={tick} {row:?}"
            );
            assert_eq!(crate::team::strip_ansi(&row), format!(" {glyph} Thinking…"));
        }

        // Retry rows keep the steady ◦ glyph and MUTED text across ticks.
        let mut r0 = String::new();
        let mut r3 = String::new();
        draw_waiting_row(
            &mut r0,
            Some("Retry 1/3"),
            40,
            ShimmerFrame { tick: 0, style },
        );
        draw_waiting_row(
            &mut r3,
            Some("Retry 1/3"),
            40,
            ShimmerFrame { tick: 3, style },
        );
        assert_eq!(r0, r3);
        assert_eq!(r0, format!(" {ACCENT}◦{BASE} {MUTED}Retry 1/3{RESET}"));

        // NoColor keeps Thinking… plain and unstyled.
        let mut plain = String::new();
        draw_waiting_row(
            &mut plain,
            None,
            40,
            ShimmerFrame {
                tick: 0,
                style: ShimmerStyle {
                    level: ColorLevel::NoColor,
                    ..Default::default()
                },
            },
        );
        assert_eq!(plain, format!(" {ACCENT}⠋{BASE} Thinking…{RESET}"));

        // Viewport tick-only fast path repaints only the Thinking… row (and "" when offscreen/retry).
        let mut chat = Chat::default();
        for i in 0..25 {
            chat.messages.push(('●', format!("msg {i}")));
        }
        chat.waiting = true;
        let mut renderer = Renderer::default();
        renderer.set_color_level(ColorLevel::TrueColor);
        let size = (40, 10);
        let _ = renderer.render(&mut chat, size);

        renderer.set_shimmer_tick(1);
        let tick1 = renderer.render(&mut chat, size).to_owned();
        assert!(
            crate::team::strip_ansi(&tick1).contains("⠙ Thinking…"),
            "{tick1:?}"
        );
        assert!(!tick1.contains("msg 24") && !tick1.contains("\x1b[2J"));
        assert!(tick1.contains('┃') || tick1.contains('│'));

        // Retry stops tick-only repaints.
        chat.progress(crate::llm::Progress::Retrying("Retry 1/3".into()));
        let retry_frame = renderer.render(&mut chat, size).to_owned();
        assert!(retry_frame.contains(&format!("{ACCENT}◦{BASE} {MUTED}Retry 1/3")));
        renderer.set_shimmer_tick(2);
        assert_eq!(renderer.render(&mut chat, size), "");

        // Clear retry, scroll offscreen: tick-only returns empty.
        chat.retry = None;
        chat.scroll.push(Scroll::Top);
        let _ = renderer.render(&mut chat, size);
        renderer.set_shimmer_tick(3);
        assert_eq!(renderer.render(&mut chat, size), "");
    }

    #[test]
    fn fullscreen_overlays_do_not_flicker_on_shimmer_tick() {
        use crate::llm::Progress::Started;
        use crate::storage::SessionDir;
        use shimmer::ColorLevel;

        let temp = tempfile::tempdir().unwrap();
        let dir = SessionDir::pending(temp.path(), chrono::Local::now().date_naive());
        let mut chat = Chat::default();
        chat.restore_chat(dir).unwrap();
        chat.messages.push(('●', "background".into()));
        chat.progress(Started {
            name: "exec".into(),
            target: "sleep 5".into(),
        });
        let mut renderer = Renderer::default();
        renderer.set_color_level(ColorLevel::TrueColor);
        let size = (60, 16);
        let _ = renderer.render(&mut chat, size);

        // /agents overlay returns empty on tick-only render and restores chat on close.
        chat.input(b"/agents\r");
        assert!(has_fullscreen_overlay(&chat));
        let _ = renderer.render(&mut chat, size);
        renderer.set_shimmer_tick(1);
        assert_eq!(renderer.render(&mut chat, size), "");
        chat.panel = None;
        assert!(renderer.render(&mut chat, size).contains("background"));

        // /resume overlay returns empty on tick-only render and restores chat on close.
        chat.input(b"/resume\r");
        assert!(has_fullscreen_overlay(&chat));
        let _ = renderer.render(&mut chat, size);
        renderer.set_shimmer_tick(2);
        assert_eq!(renderer.render(&mut chat, size), "");
        chat.picker = None;
        assert!(renderer.render(&mut chat, size).contains("background"));
    }

    #[test]
    fn format_bytes_and_pending_activity_rendering_rules() {
        use crate::llm::StreamingCall;
        use shimmer::{ColorLevel, ShimmerFrame, ShimmerStyle};

        assert_eq!(format_bytes(0), "0 B");
        assert_eq!(format_bytes(256), "256 B");
        assert_eq!(format_bytes(1023), "1023 B");
        assert_eq!(format_bytes(1024), "1 KB");
        assert_eq!(format_bytes(2458), "2.4 KB");
        assert_eq!(format_bytes(1_048_576), "1 MB");
        assert_eq!(format_bytes(1_572_864), "1.5 MB");

        let style = ShimmerStyle {
            level: ColorLevel::TrueColor,
            light: false,
            accent: Some([240, 198, 116]),
        };
        let render_pending = |calls: &[StreamingCall], row: usize, width: usize, tick: u64| {
            let empty = crate::chat::Activity::default();
            let pending = pending_actions(calls);
            let mut out = String::new();
            draw_activity(
                &mut out,
                &empty,
                &pending,
                row,
                width,
                ShimmerFrame { tick, style },
            );
            out
        };
        let call = |index, name: &str, name_ready, target: &str, bytes| StreamingCall {
            index,
            name: name.into(),
            name_ready,
            target: target.into(),
            bytes,
        };

        // Split/unready name renders as Calling without leaking "wr"; size shown once >= 256 B.
        assert_eq!(
            crate::team::strip_ansi(&render_pending(&[call(0, "wr", false, "", 12)], 0, 60, 0)),
            " ⠋ Calling"
        );
        assert_eq!(
            crate::team::strip_ansi(&render_pending(&[call(0, "wr", false, "", 512)], 0, 60, 0)),
            " ⠋ Calling 512 B"
        );

        // Normal active labels without Preparing or "{name} · " prefix; write/edit and
        // empty-target tools show size >= 256 B while non-empty exec/read omit it.
        let write0 = render_pending(&[call(0, "write", true, "src/app.rs", 2458)], 0, 60, 0);
        let write1 = render_pending(&[call(0, "write", true, "src/app.rs", 2458)], 0, 60, 1);
        assert_ne!(write0, write1);
        assert_eq!(
            crate::team::strip_ansi(&write0),
            " ⠋ Writing src/app.rs · 2.4 KB"
        );
        assert!(!write0.contains("Preparing"));
        assert!(
            write0.ends_with(&format!("\x1b[22;39m src/app.rs · 2.4 KB{RESET}")),
            "{write0:?}"
        );
        assert_eq!(
            crate::team::strip_ansi(&render_pending(
                &[call(0, "write", true, "", 2048)],
                0,
                60,
                0
            )),
            " ⠋ Writing 2 KB"
        );
        // Empty pending target suppresses the &action.name fallback (no "Writing write").
        assert_eq!(
            crate::team::strip_ansi(&render_pending(&[call(0, "write", true, "", 12)], 0, 60, 0)),
            " ⠋ Writing"
        );
        assert_eq!(
            crate::team::strip_ansi(&render_pending(&[call(0, "exec", true, "", 512)], 0, 60, 0)),
            " ⠋ Running 512 B"
        );
        assert_eq!(
            crate::team::strip_ansi(&render_pending(
                &[call(0, "exec", true, "cargo test", 4096)],
                0,
                60,
                0
            )),
            " ⠋ Running cargo test"
        );
        assert_eq!(
            crate::team::strip_ansi(&render_pending(
                &[call(0, "read", true, "src/main.rs", 300)],
                0,
                60,
                0
            )),
            " ⠋ Reading src/main.rs"
        );

        // exec tail-truncates while write head-truncates preserving the trailing size suffix.
        let narrow_exec = crate::team::strip_ansi(&render_pending(
            &[call(
                0,
                "exec",
                true,
                "very_long_command_that_must_truncate",
                4096,
            )],
            0,
            24,
            0,
        ));
        assert!(narrow_exec.ends_with('…'), "{narrow_exec:?}");
        let narrow_write = crate::team::strip_ansi(&render_pending(
            &[call(
                0,
                "write",
                true,
                "src/deeply/nested/layout_preview.rs",
                2458,
            )],
            0,
            28,
            0,
        ));
        assert!(narrow_write.ends_with("2.4 KB"), "{narrow_write:?}");

        // Grouped pending batch uses standard "{count} actions" header with spinner + normal labels.
        let batch = [
            call(0, "write", true, "a.rs", 1024),
            call(1, "wait_agent", true, "team", 2),
        ];
        assert_eq!(
            render_pending(&batch, 0, 60, 2),
            format!(" {ACCENT}⠹{BASE} {MUTED}2 actions{RESET}")
        );
        assert_eq!(
            crate::team::strip_ansi(&render_pending(&batch, 1, 60, 2)),
            " ├ Writing a.rs · 1 KB"
        );
        assert_eq!(
            crate::team::strip_ansi(&render_pending(&batch, 2, 60, 2)),
            " └ Waiting for team"
        );
    }

    #[test]
    fn pending_calls_render_below_streaming_text_fast_path_and_skip_copy() {
        use crate::llm::{Progress, StreamingCall};
        use shimmer::ColorLevel;

        let mut chat = Chat::default();
        chat.status = Some("model-x".into());
        for i in 0..20 {
            chat.messages.push(('●', format!("history {i}")));
        }
        chat.waiting = true;
        chat.append_delta("Applying layout update…");

        let mut renderer = Renderer::default();
        renderer.set_color_level(ColorLevel::TrueColor);
        let size = (60, 12);
        let _ = renderer.render(&mut chat, size);

        // First pending call appears beneath streaming ● (not muted ◦) with its normal label.
        chat.progress(Progress::Calling(vec![StreamingCall {
            index: 0,
            name: "write".into(),
            name_ready: true,
            target: "src/a.rs".into(),
            bytes: 1024,
        }]));
        let frame = renderer.render(&mut chat, size).to_owned();
        let plain = crate::team::strip_ansi(&frame);
        assert!(plain.contains("● Applying layout update…"), "{plain:?}");
        assert!(!plain.contains("◦ Applying layout update…"), "{plain:?}");
        assert!(plain.contains("⠋ Writing src/a.rs · 1 KB"), "{plain:?}");
        assert!(!plain.contains("Preparing"), "{plain:?}");
        assert!(!plain.contains("Thinking…"), "{plain:?}");

        // Virtual pending rows are ignored by copy_row and copy_target.
        let pending_index = renderer.viewport.total - 1;
        let (pid, pstart) = renderer.history.start(pending_index);
        assert!(!renderer.history.copy_row(&chat, pid, pstart, 0));
        chat.copy_latest = true;
        assert_eq!(
            renderer.copy_target(&mut chat),
            Some(chat.messages.len() - 1)
        );

        // pending_epoch-only update repaints only the virtual pending row with scrollbar intact.
        chat.progress(Progress::Calling(vec![StreamingCall {
            index: 0,
            name: "write".into(),
            name_ready: true,
            target: "src/a.rs".into(),
            bytes: 2458,
        }]));
        let epoch_tick = renderer.render(&mut chat, size).to_owned();
        let epoch_plain = crate::team::strip_ansi(&epoch_tick);
        assert!(
            epoch_plain.contains("Writing src/a.rs · 2.4 KB"),
            "{epoch_plain:?}"
        );
        assert!(!epoch_tick.contains("Applying layout update…"));
        assert!(!epoch_tick.contains("history 19"));
        assert!(!epoch_tick.contains("model-x"));
        assert!(!epoch_tick.contains("\x1b[2J"));
        assert!(epoch_tick.contains('┃') || epoch_tick.contains('│'));

        // shimmer_tick-only update rotates spinner and skips other rows.
        renderer.set_shimmer_tick(1);
        let shimmer_tick = renderer.render(&mut chat, size).to_owned();
        assert!(crate::team::strip_ansi(&shimmer_tick).contains("⠙ Writing"));
        assert!(!shimmer_tick.contains("Applying layout update…"));

        // Under NoColor, pending_epoch updates still repaint the new text, while tick-only is empty.
        renderer.set_color_level(ColorLevel::NoColor);
        let _ = renderer.render(&mut chat, size);
        renderer.set_shimmer_tick(2);
        assert_eq!(renderer.render(&mut chat, size), "");
        chat.progress(Progress::Calling(vec![StreamingCall {
            index: 0,
            name: "write".into(),
            name_ready: true,
            target: "src/a.rs".into(),
            bytes: 4096,
        }]));
        let nc_update = renderer.render(&mut chat, size).to_owned();
        assert!(nc_update.contains("Writing src/a.rs · 4 KB"));
        assert!(!nc_update.contains("Applying layout update…"));
        renderer.set_color_level(ColorLevel::TrueColor);
        let _ = renderer.render(&mut chat, size);

        // Scrolled offscreen: pending_epoch and shimmer_tick updates emit empty frames.
        chat.scroll.push(Scroll::Top);
        let _ = renderer.render(&mut chat, size);
        renderer.set_shimmer_tick(3);
        assert_eq!(renderer.render(&mut chat, size), "");
        chat.progress(Progress::Calling(vec![StreamingCall {
            index: 0,
            name: "write".into(),
            name_ready: true,
            target: "src/a.rs".into(),
            bytes: 8192,
        }]));
        assert_eq!(renderer.render(&mut chat, size), "");

        // Commentary preserves pending_calls (no Thinking… flash); Started switches to ◦ + Writing.
        chat.scroll.push(Scroll::Bottom);
        chat.progress(Progress::Commentary("Applying layout update…".into()));
        let comm = crate::team::strip_ansi(renderer.render(&mut chat, size));
        assert!(comm.contains("Writing src/a.rs · 8 KB"));
        assert!(!comm.contains("Thinking…"));
        chat.progress(Progress::Started {
            name: "write".into(),
            target: "src/a.rs".into(),
        });
        let started = crate::team::strip_ansi(renderer.render(&mut chat, size));
        assert!(started.contains("◦ Applying layout update…"), "{started:?}");
        assert!(started.contains("Writing src/a.rs"), "{started:?}");
        assert!(!started.contains("8 KB"), "{started:?}");
        assert!(!started.contains("Preparing"));
    }

    #[test]
    fn pending_calls_merge_into_last_activity_and_transition_seamlessly() {
        use crate::llm::{Progress, StreamingCall};
        use shimmer::ColorLevel;

        let call = |index, name: &str, target: &str, bytes| StreamingCall {
            index,
            name: name.into(),
            name_ready: true,
            target: target.into(),
            bytes,
        };
        let mut chat = Chat::default();
        chat.status = Some("model-x".into());
        chat.waiting = true;
        chat.messages.push(('›', "update".into()));
        chat.progress(Progress::Started {
            name: "read".into(),
            target: "a.rs".into(),
        });
        chat.progress(Progress::Finished {
            error: None,
            name: None,
            target: None,
        });

        let mut renderer = Renderer::default();
        renderer.set_color_level(ColorLevel::TrueColor);
        let size = (80, 24);
        let _ = renderer.render(&mut chat, size);
        let single_marks = |r: &Renderer, c: &Chat| -> String {
            (0..r.viewport.total)
                .map(|row| r.history.line(c, row).0)
                .collect()
        };
        assert_eq!(single_marks(&renderer, &chat), " ›  ◆ …");

        // Single completed action + 1 pending expands cleanly from 1 row to 3 (header + 2 rows).
        chat.progress(Progress::Calling(vec![call(0, "exec", "cargo check", 32)]));
        assert!(merges_pending_into_last_activity(&chat));
        assert_eq!(renderer.history.virtual_tail_count(&chat), (0, 0));
        let grown = crate::team::strip_ansi(renderer.render(&mut chat, size));
        assert_eq!(single_marks(&renderer, &chat), " ›  ◆◆◆ ");
        assert!(grown.contains("⠋ 2 actions"), "{grown:?}");
        assert!(grown.contains("├ Read"), "{grown:?}");
        assert!(grown.contains("└ Running"), "{grown:?}");
        assert!(!grown.contains("Preparing"), "{grown:?}");

        // Transition into 2 completed actions, then merge 2 pending calls directly into the list.
        chat.progress(Progress::Started {
            name: "exec".into(),
            target: "cargo check".into(),
        });
        chat.progress(Progress::Finished {
            error: None,
            name: None,
            target: None,
        });
        let _ = renderer.render(&mut chat, size);
        let msg_count = chat.messages.len();
        let saved_actions = chat.activities[&1].actions.len();

        chat.progress(Progress::Calling(vec![
            call(0, "write", "src/x.rs", 2048),
            call(1, "exec", "cargo test", 64),
        ]));
        let merged = renderer.render(&mut chat, size).to_owned();
        let merged_plain = crate::team::strip_ansi(&merged);
        assert_eq!(chat.messages.len(), msg_count);
        assert_eq!(chat.activities[&1].actions.len(), saved_actions);
        assert_eq!(single_marks(&renderer, &chat), " ›  ◆◆◆◆◆ ");
        assert!(merged_plain.contains("⠋ 4 actions"), "{merged_plain:?}");
        assert!(merged_plain.contains("├ Read"), "{merged_plain:?}");
        assert!(merged_plain.contains("├ Ran"), "{merged_plain:?}");
        assert!(
            merged_plain.contains("├ Writing src/x.rs · 2 KB"),
            "{merged_plain:?}"
        );
        assert!(
            merged_plain.contains("└ Running cargo test"),
            "{merged_plain:?}"
        );
        assert!(!merged_plain.contains("Preparing"), "{merged_plain:?}");

        // Merged pending rows are never copy targets.
        let last_merged = renderer.viewport.total - 2;
        let (mid, mstart) = renderer.history.start(last_merged);
        assert!(!renderer.history.copy_row(&chat, mid, mstart, 0));

        // shimmer_tick-only fast path repaints only header + pending rows, skipping completed ones.
        renderer.set_shimmer_tick(1);
        let tick = renderer.render(&mut chat, size).to_owned();
        let tick_plain = crate::team::strip_ansi(&tick);
        assert!(tick_plain.contains("⠙ 4 actions"), "{tick_plain:?}");
        assert!(tick_plain.contains("src/x.rs · 2 KB"), "{tick_plain:?}");
        assert!(tick_plain.contains("cargo test"), "{tick_plain:?}");
        assert!(!tick_plain.contains("a.rs"), "{tick_plain:?}");
        assert!(!tick_plain.contains("cargo check"), "{tick_plain:?}");
        assert!(!tick.contains("model-x"), "{tick:?}");

        // Under NoColor, pending_epoch update repaints merged pending rows while tick-only is empty.
        renderer.set_color_level(ColorLevel::NoColor);
        let _ = renderer.render(&mut chat, size);
        renderer.set_shimmer_tick(2);
        assert_eq!(renderer.render(&mut chat, size), "");
        chat.progress(Progress::Calling(vec![
            call(0, "write", "src/x.rs", 4096),
            call(1, "exec", "cargo test", 64),
        ]));
        let nc = renderer.render(&mut chat, size).to_owned();
        assert!(nc.contains("Writing src/x.rs · 4 KB"), "{nc:?}");
        assert!(!nc.contains("4 actions"), "{nc:?}");
        assert!(!nc.contains("a.rs"), "{nc:?}");
        renderer.set_color_level(ColorLevel::TrueColor);
        let _ = renderer.render(&mut chat, size);

        // Merged 2 completed + 2 pending stays at the same total row count through Started/Finished.
        let merged_total = renderer.viewport.total;
        chat.progress(Progress::Started {
            name: "write".into(),
            target: "src/x.rs".into(),
        });
        let ms0 = crate::team::strip_ansi(renderer.render(&mut chat, size));
        assert_eq!(renderer.viewport.total, merged_total);
        assert_eq!(single_marks(&renderer, &chat), " ›  ◆◆◆◆◆ ");
        assert!(ms0.contains("Writing src/x.rs") && !ms0.contains("4 KB"));
        assert!(ms0.contains("Running cargo test"));
        chat.progress(Progress::Finished {
            error: None,
            name: None,
            target: None,
        });
        let mf0 = crate::team::strip_ansi(renderer.render(&mut chat, size));
        assert_eq!(renderer.viewport.total, merged_total);
        assert!(mf0.contains("Wrote") && mf0.contains("Running cargo test"));
        assert!(!mf0.contains("Thinking…"));
        chat.progress(Progress::Started {
            name: "exec".into(),
            target: "cargo test".into(),
        });
        let ms1 = crate::team::strip_ansi(renderer.render(&mut chat, size));
        assert_eq!(renderer.viewport.total, merged_total);
        assert!(ms1.contains("Wrote") && ms1.contains("Running cargo test"));

        // Seamless standalone 2 pending -> Started(0) -> Finished(0) -> Started(1) keeps
        // 3 rendered activity rows (header + 2 rows) throughout with no Thinking… flash.
        let mut solo = Chat::default();
        solo.status = Some("model-x".into());
        solo.waiting = true;
        solo.messages.push(('›', "run".into()));
        let mut solo_r = Renderer::default();
        solo_r.set_color_level(ColorLevel::TrueColor);
        solo.progress(Progress::Calling(vec![
            call(0, "write", "src/x.rs", 2048),
            call(1, "exec", "cargo test", 64),
        ]));
        let f0 = crate::team::strip_ansi(solo_r.render(&mut solo, size));
        assert_eq!(
            single_marks(&solo_r, &solo)
                .chars()
                .filter(|&c| c == '◆')
                .count(),
            3
        );
        assert!(
            f0.contains("2 actions") && f0.contains("src/x.rs · 2 KB") && f0.contains("cargo test")
        );

        solo.progress(Progress::Started {
            name: "write".into(),
            target: "src/x.rs".into(),
        });
        let f1 = crate::team::strip_ansi(solo_r.render(&mut solo, size));
        let total_started = solo_r.viewport.total;
        assert_eq!(single_marks(&solo_r, &solo), " ›  ◆◆◆ ");
        assert!(f1.contains("2 actions") && f1.contains("Writing src/x.rs"));
        assert!(!f1.contains("2 KB"), "{f1:?}");
        assert!(f1.contains("cargo test"), "{f1:?}");

        solo.progress(Progress::Finished {
            error: None,
            name: None,
            target: None,
        });
        let f2 = crate::team::strip_ansi(solo_r.render(&mut solo, size));
        assert_eq!(solo_r.viewport.total, total_started);
        assert_eq!(single_marks(&solo_r, &solo), " ›  ◆◆◆ ");
        assert!(f2.contains("Wrote"), "{f2:?}");
        assert!(f2.contains("cargo test"), "{f2:?}");
        assert!(!f2.contains("Thinking…"), "{f2:?}");

        solo.progress(Progress::Started {
            name: "exec".into(),
            target: "cargo test".into(),
        });
        let f3 = crate::team::strip_ansi(solo_r.render(&mut solo, size));
        assert_eq!(solo_r.viewport.total, total_started);
        assert_eq!(single_marks(&solo_r, &solo), " ›  ◆◆◆ ");
        assert!(f3.contains("Wrote") && f3.contains("Running cargo test"));
    }

    #[test]
    fn streaming_trailing_newlines_keep_single_blank_row_above_pending_calls() {
        use crate::llm::{Progress, StreamingCall};

        let sample_call = || StreamingCall {
            index: 0,
            name: "write".into(),
            name_ready: true,
            target: "src/a.rs".into(),
            bytes: 512,
        };
        let marks = |r: &Renderer, c: &Chat| -> String {
            (0..r.viewport.total)
                .map(|row| r.history.line(c, row).0)
                .collect()
        };
        let gap_between = |r: &Renderer, c: &Chat, a: char, b: char| -> usize {
            let seq: Vec<char> = (0..r.viewport.total)
                .map(|row| r.history.line(c, row).0)
                .collect();
            let start = seq.iter().position(|&ch| ch == a).expect("first mark");
            let end = seq.iter().position(|&ch| ch == b).expect("second mark");
            assert!(seq[start + 1..end].iter().all(|&ch| ch == ' '), "{seq:?}");
            end - start - 1
        };
        let size = (80, 24);

        // Both plain text and markdown ending in "\n\n" match Commentary + Started (1 blank row).
        for text in ["I'll inspect...\n\n", "**I'll inspect...**\n\n"] {
            let mut streaming = Chat::default();
            streaming.waiting = true;
            streaming.messages.push(('›', "hi".into()));
            streaming.append_delta(text);
            let mut sr = Renderer::default();
            let _ = sr.render(&mut streaming, size);
            streaming.progress(Progress::Calling(vec![sample_call()]));
            let _ = sr.render(&mut streaming, size);

            let mut commentary = Chat::default();
            commentary.waiting = true;
            commentary.messages.push(('›', "hi".into()));
            commentary.progress(Progress::Commentary(text.into()));
            commentary.progress(Progress::Started {
                name: "write".into(),
                target: "src/a.rs".into(),
            });
            let mut cr = Renderer::default();
            let _ = cr.render(&mut commentary, size);

            assert_eq!(gap_between(&sr, &streaming, '●', '◆'), 1, "{text:?}");
            assert_eq!(gap_between(&cr, &commentary, '●', '◆'), 1, "{text:?}");

            // Superseded after Calling drops the trimmed tail cleanly with no panic or stray rows.
            streaming.progress(Progress::Superseded);
            let _ = sr.render(&mut streaming, size);
            assert_eq!(marks(&sr, &streaming), " ›  …");
        }

        // Whitespace-only streaming "\n\n" after a user bubble leaves no stray ● or double gap.
        let mut after_user = Chat::default();
        after_user.waiting = true;
        after_user.messages.push(('›', "hi".into()));
        after_user.append_delta("\n\n");
        let mut ur = Renderer::default();
        let _ = ur.render(&mut after_user, size);
        after_user.progress(Progress::Calling(vec![sample_call()]));
        let _ = ur.render(&mut after_user, size);
        assert_eq!(marks(&ur, &after_user), " ›  ◆");
        assert_eq!(after_user.messages.len(), 1);
        after_user.progress(Progress::Retrying("retry".into()));
        let _ = ur.render(&mut after_user, size);
        assert_eq!(marks(&ur, &after_user), " ›  …");

        // Whitespace-only streaming "\n\n" after a prior activity rewinds to restore its
        // trailing sentinel and merges pending calls directly into it.
        let mut after_act = Chat::default();
        after_act.waiting = true;
        after_act.messages.push(('›', "hi".into()));
        after_act.progress(Progress::Started {
            name: "read".into(),
            target: "a.rs".into(),
        });
        after_act.progress(Progress::Finished {
            error: None,
            name: None,
            target: None,
        });
        after_act.append_delta("\n\n");
        let mut ar = Renderer::default();
        let _ = ar.render(&mut after_act, size);
        after_act.progress(Progress::Calling(vec![sample_call()]));
        let _ = ar.render(&mut after_act, size);
        assert_eq!(marks(&ar, &after_act), " ›  ◆◆◆ ");
        let mut fresh = Renderer::default();
        let _ = fresh.render(&mut after_act, size);
        assert_eq!(ar.history.extra, fresh.history.extra);
    }
}
