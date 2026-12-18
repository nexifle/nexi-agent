//! One inline command inspector, with a fixed toolbar and a scrollable body.
use super::*;
use crate::chat::{Action, ActionState, ExecDetail, ExecKey};

use std::time::{Duration, Instant};

const PANEL_INDENT: &str = "   ";
const CHAIN_DELAY: Duration = Duration::from_millis(180);

type Key = (usize, usize);

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Part {
    Command,
    Output,
}

pub(crate) struct CopyRequest {
    key: Key,
    part: Part,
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

struct Panel {
    cols: usize,
    available: usize,
    lines: Vec<String>,
    divider: Option<usize>,
    has_output: bool,
    top: usize,
    height: usize,
}

fn detail(action: &Action) -> Option<&ExecDetail> {
    (action.name == "exec" && action.state != ActionState::Running)
        .then_some(action.exec.as_ref())?
}

pub(super) fn command_width(cols: usize, width: usize) -> usize {
    width.saturating_sub(2 * usize::from(copy_column(cols).is_some()))
}

fn clipped(action: &Action, exec: &ExecDetail, width: usize) -> bool {
    let label = match &action.state {
        ActionState::Failed(reason) => reason.as_str(),
        _ => "Ran",
    };
    exec.command.contains('\n') || label.width() + 1 + action.target.width() > width
}

fn add_lines(lines: &mut Vec<String>, text: &str, width: usize) {
    let safe = clean(&crate::team::strip_ansi(text));
    for line in safe.lines() {
        let mut start = 0;
        wrap(line, width, |end| {
            if end > start {
                lines.push(line[start..end].to_owned());
                start = end;
            }
        });
        lines.push(line[start..].to_owned());
    }
}

impl Panel {
    fn new(
        action: &Action,
        exec: &ExecDetail,
        cols: usize,
        available: usize,
        width: usize,
    ) -> Self {
        let mut lines = Vec::new();
        let body_width = cols.saturating_sub(PANEL_INDENT.len() + 6).max(1);
        let has_output = !exec.output.is_empty();
        if clipped(action, exec, command_width(cols, width)) || !has_output {
            add_lines(&mut lines, &exec.command, body_width);
        }
        let mut divider = None;
        if has_output {
            if !lines.is_empty() {
                divider = Some(lines.len());
                lines.push(String::new());
            }
            add_lines(&mut lines, &exec.output, body_width);
        }
        let height = lines
            .len()
            .min((available / 2).clamp(1, 12))
            .min(available - 4);
        Self {
            cols,
            available,
            lines,
            divider,
            has_output,
            top: 0,
            height,
        }
    }

    fn scroll_top(&self, top: usize, delta: isize) -> usize {
        top.saturating_add_signed(delta)
            .min(self.lines.len() - self.height)
    }

    fn compact(&self) -> bool {
        self.lines.len() == 1 && self.lines[0].width() + 3 <= self.cols - PANEL_INDENT.len() - 6
    }

    fn rows(&self) -> usize {
        self.height + if self.compact() { 2 } else { 3 }
    }

    fn buttons(&self) -> impl Iterator<Item = (Part, usize, &'static str)> {
        let (cmd, out) = if self.cols >= 35 {
            ("Command", "Output")
        } else if self.cols >= 25 {
            ("Cmd", "Out")
        } else {
            ("C", "O")
        };
        let right = self.cols - 3;
        let out_start = right - out.len() - 2;
        let end = if self.has_output {
            out_start - 3
        } else {
            right
        };
        [
            (Part::Command, end - cmd.len() - 2, cmd),
            (Part::Output, out_start, out),
        ]
        .into_iter()
        .take(if self.has_output { 2 } else { 1 })
    }

    fn draw(
        &self,
        frame: &mut String,
        row: usize,
        feedback: Option<(Part, bool)>,
        style: shimmer::ShimmerStyle,
        continues: bool,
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
            if self.compact() {
                let part = if self.has_output {
                    Part::Output
                } else {
                    Part::Command
                };
                let (color, icon) = copy_icon(part);
                let text = &self.lines[0];
                let gap = " ".repeat(inner - text.width() - 3);
                write!(frame, " {RESET}{text}{gap}{color}{icon} {edge}│{RESET}").unwrap();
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
            let divider = self.divider == Some(index);
            if divider {
                let label = prefix(" Output ", inner);
                write!(frame, "├{label}{}", "─".repeat(inner - label.width())).unwrap();
            } else {
                let text = prefix(&self.lines[index], inner - 2);
                let gap = " ".repeat(inner - 1 - text.width());
                write!(frame, "│ {RESET}{text}{gap}").unwrap();
            }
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

    // Map a visual offset back to its action, or to a row inside the inspector.
    pub(super) fn row(&self, id: usize, tree: bool, offset: usize) -> Result<usize, usize> {
        let rows = self.rows(id);
        if rows == 0 {
            return Ok(offset);
        }
        let first = self.selected.unwrap().1 + usize::from(tree) + 1;
        if offset < first {
            Ok(offset)
        } else if offset < first + rows {
            Err(offset - first)
        } else {
            Ok(offset - rows)
        }
    }

    pub(super) fn draw(
        &self,
        frame: &mut String,
        row: usize,
        style: shimmer::ShimmerStyle,
        count: usize,
    ) {
        let continues = self.selected.is_some_and(|(_, index)| index + 1 < count);
        let feedback = self
            .feedback
            .filter(|(key, _, _)| Some(*key) == self.selected)
            .map(|(_, part, ok)| (part, ok));
        self.panel
            .as_ref()
            .unwrap()
            .draw(frame, row, feedback, style, continues);
    }

    fn show_inline_copy(&self, key: Key) -> bool {
        self.selected != Some(key)
            || self
                .panel
                .as_ref()
                .is_some_and(|p| p.compact() && p.has_output)
    }

    pub(super) fn icon(
        &self,
        frame: &mut String,
        key: Key,
        action: &Action,
        cols: usize,
        width: usize,
    ) {
        let Some(exec) = detail(action) else { return };
        let Some(col) = copy_column(cols) else { return };
        let arrow = if self.selected == Some(key) {
            "▾"
        } else if !exec.output.is_empty() || clipped(action, exec, width) {
            "▸"
        } else {
            " "
        };
        if !self.show_inline_copy(key) {
            write!(frame, "\x1b[{}G{MUTED}{arrow}{RESET}", col - 2).unwrap();
            return;
        }
        let icon = match self.feedback {
            Some((k, Part::Command, true)) if k == key => "✓",
            Some((k, Part::Command, false)) if k == key => "×",
            _ => "⧉",
        };
        write!(frame, "\x1b[{}G{MUTED}{arrow} {icon}{RESET}", col - 2).unwrap();
    }
}

impl History {
    pub(super) fn layout_exec(&mut self, chat: &Chat, cols: usize, visible: usize, width: usize) {
        let inspector = &mut self.inspector;
        if inspector.selected.is_none() && inspector.panel.is_none() {
            return;
        }
        if !inspector.reveal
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
        if let Some((id, index)) = inspector.selected
            && let Some(action) = chat.activities.get(&id).and_then(|g| g.actions.get(index))
            && let Some(exec) = detail(action)
            && cols >= 20
            && visible >= 5
        {
            let mut panel = Panel::new(action, exec, cols, visible, width);
            if !inspector.reveal
                && let Some(old) = old
            {
                panel.top = panel.scroll_top(0, old.top as isize);
            }
            inspector.panel = Some(panel);
            inspector.reveal = true;
        } else {
            inspector.selected = None;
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
        let tree = tree_at(chat, id);
        let row = id
            + self.extra.partition_point(|&(msg, _)| msg < id)
            + usize::from(self.padded)
            + usize::from(tree)
            + index;
        let bottom = row + 1 + self.inspector.rows(id);
        let top = self
            .top
            .unwrap_or_else(|| (self.indexed + self.extra.len()).saturating_sub(visible));
        self.top = Some(top.min(row).max(bottom.saturating_sub(visible)));
    }
}

fn tree_at(chat: &Chat, id: usize) -> bool {
    let pending = if merged_pending_id(chat) == Some(id) {
        chat.pending_calls.len()
    } else {
        0
    };
    chat.activities[&id].actions.len() + pending > 1
}

impl Renderer {
    pub fn exec_feedback(&mut self, request: Option<(&CopyRequest, bool)>) {
        let inspector = &mut self.history.inspector;
        inspector.feedback = request.map(|(r, ok)| (r.key, r.part, ok));
        inspector.epoch = inspector.epoch.wrapping_add(1);
    }

    pub fn exec_input(&mut self, chat: &mut Chat) -> Option<CopyRequest> {
        self.exec_input_at(chat, Instant::now())
    }

    fn exec_input_at(&mut self, chat: &mut Chat, now: Instant) -> Option<CopyRequest> {
        let view = self.viewport;
        let cols = self.size.0;
        let mut selected = self.history.inspector.selected;
        let mut copy = None;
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
                ExecKey::Output => {
                    copy = Some(Part::Output);
                    selected
                }
            };
        }
        if selected.is_some() && std::mem::take(&mut chat.copy_latest) {
            copy = Some(Part::Command);
        }
        let first = view.height.saturating_sub(view.total);
        let inspector = &self.history.inspector;
        let width = command_width(cols, self.history.width);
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
            if !(first..view.height).contains(&row) || col >= cols {
                return true;
            }
            let (id, start) = self.history.start(view.top + row - first);
            let Some(group) = chat.activities.get(&id) else {
                return true;
            };
            if start == usize::MAX || (self.history.padded && start == 0) {
                return true;
            }
            let tree = tree_at(chat, id);
            let offset = start - usize::from(self.history.padded);
            match inspector.row(id, tree, offset) {
                Err(line) if (PANEL_INDENT.len() + 1..=cols - 2).contains(&col) => {
                    let panel = inspector.panel.as_ref().unwrap();
                    if let Some(n) = wheel {
                        return pass_to_chat(panel, n);
                    } else if line == 1 && panel.compact() {
                        if col.abs_diff(cols - 4) <= 1 {
                            copy = Some(if panel.has_output {
                                Part::Output
                            } else {
                                Part::Command
                            });
                        }
                    } else if line == 1 {
                        copy = panel
                            .buttons()
                            .find(|(_, x, text)| (*x - 1..*x + text.width() + 3).contains(&col))
                            .map(|(part, _, _)| part);
                    }
                    false
                }
                Ok(row) if wheel.is_none() && row >= usize::from(tree) => {
                    let index = row - usize::from(tree);
                    let Some(action) = group.actions.get(index) else {
                        return true;
                    };
                    let Some(exec) = detail(action) else {
                        return true;
                    };
                    let key = (id, index);
                    if copy_column(cols) == Some(col) {
                        if inspector.show_inline_copy(key) {
                            inline = Some(key);
                        }
                    } else if copy_column(cols).is_some_and(|x| col.abs_diff(x) == 1) {
                        return false;
                    } else if selected == Some(key) {
                        selected = None;
                    } else if exec.output.is_empty() && !clipped(action, exec, width) {
                        inline = Some(key);
                    } else {
                        selected = Some(key);
                    }
                    false
                }
                _ => true,
            }
        });
        chat.scroll = scroll;
        let inspector = &mut self.history.inspector;
        inspector.edge_since = edge_since;
        if selected != inspector.selected {
            inspector.dirty_from = inspector.selected.map(|key| key.0);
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
        let (key, part) = if let Some(key) = inline {
            (key, Part::Command)
        } else {
            (selected?, copy?)
        };
        let exec = detail(chat.activities.get(&key.0)?.actions.get(key.1)?)?;
        let text = match part {
            Part::Command => &exec.command,
            Part::Output => &exec.output,
        };
        (!text.is_empty()).then(|| CopyRequest {
            key,
            part,
            text: text.clone(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::Progress;

    fn command(chat: &mut Chat, command: &str, output: &str) {
        chat.progress(Progress::Started {
            name: "exec".into(),
            target: command.into(),
        });
        chat.progress(Progress::ExecOutput(output.into()));
        chat.progress(Progress::Finished {
            error: None,
            name: None,
            target: None,
        });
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
                        cols,
                        available: 20,
                        lines: vec!["世界".into(); height],
                        divider: None,
                        has_output: true,
                        top: 0,
                        height,
                    };
                    for row in 0..panel.rows() {
                        let mut frame = String::new();
                        panel.draw(&mut frame, row, None, style, false);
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
        let mut panel = Panel {
            cols: 48,
            available: 16,
            lines: vec![String::new(); 16],
            divider: Some(4),
            has_output: true,
            top: 0,
            height: 8,
        };
        let mut frame = String::new();
        panel.draw(&mut frame, 6, None, Default::default(), false);
        assert!(frame.ends_with(&format!("┤{RESET}")));
        panel.top = panel.scroll_top(0, 2);
        for (row, stroke) in [(3, "┃"), (4, "┨"), (5, "┃")] {
            frame.clear();
            panel.draw(&mut frame, row, None, Default::default(), false);
            assert!(frame.ends_with(&format!("{ACCENT}{stroke}{RESET}")));
        }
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
            chat.scroll.push(Scroll::Wheel { col: 9, row, delta });
            r.exec_input(&mut chat);
            assert!(chat.scroll.is_empty());
            let frame = r.render(&mut chat, size);
            assert_eq!(
                frame.contains("line"),
                moved,
                "wheel delta {delta} repainted the panel unexpectedly"
            );
        }
    }

    #[test]
    fn panel_edges_pass_wheel_and_page_events_to_history_in_order() {
        let mut chat = Chat::default();
        let mut r = Renderer::default();
        for _ in 0..40 {
            command(&mut chat, "true", "");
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
    fn tree_clicks_scroll_and_copy_full_text_without_moving_history() {
        let mut chat = Chat::default();
        let mut r = Renderer::default();
        let cmd = "printf 'first'\nprintf 'second'";
        let output = (0..60).map(|n| format!("line {n}\n")).collect::<String>();
        command(&mut chat, cmd, &output);
        command(&mut chat, "true", "");
        let size = (72, 36);
        let frame = r.render(&mut chat, size);
        assert!(frame.contains("\x1b[68G") && frame.contains("▸ ⧉"));
        let first = r.viewport.height - r.viewport.total + 2;
        assert_eq!(press(&mut r, &mut chat, 70, first).as_deref(), Some(cmd));
        assert!(press(&mut r, &mut chat, 69, first).is_none());
        assert!(r.history.inspector.selected.is_none());
        assert!(press(&mut r, &mut chat, 68, first).is_none());
        let frame = r.render(&mut chat, size);
        assert!(frame.contains("▾") && !frame.contains("▾ ⧉"));
        let guide = format!(" {MUTED}│{BASE} ");
        assert!(frame.contains("├ Output ") && frame.contains("line 0"));
        assert_eq!(frame.matches(&guide).count(), r.history.inspector.rows(0));
        let row = r.viewport.height - r.viewport.total + 2;
        assert!(press(&mut r, &mut chat, 70, row).is_none());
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
        assert_eq!(press(&mut r, &mut chat, 51, row + 2).as_deref(), Some(cmd));
        assert_eq!(
            press(&mut r, &mut chat, 65, row + 2).as_deref(),
            Some(output.as_str())
        );
        let next = row + 1 + r.history.inspector.rows(0);
        assert_eq!(press(&mut r, &mut chat, 70, next).as_deref(), Some("true"));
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
                frame.contains("▾ ⧉")
                    && frame.contains("hi")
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
                press(&mut r, &mut chat, 62, row).as_deref(),
                Some("echo hi")
            );
            assert_eq!(
                press(&mut r, &mut chat, 60, row + 2).unwrap(),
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
    fn saved_details_round_trip_and_old_rows_remain_readable() {
        let mut chat = Chat::default();
        command(&mut chat, "a\nb", "out");
        let saved = serde_json::to_string(&chat.activities[&0]).unwrap();
        let restored: crate::chat::Activity = serde_json::from_str(&saved).unwrap();
        let exec = detail(&restored.actions[0]).unwrap();
        assert_eq!(exec.command, "a\nb");
        assert_eq!(exec.output, "out");
        let legacy: Action =
            serde_json::from_str(r#"{"name":"exec","target":"a …","state":"Succeeded"}"#).unwrap();
        assert!(detail(&legacy).is_none());
    }
}
