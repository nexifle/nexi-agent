use super::*;
use crate::commands::{Info, Status as State};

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
    ) -> usize {
        let room = bottom.saturating_sub(top);
        if commands.is_empty() || room == 0 {
            return bottom;
        }
        let visible = (room / 2).max(1).min(commands.len());
        let first = pane.background.selected.saturating_sub(visible - 1);
        let start = bottom - visible;
        pane.background.first_row = start;
        if room > 1 {
            let running = commands
                .iter()
                .filter(|info| info.status == State::Running)
                .count();
            self.text(
                start - 1,
                BOLD,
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
            let style = if pane.background.selected == index {
                SELECTED
            } else {
                NORMAL
            };
            let command = safe(super::super::exec::command_preview(&info.command));
            let space = self.width.saturating_sub(line.used + state.width() + 3);
            let owner = info.owner.rsplit('/').next().unwrap_or_default();
            let owner = fit(&safe(owner), space / 2);
            line.put(style, &format!("{owner}  {command}"), space);
            line.right(color, &state, 2);
            self.put(row, line);
            pane.hits.push(self.hit(row, Hit::Background(index)));
        }
        start.saturating_sub(1)
    }
}

pub(in crate::view) fn has_margins(screen: Layout) -> bool {
    screen.cols >= 76 && screen.rows >= 18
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
}

impl Dialog {
    fn new(screen: Layout, level: shimmer::ColorLevel) -> Self {
        use shimmer::ColorLevel::*;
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

    fn row(&self, row: usize, text: &str, bold: bool, base: &str) -> String {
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
            line.at(self.left + 2);
            line.put(if bold { "\x1b[1m" } else { "" }, text, self.width - 4);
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
    level: shimmer::ColorLevel,
    backdrop: &[String],
) -> Vec<String> {
    let dialog = Dialog::new(pane.layout, level);
    let detail = pane.background.detail.as_mut().unwrap();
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
    if dialog.height >= 10 {
        header.push("─".repeat(dialog.width - 4));
    }
    let visible = dialog.height - header.len() - 3;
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
        format!("{mode} · Esc back{stop} · ↑↓ scroll · ←→ pan")
    };
    let start = dialog.top + 1;
    let body = start + header.len();
    (0..pane.layout.rows)
        .map(|row| {
            let base = backdrop.get(row).map_or("", String::as_str);
            if row == body + visible {
                return dialog.row(row, &footer, true, base);
            }
            if (start..body).contains(&row) {
                // Pan clipped metadata along with the log. Short fields and the
                // rule stay put, so command identity remains visible when possible.
                let text = &header[row - start];
                let offset = detail
                    .left
                    .min(text.width().saturating_sub(dialog.width - 4));
                return dialog.row(row, skip_cells(text, offset), row == start, base);
            }
            if (body..body + visible).contains(&row)
                && let Some(text) = output.get(row - body)
            {
                let text = safe(text);
                return dialog.row(row, skip_cells(&text, detail.left), false, base);
            }
            dialog.row(row, "", false, base)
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
        use shimmer::ColorLevel::*;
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
                    let rendered = dialog.row(row, &text, true, &"a".repeat(cols));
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
        let row = dialog.row(dialog.top, "", false, &base);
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
        chat.input(b"\x18\x1b[13u");
        let frame = renderer.render(&mut chat, (122, 24));
        for text in [
            "Workspace",
            "NEXI",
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
        chat.input(b"\x1b[C\x1b[C\x1b[C");
        assert!(renderer.render(&mut chat, (45, 16)).contains("done"));
        chat.input(b"\x1b[D\x1b[D\x1b[D");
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
        chat.input(format!("\x1b[<0;{};{}M", hit.span.start, hit.row + 1).as_bytes());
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
}
