use super::*;
use crate::{
    chat::agents::{Mode, RosterLayout, resolve_selected},
    team::{AgentView, ROOT_NAME, Status, tree_order},
    wizard::fit,
};

fn status_style(status: Status) -> &'static str {
    match status {
        Status::Running => "\x1b[32m",
        Status::Waiting => ACCENT,
        Status::Idle => "\x1b[36m",
        Status::Stopped => "\x1b[35m",
        Status::Failed => "\x1b[31m",
    }
}

fn is_direct_child(parent_path: &str, sender: &str) -> bool {
    sender
        .strip_prefix(parent_path)
        .and_then(|rest| rest.strip_prefix('/'))
        .is_some_and(|rest| {
            !rest.is_empty() && !rest.contains('/') && !rest.chars().any(char::is_whitespace)
        })
}

struct StyledLine {
    text: String,
    prefix_len: usize,
    prefix_style: &'static str,
    style: &'static str,
}

fn format_log_entry(agent_path: &str, entry: &str) -> (String, usize, &'static str, &'static str) {
    if entry.starts_with("Result · ") {
        return (entry.to_owned(), "Result · ".len(), "\x1b[32m", BASE);
    }
    if let Some((sender, body)) = entry
        .strip_prefix("From ")
        .and_then(|rest| rest.split_once(" · "))
        && is_direct_child(agent_path, sender)
    {
        if let Some(rest) = body.strip_prefix("Result · ") {
            let label = format!("Completed {sender} · ");
            let len = label.len();
            return (format!("{label}{rest}"), len, "\x1b[32m", BASE);
        }
        if let Some(rest) = body.strip_prefix("Failed · ") {
            let label = format!("Failed {sender} · ");
            let len = label.len();
            return (format!("{label}{rest}"), len, "\x1b[31m", BASE);
        }
        if crate::team::is_stopped_body(body) {
            let (first, rest) = body.split_once('\n').unwrap_or((body, ""));
            let label = if first == "Stopped by user" {
                format!("Stopped {sender}")
            } else {
                format!("Stopped {sender} · {first}")
            };
            let detail = rest.trim();
            return if detail.is_empty() {
                (label, 0, BASE, status_style(Status::Stopped))
            } else {
                let len = label.len();
                (
                    format!("{label}\n{detail}"),
                    len,
                    status_style(Status::Stopped),
                    BASE,
                )
            };
        }
    }
    let style = if entry.starts_with("Tool ·") {
        MUTED
    } else if entry.starts_with("Failed ·") || entry.starts_with("Error ·") {
        "\x1b[31m"
    } else if entry.starts_with("From ") || entry.starts_with("To ") {
        ACCENT
    } else {
        BASE
    };
    (entry.to_owned(), 0, BASE, style)
}

fn format_styled_line(line: &StyledLine, limit: usize) -> String {
    if limit == 0 {
        return String::new();
    }
    let cleaned = clean(&line.text).replace('\n', " ");
    let fitted = fit(&cleaned, limit);
    if line.prefix_len == 0 {
        return format!("{}{fitted}{RESET}", line.style);
    }
    let mut end = line.prefix_len.min(line.text.len());
    while !line.text.is_char_boundary(end) {
        end -= 1;
    }
    let prefix_source = clean(&line.text[..end]).replace('\n', " ");
    let prefix_end = fitted
        .strip_prefix(&prefix_source)
        .map_or(fitted.len(), |rest| fitted.len() - rest.len());
    let (head, tail) = fitted.split_at(prefix_end);
    if tail.is_empty() {
        format!("{}{head}{RESET}", line.prefix_style)
    } else {
        format!(
            "{}{head}{RESET}{}{tail}{RESET}",
            line.prefix_style, line.style
        )
    }
}

fn wrap_log_entry(agent_path: &str, entry: &str, width: usize, out: &mut Vec<StyledLine>) {
    let text = clean(entry);
    let (display, prefix_len, prefix_style, style) = format_log_entry(agent_path, &text);
    let mut breaks = vec![];
    wrap_words(&display, width, |i| breaks.push(i));
    breaks.push(display.len());
    for pair in breaks.windows(2) {
        let slice = display[pair[0]..pair[1]].trim_end();
        out.push(StyledLine {
            text: slice.to_owned(),
            prefix_len: prefix_len.saturating_sub(pair[0]).min(slice.len()),
            prefix_style,
            style,
        });
    }
}

fn format_header(
    path: &str,
    parent: &str,
    model: Option<&str>,
    effort: Option<&str>,
    scroll: &str,
    w: usize,
) -> String {
    let path = clean(path).replace('\n', " ");
    let parent = clean(parent).replace('\n', " ");
    let model = model
        .map(|m| clean(m).replace('\n', " "))
        .filter(|m| !m.is_empty());
    let effort = effort
        .map(|e| clean(e).replace('\n', " ").trim().to_owned())
        .filter(|e| !e.is_empty());
    let scroll = if !scroll.is_empty() && w >= scroll.width() + 12 {
        scroll
    } else {
        ""
    };
    let budget = w.saturating_sub(scroll.width());
    let path_w = path.width();
    let parent_w = parent.width();
    let model_w = model.as_deref().map_or(0, UnicodeWidthStr::width);
    let model_sep = usize::from(model.is_some()) * 3;
    if let Some(e) = &effort
        && path_w + 8 + parent_w + model_sep + model_w + 3 + e.width() <= budget
    {
        return match model {
            Some(m) => format!("{path} · From {parent} · {m} · {e}{scroll}"),
            None => format!("{path} · From {parent} · {e}{scroll}"),
        };
    }
    if path_w + 8 + parent_w + model_sep + model_w <= budget {
        return match model {
            Some(m) => format!("{path} · From {parent} · {m}{scroll}"),
            None => format!("{path} · From {parent}{scroll}"),
        };
    }
    if budget < 24 {
        return format!("{}{scroll}", compact(&path, budget));
    }
    let parent_cap = if parent_w <= 10 {
        parent_w
    } else {
        ((budget - 8) / 3).clamp(10, parent_w)
    };
    let rem = budget.saturating_sub(8 + parent_cap);
    let (path_limit, model_limit) = if model.is_some() {
        let after_sep = rem.saturating_sub(3);
        if after_sep >= 14 {
            let want_model = model_w.min((after_sep / 3).max(6));
            let path_lim = path_w.min(after_sep - want_model);
            let model_lim = model_w.min(after_sep - path_lim);
            (path_lim, model_lim)
        } else {
            (rem, 0)
        }
    } else {
        (rem, 0)
    };
    let path_out = compact(&path, path_limit);
    let parent_out = compact(&parent, parent_cap);
    if let Some(m) = model
        && model_limit > 0
    {
        let model_out = compact(&m, model_limit);
        format!("{path_out} · From {parent_out} · {model_out}{scroll}")
    } else {
        format!("{path_out} · From {parent_out}{scroll}")
    }
}

#[derive(Default, PartialEq)]
pub(super) struct PanelFrame {
    chrome: String,
    detail: Vec<String>,
    cursor: String,
}

impl PanelFrame {
    pub(super) fn paint(&self, frame: &mut String, previous: Option<&Self>) {
        if previous == Some(self) {
            frame.clear();
            return;
        }
        // Terminal scroll regions span the sidebar too. Keep it and the footer
        // in place by overwriting only changed, absolutely positioned log rows.
        let previous = previous
            .filter(|old| old.chrome == self.chrome && old.detail.len() == self.detail.len());
        if previous.is_none() {
            frame.push_str("\x1b[0m\x1b[H\x1b[2J");
            frame.push_str(&self.chrome);
        }
        for (i, line) in self.detail.iter().enumerate() {
            if previous.is_some_and(|old| old.detail[i] == *line) {
                continue;
            }
            frame.push_str(line);
            if previous.is_some() {
                // Erase a longer previous line's tail only after writing.
                frame.push_str("\x1b[K");
            }
        }
        frame.push_str(&self.cursor);
    }
}

pub(super) fn draw(chat: &mut Chat, cols: usize, rows: usize) -> PanelFrame {
    let agents = {
        let p = chat.panel.as_mut().unwrap();
        p.sync_team(chat.team.as_ref());
        chat.team
            .as_ref()
            .map(|t| t.snapshot(p.selected))
            .unwrap_or_default()
    };
    draw_snapshot(chat, agents, cols, rows)
}

fn draw_snapshot(
    chat: &mut Chat,
    mut agents: Vec<AgentView>,
    cols: usize,
    rows: usize,
) -> PanelFrame {
    let mut panel = PanelFrame::default();
    let frame = &mut panel.chrome;
    let p = chat.panel.as_mut().unwrap();
    let mut order = tree_order(&agents);
    let resolved = resolve_selected(p.selected, &order);
    if resolved != p.selected {
        p.selected = resolved;
        p.offset = 0;
        if !order.is_empty()
            && let Some(team) = chat.team.as_ref()
        {
            agents = team.snapshot(p.selected);
            order = tree_order(&agents);
            p.selected = resolve_selected(p.selected, &order);
        }
    }
    let count = order.len();
    let active = order
        .iter()
        .filter_map(|&(id, _)| agents.get(id))
        .filter(|a| matches!(a.status, Status::Running | Status::Waiting))
        .count();
    let width = cols - 2;
    let put_raw = |frame: &mut String, row: usize, col: usize, style: &str, text: &str| {
        if row <= rows && col < cols {
            write!(
                frame,
                "\x1b[{row};{col}H{style}{}{RESET}",
                fit(&clean(text).replace('\n', " "), cols - col)
            )
            .unwrap();
        }
    };
    let mut put = |row: usize, col: usize, style: &str, text: &str| {
        put_raw(frame, row, col, style, text);
    };
    put(
        1,
        2,
        "\x1b[1;33m",
        &format!("Agents   {active} active · {count} total"),
    );
    if rows < 7 || cols < 20 {
        p.roster = RosterLayout::default();
        put(2, 2, BASE, "Resize to view agents");
        put(rows, 2, MUTED, "Esc back");
        return panel;
    }
    let wide = cols >= 76;
    let left = if wide { (cols / 3).min(40) } else { width };
    let stride = if wide && rows >= 11 { 2 } else { 1 };
    let list_rows = if wide {
        (rows - 4) / stride
    } else {
        (rows / 4).min(count).min(rows - 6)
    };
    let selected_pos = order
        .iter()
        .position(|&(id, _)| id == p.selected)
        .unwrap_or(0);
    let start = selected_pos
        .saturating_sub(list_rows / 2)
        .min(count.saturating_sub(list_rows));
    p.roster = RosterLayout {
        left,
        stride,
        list_rows,
        start,
    };
    let bottom = rows - 2;
    put(2, 2, MUTED, &"─".repeat(width));
    if count == 0 {
        put(3, 2, "\x1b[1m", "No agents yet");
        if chat.team.is_some() {
            put(4, 2, BASE, "Nexi delegates tasks from chat.");
        } else {
            put(4, 2, BASE, "Set up a model with /provider.");
        }
    }
    let label_width = left.saturating_sub(10);
    let max_depth = (label_width / 6).min(3);
    for (i, &(id, depth)) in order.iter().skip(start).take(list_rows).enumerate() {
        let Some(a) = agents.get(id) else {
            continue;
        };
        let row = 3 + i * stride;
        let selected = id == p.selected;
        let marker = if selected { "›" } else { " " };
        let color = if selected { "\x1b[1;33m" } else { BASE };
        let indent = "  ".repeat(depth.min(max_depth));
        let name = clean(&a.name).replace('\n', " ");
        put(
            row,
            2,
            color,
            &fit(&format!("{indent}{marker} {name}"), label_width),
        );
        let status = format!("{:?}", a.status);
        let status_col = (left + 1).saturating_sub(status.len());
        put(row, status_col, status_style(a.status), &status);
        if stride == 2
            && let Some(line) = a.log.last()
        {
            let preview = clean(line).replace('\n', " ");
            put(
                row + 1,
                4 + indent.len(),
                MUTED,
                &fit(&preview, left.saturating_sub(3 + indent.len())),
            );
        }
    }
    let selected_agent = if !order.is_empty() && p.selected > 0 {
        agents.get(p.selected)
    } else {
        None
    };
    if let Some(a) = selected_agent {
        let (top, x) = if wide {
            for row in 3..=bottom {
                put(row, left + 2, MUTED, "│");
            }
            (3, left + 4)
        } else {
            (3 + list_rows, 2)
        };
        let parent = match a.parent {
            Some(0) | None => ROOT_NAME,
            Some(parent_id) => agents
                .get(parent_id)
                .map_or("unknown", |parent| parent.path.as_str()),
        };
        let w = cols - x;
        let mut lines = vec![];
        for entry in &a.log {
            wrap_log_entry(&a.path, entry, w, &mut lines);
        }
        p.page = bottom.saturating_sub(top).max(1);
        p.offset = p.offset.min(lines.len().saturating_sub(p.page));
        let end = lines.len() - p.offset;
        let scroll = if p.offset > 0 {
            format!(" · {end}/{}", lines.len())
        } else {
            String::new()
        };
        let header = format_header(
            &a.path,
            parent,
            a.model.as_deref(),
            a.effort.as_deref(),
            &scroll,
            w,
        );
        let mut title = String::new();
        put_raw(&mut title, top, x, "\x1b[1m", &header);
        panel.detail.push(title);
        for (i, line) in lines[end.saturating_sub(p.page)..end].iter().enumerate() {
            let row = top + i + 1;
            if row <= rows && x < cols {
                panel.detail.push(format!(
                    "\x1b[{row};{x}H{}",
                    format_styled_line(line, cols - x)
                ));
            }
        }
    }
    let selected_path = selected_agent.map_or("", |a| a.path.as_str());
    if p.mode == Mode::Message {
        let path_max = width.saturating_sub(12).min((width / 2).max(20));
        let label = format!("To {} › ", compact(&clean(selected_path), path_max));
        put(rows - 1, 2, ACCENT, &label);
        let room = width.saturating_sub(label.width());
        let before = compact(
            &p.text[..p.cursor].replace('\n', "↵"),
            room.saturating_sub(1),
        );
        let col = 2 + label.width();
        put(
            rows - 1,
            col,
            BASE,
            &format!("{before}{}", p.text[p.cursor..].replace('\n', "↵")),
        );
        if p.error.is_empty() {
            put(rows, 2, MUTED, "Enter send   Ctrl+J newline   Esc cancel");
        } else {
            put(rows, 2, "\x1b[31m", &p.error);
        }
        write!(
            panel.cursor,
            "\x1b[{};{}H\x1b[?25h",
            rows - 1,
            col + before.width()
        )
        .unwrap();
    } else if p.mode == Mode::Stop {
        let target = compact(&clean(selected_path), width.saturating_sub(6));
        put(rows - 1, 2, ACCENT, &format!("Stop {target}?"));
        put(rows, 2, BASE, "y confirm   Esc cancel");
    } else {
        put(rows - 1, 2, MUTED, &"─".repeat(width));
        let available =
            selected_agent.is_some_and(|a| !matches!(a.status, Status::Stopped | Status::Failed));
        let hints = if count == 0 {
            "Esc back"
        } else if !available {
            "Esc back   ↑↓ select   PgUp/Dn log"
        } else if cols >= 59 {
            "↑↓ select   m message   x stop   PgUp/Dn log   Esc back"
        } else if cols >= 35 {
            "Esc  ↑↓  m msg  x stop  PgUp/Dn"
        } else {
            "Esc ↑↓ m msg x stop"
        };
        put(rows, 2, BASE, hints);
    }
    panel
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn header_preserves_parent_and_path_tail_across_widths() {
        let wide_effort = format_header(
            "supervisor/reviewer",
            ROOT_NAME,
            Some("openai/gpt-4.1-mini"),
            Some("high"),
            "",
            66,
        );
        assert_eq!(
            wide_effort,
            "supervisor/reviewer · From supervisor · openai/gpt-4.1-mini · high"
        );
        assert_eq!(wide_effort.width(), 66);

        let drop_effort_first = format_header(
            "supervisor/reviewer",
            ROOT_NAME,
            Some("openai/gpt-4.1-mini"),
            Some("high"),
            "",
            65,
        );
        assert_eq!(
            drop_effort_first,
            "supervisor/reviewer · From supervisor · openai/gpt-4.1-mini"
        );

        let wide = format_header(
            "supervisor/reviewer",
            ROOT_NAME,
            Some("openai/gpt-4.1-mini"),
            None,
            "",
            63,
        );
        assert_eq!(
            wide,
            "supervisor/reviewer · From supervisor · openai/gpt-4.1-mini"
        );

        let standard = format_header(
            "supervisor/reviewer",
            ROOT_NAME,
            Some("openai/gpt-4.1-mini"),
            Some("medium"),
            "",
            50,
        );
        assert_eq!(
            standard,
            "supervisor/reviewer · From supervisor · …-4.1-mini"
        );
        assert!(standard.width() <= 50);

        let narrow = format_header("supervisor/reviewer", ROOT_NAME, None, Some("high"), "", 38);
        assert_eq!(narrow, "supervisor/reviewer · From supervisor");

        let no_model_effort = format_header("supervisor/a", ROOT_NAME, None, Some("low"), "", 40);
        assert_eq!(no_model_effort, "supervisor/a · From supervisor · low");

        let long_narrow = format_header(
            "supervisor/very_long_subagent_name",
            ROOT_NAME,
            None,
            None,
            "",
            38,
        );
        assert!(long_narrow.width() <= 38);
        assert!(long_narrow.starts_with('…'));
        assert!(long_narrow.ends_with(" · From supervisor"));

        let scrolled = format_header("supervisor/a", ROOT_NAME, None, None, " · 2/10", 38);
        assert_eq!(scrolled, "supervisor/a · From supervisor · 2/10");

        let tiny = format_header(
            "supervisor/reviewer",
            ROOT_NAME,
            Some("openai/gpt-4.1"),
            Some("high"),
            "",
            18,
        );
        assert!(tiny.width() <= 18);
        assert!(tiny.ends_with("reviewer"));

        let sanitized = format_header(
            "supervisor/a\x1b[2Jb",
            ROOT_NAME,
            Some("p/m\x07"),
            Some("hi\x1b[31m\ngh\x07"),
            "",
            60,
        );
        assert!(!sanitized.contains('\x1b'));
        assert!(!sanitized.contains('\x07'));
        assert!(!sanitized.contains('\n'));
        assert!(sanitized.ends_with(" · hi[31m gh"), "{sanitized:?}");

        let blank_effort = format_header(
            "supervisor/a",
            ROOT_NAME,
            Some("p/m"),
            Some(" \x07\t\n "),
            "",
            60,
        );
        assert_eq!(blank_effort, "supervisor/a · From supervisor · p/m");

        // Wide Unicode effort (display width 2) and exact boundary drop with non-empty scroll.
        let wide_cjk_fit =
            format_header("supervisor/a", ROOT_NAME, Some("p/m"), Some("高"), "", 41);
        assert_eq!(wide_cjk_fit, "supervisor/a · From supervisor · p/m · 高");
        assert_eq!(wide_cjk_fit.width(), 41);
        let wide_cjk_drop =
            format_header("supervisor/a", ROOT_NAME, Some("p/m"), Some("高"), "", 40);
        assert_eq!(wide_cjk_drop, "supervisor/a · From supervisor · p/m");

        let scrolled_fit = format_header(
            "supervisor/a",
            ROOT_NAME,
            Some("p/m"),
            Some("high"),
            " · 2/10",
            50,
        );
        assert_eq!(
            scrolled_fit,
            "supervisor/a · From supervisor · p/m · high · 2/10"
        );
        assert_eq!(scrolled_fit.width(), 50);
        let scrolled_drop = format_header(
            "supervisor/a",
            ROOT_NAME,
            Some("p/m"),
            Some("high"),
            " · 2/10",
            49,
        );
        assert_eq!(scrolled_drop, "supervisor/a · From supervisor · p/m · 2/10");

        assert_eq!(
            format_header("supervisor/a", ROOT_NAME, None, None, "", 0),
            ""
        );
    }

    #[test]
    fn detail_log_formats_completion_without_changing_sidebar_or_header() {
        use crate::{
            config::Provider,
            llm::{Llm, tools::Tools},
            storage::SessionDir,
            team::Team,
        };
        use serde_json::json;

        // Direct-child check rejects peers, grandchildren, empty segments, and whitespace.
        assert!(is_direct_child("supervisor/rani", "supervisor/rani/sub"));
        assert!(!is_direct_child("supervisor/rani", "supervisor/peer"));
        assert!(!is_direct_child("supervisor/rani", "supervisor/rani2"));
        assert!(!is_direct_child("supervisor/rani", "supervisor/rani/"));
        assert!(!is_direct_child(
            "supervisor/rani",
            "supervisor/rani/sub/grand"
        ));
        assert!(!is_direct_child("supervisor/rani", "supervisor/rani/sub\n"));
        assert!(!is_direct_child("supervisor/rani", "supervisor/rani/sub "));
        assert!(!is_direct_child("supervisor/rani", "supervisor/rani/\tsub"));

        // Full /agents panel draw via attached agents.json fixture.
        let temp = tempfile::tempdir().unwrap();
        let dir = SessionDir::pending(temp.path(), chrono::Local::now().date_naive());
        std::fs::write(
            dir.writable_path().unwrap().join("agents.json"),
            json!([
                {"name": "supervisor", "parent": null, "status": "Running", "log": [], "inbox": [], "draft": ""},
                {
                    "name": "rani",
                    "parent": 0,
                    "status": "Idle",
                    "log": [
                        "Task · work",
                        "From supervisor/rani/sub · Result · sub ok",
                        "From supervisor/rani/err · Failed · boom",
                        "From supervisor/rani/halt · Stopped by user",
                        "From supervisor/peer · Result · peer ok",
                        "From supervisor/rani/sub/grand · Result · grand ok",
                        "Result · line one\nline two"
                    ],
                    "inbox": [],
                    "draft": ""
                },
                {
                    "name": "bima",
                    "parent": 0,
                    "status": "Idle",
                    "log": [format!("Result · {}", "x".repeat(120))],
                    "inbox": [],
                    "draft": ""
                },
                {
                    "name": "interrupted",
                    "parent": 0,
                    "status": "Running",
                    "log": ["Result · old"],
                    "inbox": [],
                    "draft": ""
                }
            ])
            .to_string(),
        )
        .unwrap();
        let provider: Provider = serde_json::from_value(json!({
            "api": "responses",
            "base_url": "http://127.0.0.1:1/v1",
            "models": ["test"]
        }))
        .unwrap();
        let team = Team::new(Llm::new(&provider, "test").unwrap(), temp.path().into());
        team.attach(&dir, &mut Tools::new(temp.path()).unwrap())
            .unwrap();

        let mut chat = Chat::default();
        chat.team = Some(team.clone());
        chat.input(b"/agents\r");
        let mut renderer = Renderer::default();
        let frame = renderer.render(&mut chat, (100, 20)).to_owned();
        let roster = chat.panel.as_ref().unwrap().roster;
        assert_eq!(roster.left, 33);
        assert_eq!(roster.stride, 2);

        // Top bar, right-aligned sidebar status column (Idle at col 30), and raw stride == 2 previews.
        let plain = crate::team::strip_ansi(&frame);
        assert!(plain.contains("Agents   0 active · 3 total"), "{plain}");
        let idle = status_style(Status::Idle);
        assert!(
            frame.contains(&format!("\x1b[3;30H{idle}Idle\x1b[0m")),
            "{frame:?}"
        );
        assert!(
            frame.contains(&format!("\x1b[5;30H{idle}Idle\x1b[0m")),
            "{frame:?}"
        );
        assert!(
            frame.contains(&format!("\x1b[7;30H{idle}Idle\x1b[0m")),
            "{frame:?}"
        );
        assert!(
            frame.contains(&format!(
                "\x1b[4;4H{MUTED}Result · line one line two\x1b[0m"
            )),
            "{frame:?}"
        );
        assert!(
            frame.contains(&format!("\x1b[6;4H{MUTED}Result · x")),
            "{frame:?}"
        );
        assert!(
            frame.contains(&format!("\x1b[8;4H{MUTED}Interrupted\x1b[0m")),
            "{frame:?}"
        );
        assert!(!plain.contains("Done"), "{plain}");

        // Detail header omits any " · Completed" suffix.
        assert!(
            frame.contains("\x1b[3;37H\x1b[1msupervisor/rani · From supervisor\x1b[0m"),
            "{frame:?}"
        );

        // Detail log styling: direct-child entries formatted, peer/grandchild untouched,
        // own Result keeps text with plain green prefix and BASE continuation.
        assert!(
            frame.contains(&format!(
                "\x1b[32mCompleted supervisor/rani/sub · {RESET}{BASE}sub ok{RESET}"
            )),
            "{frame:?}"
        );
        assert!(
            frame.contains(&format!(
                "\x1b[31mFailed supervisor/rani/err · {RESET}{BASE}boom{RESET}"
            )),
            "{frame:?}"
        );
        assert!(
            frame.contains(&format!(
                "{}Stopped supervisor/rani/halt{RESET}",
                status_style(Status::Stopped)
            )),
            "{frame:?}"
        );
        assert!(
            frame.contains(&format!(
                "{ACCENT}From supervisor/peer · Result · peer ok{RESET}"
            )),
            "{frame:?}"
        );
        assert!(
            frame.contains(&format!(
                "{ACCENT}From supervisor/rani/sub/grand · Result · grand ok{RESET}"
            )),
            "{frame:?}"
        );
        assert!(
            frame.contains(&format!("\x1b[32mResult · {RESET}{BASE}line one{RESET}")),
            "{frame:?}"
        );
        assert!(!frame.contains("\x1b[1;32m"), "{frame:?}");
        assert!(
            frame.contains(&format!("\x1b[11;37H{BASE}line two{RESET}")),
            "{frame:?}"
        );

        // A short viewport forces the detail log to scroll. At the bottom,
        // repeated wheel and Page Down inputs must not even clear the screen.
        let size = (100, 10);
        let bottom = renderer.render(&mut chat, size).to_owned();
        assert!(bottom.contains("line two"));
        for _ in 0..16 {
            for (up, input) in [(true, b"\x1b[<64;80;5M"), (false, b"\x1b[<65;80;5M")] {
                chat.input(input);
                let update = renderer.render(&mut chat, size);
                assert!(!update.contains("\x1b[2J"), "scroll cleared the screen");
                assert!(!update.contains("PgUp/Dn") && !update.contains("› rani"));
                assert!(update.contains("\x1b[3;37H"));
                assert!(update.contains("\x1b[K"));
                if up {
                    assert!(chat.panel.as_ref().unwrap().offset > 0);
                } else {
                    assert!(update.contains("line two"));
                    assert_eq!(chat.panel.as_ref().unwrap().offset, 0);
                }
            }
        }
        for _ in 0..16 {
            for input in [b"\x1b[<65;80;5M".as_slice(), b"\x1b[6~"] {
                chat.input(input);
                assert!(renderer.render(&mut chat, size).is_empty());
            }
        }

        // A resize invalidates the wide layout. Keyboard paging then updates
        // only the log below the roster in the narrow layout.
        let narrow = (40, 15);
        assert!(renderer.render(&mut chat, narrow).contains("\x1b[2J"));
        for input in [b"\x1b[5~", b"\x1b[6~"] {
            chat.input(input);
            let update = renderer.render(&mut chat, narrow);
            assert!(update.contains("\x1b[6;2H"));
            assert!(!update.contains("\x1b[2J") && !update.contains("› rani"));
        }
        team.close();

        // Wrapped styled prefix retains prefix color across wrapped rows when w < prefix.width().
        let wrap_entry = |parent: &str, raw: &str, w: usize| -> Vec<String> {
            let mut lines = vec![];
            wrap_log_entry(parent, raw, w, &mut lines);
            lines
                .iter()
                .map(|styled| format_styled_line(styled, w))
                .collect()
        };
        let wrapped_ok = wrap_entry(
            "supervisor/rani",
            "From supervisor/rani/very_long_child · Result · done\nmore",
            20,
        );
        assert_eq!(
            wrapped_ok,
            vec![
                format!("\x1b[32mCompleted{RESET}"),
                format!("\x1b[32msupervisor/rani/very{RESET}"),
                format!("\x1b[32m_long_child · {RESET}{BASE}done{RESET}"),
                format!("{BASE}more{RESET}"),
            ]
        );
        for line in &wrapped_ok {
            assert!(crate::team::strip_ansi(line).width() <= 20, "{line:?}");
        }

        let wrapped_fail = wrap_entry(
            "supervisor/rani",
            "From supervisor/rani/very_long_child · Failed · err",
            20,
        );
        assert!(wrapped_fail[0].starts_with("\x1b[31m"), "{wrapped_fail:?}");
        assert!(wrapped_fail[1].starts_with("\x1b[31m"), "{wrapped_fail:?}");
        assert!(
            wrapped_fail
                .last()
                .unwrap()
                .contains(&format!("· {RESET}{BASE}err{RESET}")),
            "{wrapped_fail:?}"
        );

        // Narrow-width UTF-8 / CJK / combining grapheme prefix truncation.
        for raw in [
            "Result · 你好世界",
            "From supervisor/花子 · Result · こんにちは",
            "Result · e\u{0301}x",
        ] {
            let cleaned = clean(raw);
            let (display, prefix_len, prefix_style, style) =
                format_log_entry("supervisor", &cleaned);
            let styled = StyledLine {
                text: display,
                prefix_len,
                prefix_style,
                style,
            };
            for limit in 0..=40 {
                let out = format_styled_line(&styled, limit);
                assert!(!out.contains('\n'), "limit={limit} out={out:?}");
                let visible = crate::team::strip_ansi(&out);
                assert!(
                    visible.width() <= limit,
                    "raw={raw:?} limit={limit} width={} visible={visible:?}",
                    visible.width()
                );
            }
        }
    }

    #[test]
    fn sidebar_status_styles_are_distinct_and_right_aligned() {
        use std::collections::HashSet;

        let statuses = [
            (Status::Running, "Running", "\x1b[32m"),
            (Status::Waiting, "Waiting", ACCENT),
            (Status::Idle, "Idle", "\x1b[36m"),
            (Status::Stopped, "Stopped", "\x1b[35m"),
            (Status::Failed, "Failed", "\x1b[31m"),
        ];
        let mut unique = HashSet::new();
        for (status, _, expected) in statuses {
            let style = status_style(status);
            assert_eq!(style, expected);
            assert_ne!(style, MUTED);
            assert!(unique.insert(style), "duplicate style for {status:?}");
        }
        assert_eq!(unique.len(), 5);
        assert_eq!(
            format_log_entry("supervisor", "From supervisor/halt · Stopped by user"),
            (
                "Stopped supervisor/halt".to_owned(),
                0,
                BASE,
                status_style(Status::Stopped)
            )
        );
        let detail_entry =
            "From supervisor/halt · Stopped by user\n\nFor full details, see: /p/a.json";
        assert_eq!(
            format_log_entry("supervisor", detail_entry),
            (
                "Stopped supervisor/halt\nFor full details, see: /p/a.json".to_owned(),
                "Stopped supervisor/halt".len(),
                status_style(Status::Stopped),
                BASE
            )
        );
        let mut wrapped = Vec::new();
        wrap_log_entry("supervisor", detail_entry, 80, &mut wrapped);
        assert_eq!(wrapped.len(), 2);
        assert_eq!(
            format_styled_line(&wrapped[0], 80),
            format!(
                "{}Stopped supervisor/halt{RESET}",
                status_style(Status::Stopped)
            )
        );
        assert_eq!(
            format_styled_line(&wrapped[1], 80),
            format!("{BASE}For full details, see: /p/a.json{RESET}")
        );
        assert_eq!(
            format_log_entry(
                "supervisor/lead",
                "From supervisor/lead/w · Stopped by supervisor/lead"
            ),
            (
                "Stopped supervisor/lead/w · Stopped by supervisor/lead".to_owned(),
                0,
                BASE,
                status_style(Status::Stopped)
            )
        );
        for spoof in [
            "From supervisor/halt · Stopped by user extra",
            "From supervisor/halt · Stopped by user\nspoof",
        ] {
            assert_eq!(
                format_log_entry("supervisor", spoof),
                (spoof.to_owned(), 0, BASE, ACCENT)
            );
        }

        let preview = "p".repeat(80);
        let make_agent =
            |name: &str, path: &str, parent: Option<usize>, status: Status| AgentView {
                name: name.to_owned(),
                path: path.to_owned(),
                parent,
                status,
                model: None,
                effort: None,
                log: vec![preview.clone()],
            };
        let agents = vec![
            make_agent(ROOT_NAME, ROOT_NAME, None, Status::Running),
            make_agent(
                "alpha_very_long_agent_name",
                "supervisor/alpha_very_long_agent_name",
                Some(0),
                Status::Running,
            ),
            make_agent(
                "bravo_nested_long_child",
                "supervisor/alpha_very_long_agent_name/bravo_nested_long_child",
                Some(1),
                Status::Waiting,
            ),
            make_agent(
                "charlie_very_long_agent",
                "supervisor/charlie_very_long_agent",
                Some(0),
                Status::Idle,
            ),
            make_agent(
                "delta_very_long_agent",
                "supervisor/delta_very_long_agent",
                Some(0),
                Status::Stopped,
            ),
            make_agent(
                "echo_very_long_agent_name",
                "supervisor/echo_very_long_agent_name",
                Some(0),
                Status::Failed,
            ),
        ];
        let order = tree_order(&agents);

        for (cols, rows, left, stride) in [
            (120, 30, 40, 2),
            (76, 20, 25, 2),
            (40, 20, 38, 1),
            (20, 10, 18, 1),
        ] {
            let mut chat = Chat::default();
            chat.input(b"/agents\r");
            let mut seen = [false; 5];
            let label_width = left - 10;
            let max_depth = (label_width / 6).min(3);
            let selections: &[usize] = if cols == 20 { &[1, 3, 5] } else { &[1] };
            for &selected in selections {
                chat.panel.as_mut().unwrap().selected = selected;
                let frame = draw_snapshot(&mut chat, agents.clone(), cols, rows).chrome;
                let roster = chat.panel.as_ref().unwrap().roster;
                assert_eq!(roster.left, left, "{cols}x{rows}");
                assert_eq!(roster.stride, stride, "{cols}x{rows}");
                for (vis_idx, &(id, depth)) in order
                    .iter()
                    .skip(roster.start)
                    .take(roster.list_rows)
                    .enumerate()
                {
                    let (status, label, style) = statuses[id - 1];
                    let row = 3 + vis_idx * stride;
                    let status_col = left + 1 - label.len();
                    assert_eq!(status_col + label.len() - 1, left);
                    assert!(
                        frame.contains(&format!("\x1b[{row};{status_col}H{style}{label}{RESET}")),
                        "{cols}x{rows} {status:?}: {frame:?}"
                    );
                    let row_color = if id == selected { "\x1b[1;33m" } else { BASE };
                    let label_prefix = format!("\x1b[{row};2H{row_color}");
                    let rendered_label = frame
                        .split_once(&label_prefix)
                        .and_then(|(_, rest)| rest.split_once(RESET))
                        .map(|(text, _)| text)
                        .unwrap_or_else(|| {
                            panic!("missing label at {cols}x{rows} row {row}: {frame:?}")
                        });
                    assert!(rendered_label.width() <= label_width);
                    assert!(
                        2 + rendered_label.width() + 2 <= status_col,
                        "{cols}x{rows} {status:?}: label collides with status"
                    );
                    if stride == 2 {
                        let preview_col = 4 + depth.min(max_depth) * 2;
                        let preview_prefix = format!("\x1b[{};{preview_col}H{MUTED}", row + 1);
                        let rendered_preview = frame
                            .split_once(&preview_prefix)
                            .and_then(|(_, rest)| rest.split_once(RESET))
                            .map(|(text, _)| text)
                            .unwrap_or_else(|| {
                                panic!("missing preview at {cols}x{rows} row {}", row + 1)
                            });
                        assert_eq!(
                            preview_col + rendered_preview.width() - 1,
                            left,
                            "{cols}x{rows} {status:?}: preview not flush with status"
                        );
                    }
                    if cols >= 76 {
                        assert!(
                            frame.contains(&format!("\x1b[{row};{}H{MUTED}│{RESET}", left + 2)),
                            "{cols}x{rows} row {row}: missing separator"
                        );
                        assert!(status_col + label.len() < left + 2);
                    }
                    seen[id - 1] = true;
                }
            }
            assert!(
                seen.iter().all(|&ok| ok),
                "{cols}x{rows} missed status: {seen:?}"
            );
        }
    }
}
