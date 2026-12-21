use super::*;
use crate::commands::{Info, Status as State};
use shimmer::ColorLevel::{self, *};

#[derive(Default)]
pub(in crate::view) struct BackgroundSelectionCache {
    pub command_id: Option<String>,
    pub header_lines: Vec<String>,
    pub output_top: usize,
    pub output_lines: Vec<String>,
}

pub(in crate::view) struct BackgroundSelectionContext<'a> {
    pub selection: Option<&'a selection::Selection>,
    pub feedback: Option<bool>,
    pub map: &'a mut selection::SelectionMap,
    pub cache: &'a mut BackgroundSelectionCache,
}

fn duration(ms: u64) -> String {
    let seconds = ms / 1000;
    format!("{}:{:02}", seconds / 60, seconds % 60)
}

fn safe(text: &str) -> String {
    clean(&crate::team::strip_ansi(text)).replace('\n', " ")
}

impl Panel<'_> {
    // Reserve space below recent tool calls, keeping the two lists independently scrollable.
    pub(super) fn commands(
        &mut self,
        pane: &mut Workspace,
        commands: &[Info],
        top: usize,
        bottom: usize,
        style: shimmer::ShimmerStyle,
    ) -> usize {
        let room = bottom.saturating_sub(top);
        if commands.is_empty() || room == 0 {
            return bottom;
        }
        let visible = (room / 2).max(1).min(commands.len());
        let start = bottom - visible;
        let first = pane.background.window(start, visible);
        if room > 1 {
            let running = commands
                .iter()
                .filter(|info| info.status == State::Running)
                .count();
            self.text(
                start - 1,
                self.colors.accent,
                &format!("Background Commands ({running} running)"),
            );
        }
        for (row, (index, info)) in (start..bottom).zip(commands.iter().enumerate().skip(first)) {
            let mut line = self.line();
            let color = match info.status {
                State::Running => self.colors.accent,
                State::Completed => self.colors.good,
                State::Failed | State::TimedOut => self.colors.bad,
                _ => FAINT,
            };
            let state = format!("{} {}", info.status, duration(info.elapsed_ms));
            let pointer = pane.background.pressed.or(pane.background.hovered);
            let selected = pointer.is_none() && pane.background.selected == index;
            let hovered = pointer == Some(index);
            let pressed = pane.background.pressed == Some(index);
            if pressed || hovered || selected {
                // Fill the row, including the space between the command and status.
                // Keep the sidebar divider and outer padding on the panel surface.
                let highlight = if pressed {
                    "\x1b[0;1;7m"
                } else {
                    match (style.level, style.light, hovered) {
                        (TrueColor, false, true) => "\x1b[0;48;2;62;86;99m",
                        (TrueColor, false, false) => "\x1b[0;48;2;43;63;77m",
                        (TrueColor, true, true) => "\x1b[0;48;2;180;213;224m",
                        (TrueColor, true, false) => "\x1b[0;48;2;209;228;236m",
                        (Ansi256, false, true) => "\x1b[0;48;5;24m",
                        (Ansi256, false, false) => "\x1b[0;48;5;236m",
                        (Ansi256, true, true) => "\x1b[0;48;5;152m",
                        (Ansi256, true, false) => "\x1b[0;48;5;254m",
                        (_, _, true) => "\x1b[0;4;7m",
                        (_, _, false) => "\x1b[0;7m",
                    }
                };
                line.text.push_str(highlight);
                line.surface = highlight;
            }
            // In reverse video a foreground change would split the row fill.
            let reversed =
                pressed || (hovered || selected) && matches!(style.level, NoColor | Ansi16);
            if self.width >= 24 {
                line.put(
                    if reversed { "" } else { self.colors.accent },
                    if selected { "› " } else { "  " },
                    2,
                );
            }
            let command = safe(crate::commands::command_preview(&info.command));
            let space = self.width.saturating_sub(line.used + state.width() + 3);
            let owner = info.owner.rsplit('/').next().unwrap_or_default();
            let owner = fit(&safe(owner), space / 2);
            line.put(
                if reversed { "" } else { NORMAL },
                &format!("{owner}  {command}"),
                space,
            );
            line.right(if reversed { "" } else { color }, &state, 2);
            line.text.push_str(&self.colors.surface);
            self.put(row, line);
            pane.hits.push(self.hit(row, Hit::Background(index)));
        }
        // Leave a blank row between the last activity and the section title.
        start.saturating_sub(2).max(top)
    }
}

pub(in crate::view) fn has_margins(screen: Layout) -> bool {
    screen.cols >= 76 && screen.rows >= 18
}

const CLOSE: &str = " × ";

enum Part {
    Title(State, bool),
    Command(bool, Option<bool>),
    Metadata,
    Heading,
    Output,
    Footer,
    Confirm,
}

struct Dialog {
    screen: Layout,
    left: usize,
    top: usize,
    width: usize,
    height: usize,
    backdrop: &'static str,
    surface: &'static str,
    outline: bool,
    level: ColorLevel,
}

impl Dialog {
    fn new(screen: Layout, level: shimmer::ColorLevel) -> Self {
        let (backdrop, surface) = match level {
            TrueColor => (
                "\x1b[0;38;2;85;90;101;48;2;10;11;14m",
                "\x1b[0;38;2;220;223;230;48;2;28;31;38m",
            ),
            Ansi256 => ("\x1b[0;38;5;240;48;5;232m", "\x1b[0;38;5;253;48;5;235m"),
            Ansi16 | NoColor => ("\x1b[0;2m", RESET),
        };
        let (left, top) = if has_margins(screen) {
            (screen.cols / 14, screen.rows / 10)
        } else {
            (0, 0)
        };
        Self {
            screen,
            left,
            top,
            width: screen.cols - 2 * left,
            height: screen.rows - 2 * top,
            backdrop,
            surface,
            level,
            outline: matches!(level, Ansi16 | NoColor),
        }
    }

    // Clip rather than ellipsize the dimmed workspace. A wide glyph crossing
    // the edge is replaced with padding, never half-painted under the panel.
    fn margin(&self, line: &mut Line<'_>, base: &str, end: usize) {
        let start = line.used;
        let mut col = 0;
        for cluster in base.graphemes(true) {
            let next = col + cluster.width();
            if next > end {
                break;
            }
            if col >= start && next > col {
                line.at(col);
                line.text.push_str(cluster);
                line.used = next;
            }
            col = next;
        }
        line.at(end);
    }

    fn close_col(&self) -> Option<usize> {
        (self.width >= 10).then(|| self.left + self.width - 2 - CLOSE.width())
    }

    fn copy_width(&self) -> usize {
        if self.width >= 26 {
            10
        } else if self.width >= 14 {
            3
        } else {
            0
        }
    }

    fn command_width(&self) -> usize {
        let button = self.copy_width();
        self.width - 4 - if button > 0 { button + 2 } else { 0 }
    }

    fn ink(&self, part: &Part) -> &'static str {
        if self.level == NoColor {
            return match part {
                Part::Metadata => FAINT,
                Part::Confirm => SELECTED,
                Part::Output => NORMAL,
                _ => BOLD,
            };
        }
        match part {
            Part::Title(State::Completed, _) => "\x1b[1;32m",
            Part::Title(State::TimedOut | State::Failed, _) | Part::Confirm => "\x1b[1;31m",
            Part::Title(..) | Part::Heading => BOLD_ACCENT,
            Part::Metadata => match self.level {
                TrueColor => "\x1b[38;2;151;164;183m",
                Ansi256 => "\x1b[38;5;247m",
                _ => FAINT,
            },
            Part::Command(..) => "\x1b[1m",
            Part::Footer => ACCENT,
            Part::Output => "",
        }
    }

    fn row(
        &self,
        row: usize,
        text: &str,
        part: Part,
        base: &str,
        sel: Option<(std::ops::Range<usize>, &str)>,
        heading_feedback: Option<bool>,
    ) -> String {
        let mut line = Line::new(self.backdrop, self.screen.cols);
        if !(self.top..self.top + self.height).contains(&row) {
            self.margin(&mut line, base, self.screen.cols);
            return line.finish();
        }
        self.margin(&mut line, base, self.left);
        line.surface = self.surface;
        line.text.push_str(self.surface);
        // Box drawing strokes sit halfway through a cell. Never paint a
        // contrasting fill on those cells: use either a fill or an outline.
        if row == self.top || row + 1 == self.top + self.height {
            if self.outline {
                let (left, right) = if row == self.top {
                    ('╭', '╮')
                } else {
                    ('╰', '╯')
                };
                line.put(
                    "",
                    &format!("{left}{}{right}", "─".repeat(self.width - 2)),
                    self.width,
                );
            }
        } else {
            if self.outline {
                line.put("", "│", 1);
            }
            // Inset the output by one cell on both sides. The remaining cell
            // of padding keeps its text aligned with the title and footer.
            let output = matches!(part, Part::Heading | Part::Output);
            if output && !self.outline {
                line.at(self.left + 1);
                line.surface = match self.level {
                    TrueColor => "\x1b[0;38;2;213;219;228;48;2;18;21;27m",
                    Ansi256 => "\x1b[0;38;5;252;48;5;233m",
                    _ => unreachable!(),
                };
                line.text.push_str(line.surface);
            }
            line.at(self.left + 2);
            let width = self.width - 4;
            if let Part::Title(_, hovered) = part
                && let Some(col) = self.close_col()
            {
                line.put_selected(
                    self.ink(&part),
                    text,
                    width.saturating_sub(CLOSE.width() + 1),
                    sel,
                );
                line.at(col);
                let button = match (self.level, hovered) {
                    (_, true) => "\x1b[1;7m",
                    (TrueColor, _) => "\x1b[1;48;2;55;63;76m",
                    (Ansi256, _) => "\x1b[1;48;5;238m",
                    _ => BOLD,
                };
                line.put(button, CLOSE, CLOSE.width());
            } else if let Part::Command(hovered, feedback) = part
                && self.copy_width() > 0
            {
                line.put_selected(self.ink(&part), text, self.command_width(), sel);
                line.at(self.left + self.width - 2 - self.copy_width());
                let label = match (self.copy_width(), feedback) {
                    (3, None) => " ⧉ ",
                    (3, Some(true)) => " ✓ ",
                    (3, Some(false)) => " ! ",
                    (_, None) => "  ⧉ Copy  ",
                    (_, Some(true)) => " ✓ Copied ",
                    (_, Some(false)) => " ! Failed ",
                };
                let ink = match (self.level, feedback, hovered) {
                    (NoColor, _, true) | (_, None, true) => "\x1b[1;7m",
                    (NoColor, _, _) => BOLD,
                    (_, Some(true), _) => "\x1b[1;32m",
                    (_, Some(false), _) => "\x1b[1;31m",
                    (_, None, _) => BOLD_ACCENT,
                };
                line.put(ink, label, self.copy_width());
            } else if matches!(part, Part::Heading)
                && let Some(ok) = heading_feedback
            {
                let (badge, badge_ink) = if ok {
                    (
                        "✓ Copied",
                        if self.level == NoColor {
                            BOLD
                        } else {
                            "\x1b[1;32m"
                        },
                    )
                } else {
                    (
                        "× Copy failed",
                        if self.level == NoColor {
                            BOLD
                        } else {
                            "\x1b[1;31m"
                        },
                    )
                };
                if text.width() + 2 + badge.width() <= width {
                    line.put(self.ink(&part), text, width - badge.width() - 2);
                    line.right(badge_ink, badge, 2);
                } else {
                    line.put(self.ink(&part), text, width);
                }
            } else {
                line.put_selected(self.ink(&part), text, width, sel);
            }
            if output && !self.outline {
                line.at(self.left + self.width - 1);
                line.text.push_str(self.surface);
            }
            if self.outline {
                line.at(self.left + self.width - 1);
                line.put("", "│", 1);
            }
        }
        line.at(self.left + self.width);
        line.text.push_str(self.backdrop);
        self.margin(&mut line, base, self.screen.cols);
        line.finish()
    }
}

pub(super) fn detail(
    chat: &Chat,
    pane: &mut Workspace,
    info: &Info,
    style: shimmer::ShimmerStyle,
    backdrop: &[String],
    sel: BackgroundSelectionContext<'_>,
) -> Vec<String> {
    let BackgroundSelectionContext {
        selection,
        feedback: selection_feedback,
        map: selection_map,
        cache: bg_cache,
    } = sel;
    let dialog = Dialog::new(pane.layout, style.level);
    let sel_style = selection::selection_style(style);
    selection_map.clear();
    bg_cache.command_id = Some(info.id.clone());
    bg_cache.header_lines.clear();
    bg_cache.output_top = 0;
    bg_cache.output_lines.clear();
    let detail = pane.background.detail.as_mut().unwrap();
    detail.close = None;
    detail.copy = None;
    if detail.command.is_empty() {
        detail.command.clone_from(&info.command);
    }
    if dialog.width < 6 || dialog.height < 5 {
        return (0..pane.layout.rows)
            .map(|row| {
                let mut line = Line::new(dialog.surface, pane.layout.cols);
                if row == 0 {
                    line.put("", "Resize terminal · Esc back", pane.layout.cols);
                }
                line.finish()
            })
            .collect();
    }
    let start = dialog.top + 1;
    detail.close = dialog
        .close_col()
        .map(|col| (start, col + 1..col + 1 + CLOSE.width()));
    let title_gap = usize::from(dialog.height >= 14);
    if dialog.height >= 6 && dialog.copy_width() > 0 {
        let right = dialog.left + dialog.width - 2 + 1;
        detail.copy = Some((start + 1 + title_gap, right - dialog.copy_width()..right));
    }
    let mut header = Vec::new();
    let code = info
        .exit_code
        .map_or(String::new(), |n| format!(" · exit {n}"));
    header.push(format!(
        "{} · {} · {}{code}",
        safe(&info.id),
        info.status,
        duration(info.elapsed_ms)
    ));
    if title_gap > 0 {
        header.push(String::new());
    }
    if dialog.height >= 6 {
        header.push(format!("$ {}", safe(&info.command)));
    }
    if dialog.height >= 7 {
        let pid = info
            .pid
            .map_or_else(|| "—".to_string(), |pid| pid.to_string());
        let timeout = info
            .timeout_ms
            .map_or_else(|| "none".to_string(), |ms| format!("{ms}ms"));
        header.push(format!(
            "Owner: {}   PID: {pid}   Timeout: {timeout}",
            safe(&info.owner)
        ));
    }
    if dialog.height >= 8 {
        header.push(format!("Cwd: {}", safe(&info.cwd.to_string_lossy())));
    }
    let heading = dialog.height >= 9;
    let gap = usize::from(dialog.height >= 12);
    let visible = dialog.height - header.len() - 3 - usize::from(heading) - 2 * gap;
    let top = (!detail.follow).then_some(detail.top);
    let output = match chat
        .command_registry
        .page(crate::team::ROOT_NAME, &info.id, top, visible)
    {
        Ok(page) => {
            if page.discarded != 0 {
                header[0].push_str(" · Earlier output rotated out");
            }
            detail.page = Page {
                total: page.total,
                visible,
            };
            detail.top = page.top;
            page.lines
        }
        Err(_) => vec!["Could not read command output".to_owned()],
    };
    bg_cache.header_lines = header.clone();
    bg_cache.output_top = detail.top;
    bg_cache.output_lines = output.iter().map(|text| safe(text)).collect();
    let mode = if detail.follow {
        "Following"
    } else {
        "Paused · End follow"
    };
    let stop = if info.status == State::Running {
        " · X stop"
    } else {
        ""
    };
    let footer = if let Some(id) = pane.background.confirming.as_ref() {
        format!("Force stop {id}? [y/N]")
    } else {
        format!("{mode} · Esc back{stop} · C copy · ↑↓ scroll · ←→ pan")
    };
    let body = start + header.len() + gap + usize::from(heading);
    let total = detail.page.total;
    let range = if total == 0 {
        "Output".to_owned()
    } else {
        format!(
            "Output  {}–{} of {total}",
            detail.top + 1,
            (detail.top + visible).min(total)
        )
    };
    let width = dialog.width - 4;
    let end = body + visible;
    let col_start = dialog.left + 3;
    (0..pane.layout.rows)
        .map(|row| {
            let base = backdrop.get(row).map_or("", String::as_str);
            if row == end + gap {
                let part = if pane.background.confirming.is_some() {
                    Part::Confirm
                } else {
                    Part::Footer
                };
                return dialog.row(row, &footer, part, base, None, None);
            }
            if heading && row + 1 == body {
                return dialog.row(row, &range, Part::Heading, base, None, selection_feedback);
            }
            if (start..start + header.len()).contains(&row) {
                let line_idx = row - start;
                let text = &header[line_idx];
                let part = match line_idx {
                    0 => Part::Title(info.status, detail.close_hovered),
                    n if n == 1 + title_gap => {
                        Part::Command(detail.copy_hovered, detail.copy_feedback)
                    }
                    _ => Part::Metadata,
                };
                let row_width = match part {
                    Part::Title(..) if dialog.close_col().is_some() => {
                        width.saturating_sub(CLOSE.width() + 1)
                    }
                    Part::Command(..) if dialog.copy_width() > 0 => dialog.command_width(),
                    _ => width,
                };
                let offset = if row == start {
                    0
                } else {
                    detail.left.min(text.width().saturating_sub(row_width))
                };
                let shown = skip_cells(text, offset);
                let byte_start = text.len() - shown.len();
                let fitted = fit(shown, row_width);
                if !fitted.is_empty() {
                    selection_map.push(selection::RowSpan {
                        region: selection::RegionId::BackgroundHeader,
                        screen_row: row,
                        box_left: col_start,
                        col_start,
                        col_end: col_start + row_width,
                        logical_line: line_idx,
                        byte_start,
                        byte_end: byte_start + fitted.len(),
                        text: fitted.clone(),
                    });
                }
                let sel = selection.and_then(|s| {
                    s.row_slice(
                        selection::RegionId::BackgroundHeader,
                        line_idx,
                        byte_start,
                        byte_start + fitted.len(),
                    )
                    .map(|r| (r, sel_style))
                });
                return dialog.row(row, shown, part, base, sel, None);
            }
            if (body..end).contains(&row) {
                let line_idx = detail.top + row - body;
                let text = bg_cache
                    .output_lines
                    .get(row - body)
                    .map_or("", String::as_str);
                let shown = skip_cells(text, detail.left);
                let byte_start = text.len() - shown.len();
                let fitted = fit(shown, width);
                if !fitted.is_empty() {
                    selection_map.push(selection::RowSpan {
                        region: selection::RegionId::BackgroundOutput,
                        screen_row: row,
                        box_left: col_start,
                        col_start,
                        col_end: col_start + width,
                        logical_line: line_idx,
                        byte_start,
                        byte_end: byte_start + fitted.len(),
                        text: fitted.clone(),
                    });
                }
                let sel = selection.and_then(|s| {
                    s.row_slice(
                        selection::RegionId::BackgroundOutput,
                        line_idx,
                        byte_start,
                        byte_start + fitted.len(),
                    )
                    .map(|r| (r, sel_style))
                });
                return dialog.row(row, shown, Part::Output, base, sel, None);
            }
            dialog.row(row, "", Part::Metadata, base, None, None)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::team::{ROOT_NAME, strip_ansi};
    use crate::view::Renderer;
    use std::path::Path;

    #[test]
    fn backdrop_and_border_stay_on_exact_cells_for_wide_content_and_resize() {
        for level in [NoColor, Ansi16, Ansi256, TrueColor] {
            for (cols, rows) in [(6, 5), (35, 12), (76, 18), (127, 29), (160, 40)] {
                let dialog = Dialog::new(
                    Layout {
                        cols,
                        rows,
                        ..Default::default()
                    },
                    level,
                );
                let text = safe(&format!(
                    "\x1b[2J\x1b]0;title\x07\t{}",
                    "界e\u{301}🦀".repeat(60)
                ));
                for row in 0..rows {
                    let rendered = dialog.row(
                        row,
                        &text,
                        Part::Command(false, None),
                        &"a".repeat(cols),
                        None,
                        None,
                    );
                    let plain = strip_ansi(&rendered);
                    assert_eq!(plain.width(), cols, "{plain:?}");
                    assert!(!rendered.contains("\x1b[2J"));
                    assert!(!rendered.contains("title"));
                    assert!(rendered.starts_with(dialog.backdrop));
                    if (dialog.top..dialog.top + dialog.height).contains(&row) {
                        assert!(rendered.ends_with(&format!(
                            "{}{}{RESET}",
                            dialog.backdrop,
                            "a".repeat(dialog.left)
                        )));
                        if !dialog.outline {
                            assert!(!plain.contains(['│', '╭', '╰']));
                            assert!(rendered.starts_with(&format!(
                                "{}{}{}",
                                dialog.backdrop,
                                "a".repeat(dialog.left),
                                dialog.surface
                            )));
                            continue;
                        }
                        let (left, right) = if row == dialog.top {
                            ('╭', '╮')
                        } else if row == dialog.top + dialog.height - 1 {
                            ('╰', '╯')
                        } else {
                            ('│', '│')
                        };
                        assert_eq!(plain.split_once(left).unwrap().0.width(), dialog.left);
                        assert_eq!(plain.rsplit_once(right).unwrap().1.width(), dialog.left);
                    } else {
                        assert_eq!(plain, "a".repeat(cols));
                    }
                }
            }
        }
    }

    #[test]
    fn backdrop_clips_wide_glyphs_at_both_panel_edges() {
        let dialog = Dialog::new(
            Layout {
                cols: 140,
                rows: 30,
                ..Default::default()
            },
            shimmer::ColorLevel::TrueColor,
        );
        let base = format!("{}界{}界{}", "a".repeat(9), "b".repeat(118), "c".repeat(9));
        let row = dialog.row(dialog.top, "", Part::Metadata, &base, None, None);
        assert_eq!(
            row,
            format!(
                "{}aaaaaaaaa {}{}{} ccccccccc{RESET}",
                dialog.backdrop,
                dialog.surface,
                " ".repeat(120),
                dialog.backdrop
            )
        );
    }

    fn setup() -> (Chat, Renderer) {
        let mut chat = Chat::default();
        chat.workspace = Some(Workspace::new(Path::new(".").into()));
        chat.input(b"draft");
        (chat, Renderer::default())
    }

    #[test]
    fn detail_follows_paged_output_and_intercepts_keyboard_mouse_and_resize() {
        let (mut chat, mut renderer) = setup();
        let job = chat
            .command_registry
            .run(
                ROOT_NAME,
                "i=1; while [ $i -le 70 ]; do echo row-$i; i=$((i+1)); done",
                Path::new("."),
                true,
                Some(5000),
                Default::default(),
            )
            .unwrap();
        chat.command_registry
            .wait(ROOT_NAME, &job.id, Some(5000), &Default::default())
            .unwrap();
        let list = renderer.render(&mut chat, (122, 24));
        assert!(list.contains("Background Commands (0 running)"));
        assert!(list.contains(&format!("{BOLD_ACCENT}Background Commands")));
        chat.input(b"\x18\x1b[13u");
        let frame = renderer.render(&mut chat, (122, 24));
        for text in [
            "Workspace",
            "NEXI",
            "Output  ",
            CLOSE,
            "row-70",
            "Following",
            "PID:",
            "Owner: supervisor",
            "Timeout: 5000ms",
            "Cwd:",
            "completed",
        ] {
            assert!(frame.contains(text), "{text}");
        }
        for seq in [
            b"\x1b[A".as_slice(),
            b"\x1bOA",
            b"\x1b[57352u",
            b"\x1b[<64;12;7M",
        ] {
            chat.input(seq);
            let frame = renderer.render(&mut chat, (122, 24));
            assert!(frame.contains("Paused"));
            chat.input(b"\x1b[F");
            let frame = renderer.render(&mut chat, (122, 24));
            assert!(frame.contains("Following"));
            assert!(frame.contains("row-70"));
        }
        renderer.render(&mut chat, (45, 16));
        // The fixed copy button reduces the width available for the command.
        chat.input(&b"\x1b[C".repeat(5));
        assert!(renderer.render(&mut chat, (45, 16)).contains("done"));
        chat.input(&b"\x1b[D".repeat(5));
        chat.input(b"\x1b[H\x1b[<0;1;1M\x1b[<0;1;1m");
        for size in [(50, 14), (4, 3), (76, 18), (160, 40)] {
            let frame = renderer.render(&mut chat, size);
            assert!(!frame.contains("\x1b[?25h"));
            if size.0 >= 50 {
                assert!(frame.contains("row-1"));
            }
        }
        assert!(chat.scroll.is_empty());
        chat.input(b"\x1b[27u");
        let pane = chat.workspace.as_ref().unwrap();
        assert!(pane.focused && pane.background.detail.is_none());
        assert_eq!(chat.draft, "draft");
    }

    #[test]
    fn activity_gap_mouse_feedback_and_dialog_close_follow_the_rendered_cells() {
        let (mut chat, mut renderer) = setup();
        renderer.set_color_level(TrueColor);
        let size = (150, 24);
        let job = chat
            .command_registry
            .run(
                ROOT_NAME,
                "echo example",
                Path::new("."),
                true,
                None,
                Default::default(),
            )
            .unwrap();
        chat.command_registry
            .wait(ROOT_NAME, &job.id, Some(5000), &Default::default())
            .unwrap();
        let action = || Action {
            edit_ops: None,
            name: "exec".into(),
            target: "true".into(),
            state: ActionState::Succeeded,
            exec: None,
            mcp: None,
            diff: None,
            at_ms: None,
        };
        chat.activities.insert(
            0,
            crate::chat::Activity {
                actions: std::iter::repeat_with(action).take(30).collect(),
                failures: 0,
            },
        );
        let list = renderer.render(&mut chat, size);
        assert!(list.contains("\x1b[0;48;2;43;63;77m"));
        let pane = chat.workspace.as_ref().unwrap();
        let first = pane.background.first_row;
        let (x, y) = (pane.layout.chat_cols + 5, first + 1);
        assert_eq!(5 + pane.activity_page.visible + 2, first);
        chat.input(format!("\x1b[<35;{x};{y}M").as_bytes());
        assert!(
            renderer
                .render(&mut chat, size)
                .contains("\x1b[0;48;2;62;86;99m")
        );
        chat.input(format!("\x1b[<0;{x};{y}M").as_bytes());
        assert!(renderer.render(&mut chat, size).contains("\x1b[0;1;7m"));
        chat.input(format!("\x1b[<0;{x};{y}m").as_bytes());
        let frame = renderer.render(&mut chat, size);
        assert!(frame.contains("Output  1–1 of 1"));
        assert!(!frame.contains(&"─".repeat(size.0 / 2)));
        let dialog = Dialog::new(chat.workspace.as_ref().unwrap().layout, TrueColor);
        let inset = "\x1b[0;38;2;213;219;228;48;2;18;21;27m";
        assert!(frame.contains(&format!("{} {inset} example", dialog.surface)));
        assert!(frame.contains(&format!(
            "{inset} {}{} {}",
            " ".repeat(dialog.width - 4 - "example".len()),
            dialog.surface,
            dialog.backdrop
        )));
        assert!(frame.contains(CLOSE));
        let (row, span) = chat
            .workspace
            .as_ref()
            .unwrap()
            .background
            .detail
            .as_ref()
            .unwrap()
            .close
            .clone()
            .unwrap();
        let (x, y) = (span.start + 1, row + 1);
        chat.input(format!("\x1b[<35;{x};{y}M").as_bytes());
        assert!(renderer.render(&mut chat, size).contains("\x1b[1;7m × "));
        chat.input(format!("\x1b[<0;{x};{y}M\x1b[<0;{x};{y}m").as_bytes());
        assert!(chat.workspace.as_ref().unwrap().background.detail.is_none());
        assert_eq!(chat.draft, "draft");
    }

    #[test]
    fn copy_button_keeps_the_original_command_and_shows_feedback() {
        let (mut chat, mut renderer) = setup();
        let command = format!("echo {}\necho end", "界".repeat(45));
        let job = chat
            .command_registry
            .run(
                ROOT_NAME,
                &command,
                Path::new("."),
                true,
                None,
                Default::default(),
            )
            .unwrap();
        chat.command_registry
            .wait(ROOT_NAME, &job.id, Some(5000), &Default::default())
            .unwrap();
        let size = (122, 24);
        renderer.render(&mut chat, size);
        chat.input(b"\x18\r");
        let frame = renderer.render(&mut chat, size);
        assert!(frame.contains("⧉ Copy"));
        assert!(frame.contains(&format!("{BOLD_ACCENT}  ⧉ Copy")));
        assert!(frame.contains(&format!("{BOLD_ACCENT}Output  ")));
        assert!(frame.contains(&format!("{ACCENT}Following")));
        let bg = &chat.workspace.as_ref().unwrap().background;
        let detail = bg.detail.as_ref().unwrap();
        let (row, span) = detail.copy.clone().unwrap();
        assert_eq!(row, detail.close.as_ref().unwrap().0 + 2);
        let (x, y) = (span.start + 2, row + 1);
        chat.input(format!("\x1b[<35;{x};{y}M\x1b[<0;{x};{y}M\x1b[<0;{x};{y}m").as_bytes());
        let detail = chat
            .workspace
            .as_mut()
            .unwrap()
            .background
            .detail
            .as_mut()
            .unwrap();
        assert!(detail.copy_hovered && std::mem::take(&mut detail.copy_requested));
        assert_eq!(detail.command, command);
        detail.copy_feedback = Some(true);
        assert!(renderer.render(&mut chat, size).contains("✓ Copied"));
        chat.input(b"c");
        let detail = chat
            .workspace
            .as_mut()
            .unwrap()
            .background
            .detail
            .as_mut()
            .unwrap();
        assert!(detail.copy_requested);
        detail.copy_feedback = Some(false);
        assert!(renderer.render(&mut chat, size).contains("! Failed"));
    }

    #[test]
    fn paused_page_holds_its_position_as_live_output_arrives() {
        use std::time::{Duration, Instant};
        let (mut chat, mut renderer) = setup();
        let dir = tempfile::tempdir().unwrap();
        let job = chat.command_registry.run(ROOT_NAME,
            "i=1; while [ $i -le 50 ]; do echo line-$i; i=$((i+1)); if [ $i -eq 26 ]; then while [ ! -e resume ]; do sleep 0.02; done; fi; done",
            dir.path(), true, Some(10000), Default::default()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while chat
            .command_registry
            .page(ROOT_NAME, &job.id, None, 1)
            .unwrap()
            .total
            < 25
        {
            assert!(Instant::now() < deadline, "missing initial output");
            std::thread::sleep(Duration::from_millis(10));
        }
        let size = (122, 24);
        renderer.render(&mut chat, size);
        chat.input(b"\x18\r");
        assert!(renderer.render(&mut chat, size).contains("line-25"));
        chat.input(b"\x1b[5~");
        assert!(renderer.render(&mut chat, size).contains("Paused"));
        std::fs::write(dir.path().join("resume"), "").unwrap();
        chat.command_registry
            .wait(ROOT_NAME, &job.id, Some(5000), &Default::default())
            .unwrap();
        let frame = renderer.render(&mut chat, size);
        assert!(frame.contains("completed"));
        assert!(!frame.contains("line-50"));
        chat.input(b"\x1b[4~");
        assert!(renderer.render(&mut chat, size).contains("line-50"));
    }

    #[test]
    fn running_first_selection_and_stop_confirmation_are_bound_to_command_id() {
        let (mut chat, mut renderer) = setup();
        let run = |command| {
            chat.command_registry
                .run(
                    "supervisor/build",
                    command,
                    Path::new("."),
                    true,
                    Some(30000),
                    Default::default(),
                )
                .unwrap()
        };
        let running = run("sleep 30");
        let finished = run("true");
        chat.command_registry
            .wait(ROOT_NAME, &finished.id, Some(5000), &Default::default())
            .unwrap();
        let list = renderer.render(&mut chat, (150, 24));
        assert!(list.contains("Background Commands (1 running)"));
        assert!(list.find("sleep 30").unwrap() < list.find("true").unwrap());
        chat.input(b"\x18X");
        assert!(
            renderer
                .render(&mut chat, (150, 24))
                .contains("Force stop cmd-1? [y/N]")
        );
        chat.input(b"\r");
        assert!(
            chat.workspace
                .as_ref()
                .unwrap()
                .background
                .stop_requested
                .is_none()
        );
        chat.input(b"\x1b[Bxy");
        assert!(
            chat.workspace
                .as_ref()
                .unwrap()
                .background
                .stop_requested
                .is_none()
        );
        let hit = chat
            .workspace
            .as_ref()
            .unwrap()
            .hits
            .iter()
            .find(|hit| hit.hit == Hit::Background(0))
            .unwrap();
        let (x, y) = (hit.span.start, hit.row + 1);
        chat.input(format!("\x1b[<0;{x};{y}M").as_bytes());
        let mut pane = chat.workspace.take().unwrap();
        let lines = rows(
            &chat,
            &mut pane,
            shimmer::ShimmerStyle {
                level: TrueColor,
                ..Default::default()
            },
            None,
            &[],
            BackgroundSelectionContext {
                selection: None,
                feedback: None,
                map: &mut selection::SelectionMap::default(),
                cache: &mut BackgroundSelectionCache::default(),
            },
        );
        assert!(lines[y - 1].contains("\x1b[0;1;7m"));
        assert!(!lines[y].contains("48;2;43;63;77m"));
        assert!(!strip_ansi(&lines[y]).contains('›'));
        chat.workspace = Some(pane);
        chat.input(format!("\x1b[<0;{x};{y}m").as_bytes());
        chat.input(b"x\x1b[27u");
        assert!(chat.workspace.as_ref().unwrap().background.detail.is_some());
        chat.input(b"xY");
        let id = chat
            .workspace
            .as_mut()
            .unwrap()
            .background
            .stop_requested
            .take()
            .unwrap();
        assert_eq!(id, running.id);
        chat.command_registry.stop(ROOT_NAME, &id).unwrap();
        assert!(renderer.render(&mut chat, (150, 24)).contains("stopped"));
        chat.input(b"\x1b[27u");
        assert_eq!(chat.workspace.as_ref().unwrap().background.selected, 1);
    }

    #[test]
    fn background_detail_selection_bounds_header_and_output_separately() {
        let (mut chat, mut renderer) = setup();
        let job = chat
            .command_registry
            .run(
                ROOT_NAME,
                "printf 'alpha\\nbeta\\ngamma\\n'",
                Path::new("."),
                true,
                Some(5000),
                Default::default(),
            )
            .unwrap();
        chat.command_registry
            .wait(ROOT_NAME, &job.id, Some(5000), &Default::default())
            .unwrap();
        let size = (122, 24);
        renderer.render(&mut chat, size);
        chat.input(b"\x18\r");
        renderer.render(&mut chat, size);
        let dialog = Dialog::new(chat.workspace.as_ref().unwrap().layout, Ansi16);
        let col_start = dialog.left + 3;

        // Drag from header down across the output area -> clamped strictly to header.
        let header_row = dialog.top + 1;
        chat.input(
            format!(
                "\x1b[<0;{col_start};{}M\x1b[<32;60;{}M\x1b[<0;60;{}m",
                header_row + 1,
                size.1 - 1,
                size.1 - 1
            )
            .as_bytes(),
        );
        let header_copy = renderer.selection_input(&mut chat, false).unwrap();
        assert!(header_copy.contains(&job.id), "{header_copy:?}");
        assert!(header_copy.contains("Cwd:"), "{header_copy:?}");
        assert!(
            !header_copy.lines().any(|l| l == "alpha"),
            "{header_copy:?}"
        );
        assert_eq!(header_copy.lines().count(), 4, "{header_copy:?}");

        // Drag inside output and above into header -> clamped strictly to output and pauses follow.
        let out_row = (0..size.1)
            .find(|&row| {
                matches!(
                    renderer.selection_map.hit(col_start, row),
                    Some((selection::RegionId::BackgroundOutput, _))
                )
            })
            .unwrap();
        assert!(
            chat.workspace
                .as_ref()
                .unwrap()
                .background
                .detail
                .as_ref()
                .unwrap()
                .follow
        );
        chat.input(
            format!(
                "\x1b[<0;{};{}M\x1b[<32;40;{}M\x1b[<0;40;{}m",
                col_start + 3,
                out_row + 2,
                header_row + 1,
                header_row + 1
            )
            .as_bytes(),
        );
        let out_copy = renderer.selection_input(&mut chat, false).unwrap();
        assert_eq!(out_copy, "alpha\nbeta");
        assert!(
            !chat
                .workspace
                .as_ref()
                .unwrap()
                .background
                .detail
                .as_ref()
                .unwrap()
                .follow
        );
    }
}
