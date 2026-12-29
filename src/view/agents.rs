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

#[path = "agents/transcript.rs"]
mod transcript;
pub(super) use transcript::Transcript;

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
    pub(super) animated: bool,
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
            if i == 0 && previous.is_some() {
                // Body rows clear before painting to preserve the user message tint.
                frame.push_str("\x1b[K");
            }
        }
        frame.push_str(&self.cursor);
    }
}

pub(super) struct AgentSelectionContext<'a> {
    pub selection: Option<&'a selection::Selection>,
    pub feedback: Option<bool>,
    pub map: &'a mut selection::SelectionMap,
    pub header_text: &'a mut String,
    pub input_text: &'a mut String,
}

pub(super) fn draw(
    chat: &mut Chat,
    cols: usize,
    rows: usize,
    transcript: &mut Transcript,
    shimmer: shimmer::ShimmerFrame,
    sel: AgentSelectionContext<'_>,
) -> PanelFrame {
    let agents = {
        let p = chat.panel.as_mut().unwrap();
        p.sync_team(chat.team.as_ref());
        chat.team
            .as_ref()
            .map(|t| t.snapshot(p.selected))
            .unwrap_or_default()
    };
    draw_snapshot_selected(chat, agents, cols, rows, transcript, shimmer, sel)
}

#[cfg(test)]
fn draw_snapshot(
    chat: &mut Chat,
    agents: Vec<AgentView>,
    cols: usize,
    rows: usize,
    transcript: &mut Transcript,
    shimmer: shimmer::ShimmerFrame,
) -> PanelFrame {
    let mut map = selection::SelectionMap::default();
    let mut header = String::new();
    let mut input = String::new();
    draw_snapshot_selected(
        chat,
        agents,
        cols,
        rows,
        transcript,
        shimmer,
        AgentSelectionContext {
            selection: None,
            feedback: None,
            map: &mut map,
            header_text: &mut header,
            input_text: &mut input,
        },
    )
}

fn draw_snapshot_selected(
    chat: &mut Chat,
    mut agents: Vec<AgentView>,
    cols: usize,
    rows: usize,
    transcript: &mut Transcript,
    shimmer: shimmer::ShimmerFrame,
    sel: AgentSelectionContext<'_>,
) -> PanelFrame {
    let AgentSelectionContext {
        selection,
        feedback: selection_feedback,
        map: selection_map,
        header_text: agent_header_text,
        input_text: agent_input_text,
    } = sel;
    let mut panel = PanelFrame::default();
    agent_header_text.clear();
    agent_input_text.clear();
    let sel_style = selection::selection_style(shimmer.style);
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
    let top_title = format!("Agents   {active} active · {count} total");
    put(1, 2, "\x1b[1;33m", &top_title);
    if let Some(ok) = selection_feedback {
        let (badge, color) = if ok {
            ("✓ Copied", "\x1b[32m")
        } else {
            ("× Copy failed", "\x1b[31m")
        };
        let badge_col = cols.saturating_sub(badge.width());
        if badge_col > 2 + top_title.width() + 2 {
            put(1, badge_col, color, badge);
        }
    }
    if rows < 7 || cols < 20 {
        p.roster = RosterLayout::default();
        p.roster_drag = None;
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
    let bottom = rows - 2;
    let selected_pos = order
        .iter()
        .position(|&(id, _)| id == p.selected)
        .unwrap_or(0);
    let max_start = count.saturating_sub(list_rows);
    if p.roster_selected_seen.is_none() {
        p.roster_start = selected_pos.saturating_sub(list_rows / 2).min(max_start);
        p.roster_manual = false;
    } else {
        p.roster_start = p.roster_start.min(max_start);
        if !p.roster_manual || p.roster_selected_seen != Some(p.selected) {
            if list_rows > 0 {
                if selected_pos < p.roster_start {
                    p.roster_start = selected_pos;
                } else if selected_pos >= p.roster_start + list_rows {
                    p.roster_start = selected_pos + 1 - list_rows;
                }
            }
            p.roster_start = p.roster_start.min(max_start);
        }
    }
    p.roster_selected_seen = Some(p.selected);
    let start = p.roster_start;
    let bottom_row = if wide { bottom } else { 2 + list_rows };
    let track_rows = if wide {
        bottom.saturating_sub(2)
    } else {
        list_rows
    };
    let overflows = count > list_rows && list_rows > 0 && track_rows > 0;
    let scrollbar_col = if overflows {
        if wide { left + 2 } else { cols }
    } else {
        0
    };
    let (thumb_start, thumb_len) = if overflows {
        let size = (track_rows * list_rows / count).max(1).min(track_rows);
        let travel = track_rows - size;
        let top = if travel == 0 {
            0
        } else {
            (travel * start + max_start / 2) / max_start
        };
        (top, size)
    } else {
        (0, 0)
    };
    p.roster = RosterLayout {
        left,
        stride,
        list_rows,
        start,
        count,
        bottom_row,
        scrollbar_col,
        track_rows,
        thumb_start,
        thumb_len,
    };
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
                let track_idx = row - 3;
                if overflows && track_idx >= thumb_start && track_idx < thumb_start + thumb_len {
                    put(row, left + 2, ACCENT, "┃");
                } else {
                    put(row, left + 2, MUTED, "│");
                }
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
        let body_top = if bottom > top + 1 {
            put(top + 1, x, MUTED, &"─".repeat(w));
            top + 1
        } else {
            top
        };
        p.flush_transcript_scroll();
        p.page = bottom.saturating_sub(body_top).max(1);
        let actions = chat
            .team
            .as_ref()
            .map(|team| team.agent_actions(p.selected))
            .unwrap_or_default();
        transcript.update(a, actions, p, (x, body_top, w));
        transcript.chat.root.clone_from(&chat.root);
        transcript.renderer.viewport.hovered_action_index = transcript.hovered_action(chat.pointer);
        let total = transcript.renderer.viewport.total;
        let end = total - p.offset;
        let scroll = if p.offset > 0 {
            format!(" · {end}/{total}")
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
        let header_shown = fit(&clean(&header).replace('\n', " "), cols - x);
        *agent_header_text = header_shown.clone();
        if !header_shown.is_empty() {
            selection_map.push(selection::RowSpan {
                region: selection::RegionId::AgentHeader,
                screen_row: top - 1,
                box_left: x,
                col_start: x,
                col_end: x + w,
                logical_line: 0,
                byte_start: 0,
                byte_end: header_shown.len(),
                text: header_shown.clone(),
            });
        }
        let header_sel = selection
            .and_then(|s| s.row_slice(selection::RegionId::AgentHeader, 0, 0, header_shown.len()));
        let mut title = String::new();
        if top <= rows && x < cols {
            write!(title, "\x1b[{top};{x}H").unwrap();
            selection::draw_selected_plain(
                &mut title,
                &header_shown,
                "\x1b[1m",
                RESET,
                header_sel,
                sel_style,
            );
            title.push_str(RESET);
        }
        panel.detail.push(title);
        panel.animated = transcript.draw(&mut panel.detail, shimmer, selection, selection_map);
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
        let raw_input = format!("{before}{}", p.text[p.cursor..].replace('\n', "↵"));
        let shown_input = fit(&clean(&raw_input).replace('\n', " "), cols - col);
        *agent_input_text = shown_input.clone();
        if !shown_input.is_empty() {
            selection_map.push(selection::RowSpan {
                region: selection::RegionId::AgentInput,
                screen_row: rows - 2,
                box_left: col,
                col_start: col,
                col_end: cols,
                logical_line: 0,
                byte_start: 0,
                byte_end: shown_input.len(),
                text: shown_input.clone(),
            });
        }
        let input_sel = selection
            .and_then(|s| s.row_slice(selection::RegionId::AgentInput, 0, 0, shown_input.len()));
        if rows - 1 <= rows && col < cols {
            write!(frame, "\x1b[{};{col}H", rows - 1).unwrap();
            selection::draw_selected_plain(frame, &shown_input, BASE, RESET, input_sel, sel_style);
            frame.push_str(RESET);
        }
        if p.error.is_empty() {
            put_raw(
                frame,
                rows,
                2,
                MUTED,
                "Enter send   Ctrl+J newline   Esc cancel",
            );
        } else {
            put_raw(frame, rows, 2, "\x1b[31m", &p.error);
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
    if overflows && !wide {
        for track_idx in 0..track_rows {
            let glyph = if track_idx >= thumb_start && track_idx < thumb_start + thumb_len {
                "\x1b[33m┃\x1b[0m"
            } else {
                "\x1b[2m│\x1b[0m"
            };
            write!(frame, "\x1b[{};{cols}H{glyph}", 3 + track_idx).unwrap();
        }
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
        let frame = renderer.render(&mut chat, (100, 30)).to_owned();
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

        // Metadata has a separate row; payloads use the normal chat renderer.
        for label in [
            "\x1b[32m✓ Completed supervisor/rani/sub",
            "\x1b[31m! Failed supervisor/rani/err",
            "\x1b[35m× Stopped supervisor/rani/halt",
            "\x1b[32m✓ Result",
        ] {
            assert!(frame.contains(label), "{frame:?}");
        }
        for text in [
            "● sub ok",
            "! boom",
            "← From supervisor/peer",
            "› Result · peer ok",
            "← From supervisor/rani/sub/grand",
            "› Result · grand ok",
            "● line one",
            "line two",
        ] {
            assert!(plain.contains(text), "{text}: {plain}");
        }
        assert!(!frame.contains("\x1b[1;32m"));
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

        // Narrow panes must preserve full labels, Unicode and continuation colors.
        let mut chat = Chat::default();
        chat.input(b"/agents\r");
        let mut transcript = Transcript::default();
        for (kind, color) in [("Result", "\x1b[32m"), ("Failed", "\x1b[31m")] {
            let mut agents = team.snapshot(1);
            agents[1].log = vec![format!(
                "From supervisor/rani/very_long_child · {kind} · 你好世界 e\u{301}\nmore"
            )];
            for width in 20..=40 {
                let panel = draw_snapshot(
                    &mut chat,
                    agents.clone(),
                    width,
                    40,
                    &mut transcript,
                    Default::default(),
                );
                assert!(panel.detail[1].contains(color) && panel.detail[2].contains(color));
                for line in &panel.detail {
                    let visible = crate::team::strip_ansi(line);
                    assert!(
                        !visible.contains('\n') && visible.width() <= width - 2,
                        "{line:?}"
                    );
                }
                let body = crate::team::strip_ansi(&panel.detail.join(""));
                assert!(
                    body.contains("你好世界") && body.contains("e\u{301}") && body.contains("more"),
                    "{body}"
                );
            }
        }
    }

    #[test]
    fn agent_mail_separates_direction_status_and_markdown_payloads() {
        let mut chat = Chat::default();
        chat.input(b"/agents\r");
        let agent = |name: &str, parent, log| AgentView {
            name: name.into(),
            path: name.into(),
            parent,
            status: Status::Idle,
            model: None,
            effort: None,
            log,
        };
        let agents = vec![
            agent(ROOT_NAME, None, vec![]),
            agent(
                "reviewer",
                Some(0),
                vec![
                    "Background command cmd-52 completed. Exit code: 0. Log: /tmp/cmd-52.log"
                        .into(),
                    "Tool · exec cargo test".into(),
                    "To supervisor · Passed `cargo test`".into(),
                    "Result · ## Summary\n\n**Verified**".into(),
                    "From supervisor · Check `fixture.txt`".into(),
                    "Background command cmd-62 failed. Exit code: 1. Log: /tmp/cmd-62.log".into(),
                ],
            ),
        ];
        let panel = draw_snapshot(
            &mut chat,
            agents,
            120,
            40,
            &mut Transcript::default(),
            Default::default(),
        );
        let detail = panel.detail.join("\n");
        let plain = crate::team::strip_ansi(&detail);
        for text in [
            "✓ Background command cmd-52 completed",
            "/tmp/cmd-52.log",
            "→ To supervisor",
            "● Passed cargo test",
            "✓ Result",
            "● Summary",
            "← From supervisor",
            "› Check fixture.txt",
            "! Background command cmd-62 failed",
            "/tmp/cmd-62.log",
        ] {
            assert!(plain.contains(text), "{text}: {plain}");
        }
        assert!(detail.contains("\x1b[32mcargo test") && detail.contains("\x1b[1;35mVerified"));
        assert!(!plain.contains("Tool ·") && !plain.contains('`') && !plain.contains("##"));
    }

    #[test]
    fn background_completion_notices_name_their_command() {
        let title = |entry: &str| match transcript::message("supervisor", entry) {
            (Some((icon, title)), '·', log) => (icon, title, log.to_owned()),
            other => panic!("unexpected layout: {other:?}"),
        };
        // Sessions recorded before the command was named keep their wording.
        assert_eq!(
            title("Background command cmd-52 completed. Exit code: 0. Log: /tmp/cmd-52.log"),
            (
                '✓',
                "Background command cmd-52 completed (exit 0)".into(),
                "/tmp/cmd-52.log".into()
            )
        );
        assert_eq!(
            title(
                "Background command cmd-52 completed. Exit code: 0. Log: /tmp/cmd-52.log. \
                 Command: cargo test --all-targets"
            ),
            (
                '✓',
                "Background command cmd-52 completed (exit 0) · cargo test --all-targets".into(),
                "/tmp/cmd-52.log".into()
            )
        );
        // A command whose own text reads like a status never flips the icon.
        assert_eq!(
            title(
                "Background command cmd-62 failed. Exit code: 1. Log: /tmp/cmd-62.log. \
                 Command: echo completed."
            ),
            (
                '!',
                "Background command cmd-62 failed (exit 1) · echo completed.".into(),
                "/tmp/cmd-62.log".into()
            )
        );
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
        let stopped = "From supervisor/halt · Stopped by user";
        assert_eq!(
            transcript::message("supervisor", stopped),
            (Some(('×', "Stopped supervisor/halt".into())), '·', "")
        );
        let detail = "From supervisor/halt · Stopped by user\n\nFor full details, see: /p/a.json";
        assert_eq!(
            transcript::message("supervisor", detail),
            (
                Some(('×', "Stopped supervisor/halt".into())),
                '·',
                "For full details, see: /p/a.json"
            )
        );
        assert_eq!(
            transcript::message(
                "supervisor/lead",
                "From supervisor/lead/w · Stopped by supervisor/lead"
            ),
            (
                Some((
                    '×',
                    "Stopped supervisor/lead/w · Stopped by supervisor/lead".into()
                )),
                '·',
                ""
            )
        );
        for spoof in ["Stopped by user extra", "Stopped by user\nspoof"] {
            assert_eq!(
                transcript::message("supervisor", &format!("From supervisor/halt · {spoof}")),
                (Some(('←', "From supervisor/halt".into())), '›', spoof)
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
                let frame = draw_snapshot(
                    &mut chat,
                    agents.clone(),
                    cols,
                    rows,
                    &mut Transcript::default(),
                    Default::default(),
                )
                .chrome;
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

    #[test]
    fn tool_errors_are_absorbed_into_unified_activity_groups() {
        use crate::chat::{Action, ActionState};

        let make_agents = |log: Vec<String>| {
            vec![
                AgentView {
                    name: ROOT_NAME.into(),
                    path: ROOT_NAME.into(),
                    parent: None,
                    status: Status::Running,
                    model: None,
                    effort: None,
                    log: vec![],
                },
                AgentView {
                    name: "integration".into(),
                    path: "supervisor/integration".into(),
                    parent: Some(0),
                    status: Status::Running,
                    model: None,
                    effort: None,
                    log,
                },
            ]
        };

        let log = vec![
            "Tool · exec npx tsc --noEmit".into(),
            "Error · Command failed (exit code 2)".into(),
            "Tool · read web/ai-settings.ts".into(),
        ];
        let agents = make_agents(log);

        // Live actions with matching error still absorb the log line without duplicating it.
        let mut live_failed = Action::started("exec".into(), "npx tsc --noEmit".into(), None);
        live_failed.state = ActionState::Failed("Command failed (exit code 2)".into());
        let mut live_read = Action::started("read".into(), "web/ai-settings.ts".into(), None);
        live_read.state = ActionState::Succeeded;
        let mut live_actions = BTreeMap::new();
        live_actions.insert(0, live_failed);
        live_actions.insert(2, live_read);

        for (label, actions) in [("persisted", BTreeMap::new()), ("live", live_actions)] {
            let mut chat = Chat::default();
            chat.input(b"/agents\r");
            let mut transcript = Transcript::default();
            let p = chat.panel.as_mut().unwrap();
            p.page = 30;
            transcript.update(&agents[1], actions, p, (36, 4, 80));
            assert_eq!(transcript.chat.activities.len(), 1, "{label}: split groups");
            let group = transcript.chat.activities.values().next().unwrap();
            assert_eq!(group.actions.len(), 2, "{label}: expected 2 actions");
            assert_eq!(group.failures, 1, "{label}: expected exactly 1 failure");
            assert!(
                matches!(
                    &group.actions[0].state,
                    ActionState::Failed(err) if err == "Command failed (exit code 2)"
                ),
                "{label}: unexpected first action state"
            );
            let mut rows = Vec::new();
            transcript.draw(
                &mut rows,
                Default::default(),
                None,
                &mut selection::SelectionMap::default(),
            );
            let plain = crate::team::strip_ansi(&rows.join("\n"));
            assert!(!plain.contains("! Error"), "{label}: {plain}");
            assert!(plain.contains("1 read · 1 command"), "{label}: {plain}");
            assert!(plain.contains("1 failed"), "{label}: {plain}");
            assert!(plain.contains("web/ai-settings.ts"), "{label}: {plain}");
            assert!(
                plain.contains("Command failed (exit code 2)"),
                "{label}: {plain}"
            );
        }

        // Interleaved message between a live failed tool and its logged Error line.
        let interleaved_agents = make_agents(vec![
            "Tool · exec npm test".into(),
            "From supervisor · Hold on".into(),
            "Error · Command failed (exit code 1)".into(),
        ]);
        let mut failed_live = Action::started("exec".into(), "npm test".into(), None);
        failed_live.state = ActionState::Failed("Command failed (exit code 1)".into());
        let mut interleaved_actions = BTreeMap::new();
        interleaved_actions.insert(0, failed_live);
        let mut chat = Chat::default();
        chat.input(b"/agents\r");
        let mut transcript = Transcript::default();
        let p = chat.panel.as_mut().unwrap();
        p.page = 30;
        transcript.update(&interleaved_agents[1], interleaved_actions, p, (36, 4, 80));
        let mut rows = Vec::new();
        transcript.draw(
            &mut rows,
            Default::default(),
            None,
            &mut selection::SelectionMap::default(),
        );
        let plain = crate::team::strip_ansi(&rows.join("\n"));
        assert!(!plain.contains("! Error"), "{plain}");
        assert_eq!(
            plain.matches("Command failed (exit code 1)").count(),
            1,
            "{plain}"
        );

        // Standalone Error with no preceding tool is still rendered.
        let orphan_agents = make_agents(vec!["Error · standalone failure".into()]);
        let mut chat = Chat::default();
        chat.input(b"/agents\r");
        let mut transcript = Transcript::default();
        let p = chat.panel.as_mut().unwrap();
        p.page = 30;
        transcript.update(&orphan_agents[1], BTreeMap::new(), p, (36, 4, 80));
        let mut rows = Vec::new();
        transcript.draw(
            &mut rows,
            Default::default(),
            None,
            &mut selection::SelectionMap::default(),
        );
        let plain = crate::team::strip_ansi(&rows.join("\n"));
        assert!(plain.contains("! Error"), "{plain}");
        assert!(plain.contains("! standalone failure"), "{plain}");
    }

    #[test]
    fn block_spacing_and_commentary_distinguish_labeled_messages() {
        let mut chat = Chat::default();
        chat.input(b"/agents\r");
        let agent = AgentView {
            name: "integration".into(),
            path: "supervisor/integration".into(),
            parent: Some(0),
            status: Status::Running,
            model: None,
            effort: None,
            log: vec![
                "To supervisor · Report body".into(),
                "Tool · exec ls".into(),
                "From supervisor · Follow up".into(),
                "Tool · exec pwd".into(),
                "Background command cmd-52 completed. Exit code: 0. Log: /tmp/cmd-52.log. Command: cargo test".into(),
                "Tool · exec date".into(),
                "Next I'll check the output.".into(),
                "Tool · exec true".into(),
            ],
        };
        let mut transcript = Transcript::default();
        let p = chat.panel.as_mut().unwrap();
        p.page = 40;
        transcript.update(&agent, BTreeMap::new(), p, (36, 4, 100));
        let mut rows = Vec::new();
        transcript.draw(
            &mut rows,
            Default::default(),
            None,
            &mut selection::SelectionMap::default(),
        );
        let plain_rows: Vec<String> = rows.iter().map(|r| crate::team::strip_ansi(r)).collect();
        let row_of = |needle: &str| {
            plain_rows
                .iter()
                .position(|r| r.contains(needle))
                .unwrap_or_else(|| panic!("missing {needle:?} in {plain_rows:#?}"))
        };

        // Labeled messages get a blank row before the following activity group, and `To` keeps `●`.
        let to_body = row_of("Report body");
        assert!(
            plain_rows[to_body].contains("● Report body"),
            "{:?}",
            plain_rows[to_body]
        );
        assert!(
            !plain_rows[to_body].contains('◦'),
            "{:?}",
            plain_rows[to_body]
        );
        assert!(plain_rows[to_body + 1].trim().is_empty(), "{plain_rows:#?}");
        assert!(plain_rows[to_body + 2].contains("ls"), "{plain_rows:#?}");

        let from_body = row_of("Follow up");
        assert!(
            plain_rows[from_body + 1].trim().is_empty(),
            "{plain_rows:#?}"
        );
        assert!(plain_rows[from_body + 2].contains("pwd"), "{plain_rows:#?}");

        let bg_log = row_of("/tmp/cmd-52.log");
        assert!(plain_rows[bg_log + 1].trim().is_empty(), "{plain_rows:#?}");
        assert!(plain_rows[bg_log + 2].contains("date"), "{plain_rows:#?}");

        // Unlabeled commentary stays attached to its tool call and renders with `◦`.
        let commentary = row_of("Next I'll check the output.");
        assert!(
            plain_rows[commentary].contains("◦ Next I'll check the output."),
            "{:?}",
            plain_rows[commentary]
        );
        assert!(
            plain_rows[commentary + 1].contains("true"),
            "{plain_rows:#?}"
        );
    }

    #[test]
    fn background_and_system_notices_use_distinct_icons_and_muted_style() {
        let stopped = transcript::message(
            "supervisor/integration",
            "Background command cmd-2318 stopped. Exit code: none. Log: /tmp/cmd-2318.log. Command: npm run preview",
        );
        assert_eq!(
            stopped,
            (
                Some((
                    '×',
                    "Background command cmd-2318 stopped · npm run preview".into()
                )),
                '·',
                "/tmp/cmd-2318.log",
            )
        );
        for word in ["cancelled", "interrupted"] {
            let notice = format!(
                "Background command cmd-9 {word}. Exit code: none. Log: /tmp/cmd-9.log. Command: sleep 5"
            );
            assert_eq!(
                transcript::message("supervisor/a", &notice).0,
                Some(('×', format!("Background command cmd-9 {word} · sleep 5")))
            );
        }
        assert_eq!(
            transcript::message(
                "supervisor/a",
                "Background command cmd-10 timed out. Exit code: none. Log: /tmp/cmd-10.log. Command: sleep 99"
            )
            .0,
            Some(('!', "Background command cmd-10 timed out · sleep 99".into()))
        );

        for entry in [
            "Compacted context · 400k → ~10k tokens",
            "Compacted context · 400021 → ~10026 tokens",
            "Compacting context…",
            "Context compaction rolled back",
            "Interrupted",
            "Retry 1/3 · 2s delay · upstream busy",
        ] {
            assert_eq!(
                transcript::message("supervisor/a", entry),
                (None, '·', entry),
                "{entry}"
            );
        }
        assert_eq!(
            transcript::message("supervisor/a", "Stopped by user"),
            (Some(('×', "Stopped by user".into())), '·', "")
        );

        let mut chat = Chat::default();
        chat.input(b"/agents\r");
        let agent = AgentView {
            name: "integration".into(),
            path: "supervisor/integration".into(),
            parent: Some(0),
            status: Status::Idle,
            model: None,
            effort: None,
            log: vec![
                "Compacted context · 400k → ~10k tokens".into(),
                "Background command cmd-2318 stopped. Exit code: none. Log: /tmp/cmd-2318.log. Command: npm run preview".into(),
                "Stopped by user".into(),
            ],
        };
        let mut transcript = Transcript::default();
        let p = chat.panel.as_mut().unwrap();
        p.page = 20;
        transcript.update(&agent, BTreeMap::new(), p, (36, 4, 100));
        let mut rows = Vec::new();
        transcript.draw(
            &mut rows,
            Default::default(),
            None,
            &mut selection::SelectionMap::default(),
        );
        let joined = rows.join("\n");
        assert!(
            joined.contains(&format!("{MUTED}· Compacted context · 400k → ~10k tokens")),
            "{joined:?}"
        );
        assert!(
            joined.contains("\x1b[35m× Background command cmd-2318 stopped · npm run preview"),
            "{joined:?}"
        );
        assert!(
            joined.contains(&format!("{MUTED}· /tmp/cmd-2318.log")),
            "{joined:?}"
        );
        assert!(joined.contains("\x1b[35m× Stopped by user"), "{joined:?}");
        assert!(!joined.contains("(exit none)"), "{joined:?}");
    }

    #[test]
    fn detail_header_divider_renders_and_shifts_transcript_top() {
        let make_agents = || {
            vec![
                AgentView {
                    name: ROOT_NAME.into(),
                    path: ROOT_NAME.into(),
                    parent: None,
                    status: Status::Running,
                    model: None,
                    effort: None,
                    log: vec![],
                },
                AgentView {
                    name: "worker".into(),
                    path: "supervisor/worker".into(),
                    parent: Some(0),
                    status: Status::Idle,
                    model: None,
                    effort: None,
                    log: vec!["Result · ok".into()],
                },
            ]
        };

        // Wide layout: header at row 3 col 37, divider at row 4 col 37, transcript.top == 4.
        let mut chat = Chat::default();
        chat.input(b"/agents\r");
        let mut transcript = Transcript::default();
        let wide_panel = draw_snapshot(
            &mut chat,
            make_agents(),
            100,
            20,
            &mut transcript,
            Default::default(),
        );
        let expected_wide_rule = format!("\x1b[4;37H{MUTED}{}{RESET}", "─".repeat(63));
        assert!(
            wide_panel.chrome.contains(&expected_wide_rule),
            "{:?}",
            wide_panel.chrome
        );
        assert_eq!(transcript.top, 4);
        assert!(wide_panel.detail[0].contains("\x1b[3;37H"));
        assert!(wide_panel.detail[1].contains("\x1b[5;37H"));

        // Narrow layout: header at row 4 col 2 (list_rows = 1), divider at row 5 col 2, transcript.top == 5.
        let mut chat = Chat::default();
        chat.input(b"/agents\r");
        let mut transcript = Transcript::default();
        let narrow_panel = draw_snapshot(
            &mut chat,
            make_agents(),
            50,
            15,
            &mut transcript,
            Default::default(),
        );
        let expected_narrow_rule = format!("\x1b[5;2H{MUTED}{}{RESET}", "─".repeat(48));
        assert!(
            narrow_panel.chrome.contains(&expected_narrow_rule),
            "{:?}",
            narrow_panel.chrome
        );
        assert_eq!(transcript.top, 5);
        assert!(narrow_panel.detail[0].contains("\x1b[4;2H"));
        assert!(narrow_panel.detail[1].contains("\x1b[6;2H"));

        // Minimal height (rows = 7 -> bottom = 5, top = 4 in narrow -> bottom == top + 1): no divider.
        let mut chat = Chat::default();
        chat.input(b"/agents\r");
        let mut transcript = Transcript::default();
        let tiny_panel = draw_snapshot(
            &mut chat,
            make_agents(),
            50,
            7,
            &mut transcript,
            Default::default(),
        );
        assert_eq!(transcript.top, 4);
        assert!(
            !tiny_panel.chrome.contains("\x1b[5;2H"),
            "{:?}",
            tiny_panel.chrome
        );
    }

    fn worker_chat(log: &[&str]) -> (tempfile::TempDir, Chat, crate::team::Team) {
        use crate::{
            config::Provider,
            llm::{Llm, tools::Tools},
            storage::SessionDir,
            team::Team,
        };
        use serde_json::json;

        let temp = tempfile::tempdir().unwrap();
        let dir = SessionDir::pending(temp.path(), chrono::Local::now().date_naive());
        std::fs::write(
            dir.writable_path().unwrap().join("agents.json"),
            json!([
                {"name": "supervisor", "parent": null, "status": "Running", "log": [], "inbox": [], "draft": ""},
                {"name": "worker", "parent": 0, "status": "Idle", "log": log, "inbox": [], "draft": ""}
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
        chat.root = temp.path().into();
        chat.input(b"/agents\r");
        (temp, chat, team)
    }

    #[test]
    fn agent_image_clicks_use_screen_coordinates_and_restore_expanded_group() {
        let (temp, mut chat, _team) = worker_chat(&[
            "Task · check",
            "Tool · exec ls",
            "Tool · read_image base.png",
        ]);
        let mut r = Renderer::default();
        let size = (160, 32);
        r.render(&mut chat, size);
        let transcript = r.agent_transcript.as_ref().unwrap();
        let x = transcript.x + 4;
        let y = transcript.top + transcript.renderer.viewport.height;
        chat.input(format!("\x1b[<0;{x};{y}M").as_bytes());
        r.exec_input(&mut chat);
        let path = temp.path().join("base.png");
        for (code, size) in [(0, size), (16, (100, 24))] {
            let frame = r.render(&mut chat, size);
            assert!(frame.contains("\x1b[4mbase.png"), "{frame:?}");
            let transcript = r.agent_transcript.as_ref().unwrap();
            let x = transcript.x + TEXT_COL + "Read ".len() - 1;
            let y = transcript.top + transcript.renderer.viewport.height;
            assert_eq!(r.link_at(x, y - 2), None);
            chat.input(format!("\x1b[<{code};{x};{y}M\x1b[<{code};{x};{y}m").as_bytes());
            r.exec_input(&mut chat);
            let (col, row) = chat.link_click.take().unwrap();
            assert_eq!(r.link_at(col, row), Some(&LinkTarget::Image(path.clone())));
            chat.open_image_overlay(path.clone());
            r.render(&mut chat, size);
            assert!(r.links.is_empty());
            chat.input(b"\x1b");
            chat.expire_escape();
            assert!(chat.panel.is_some());
        }
    }

    #[test]
    fn subagent_view_selection_bounds_header_message_inspector_and_input() {
        let (_temp, mut chat, team) = worker_chat(&["Task · check", "Result · all good"]);
        let mut r = Renderer::default();
        let size = (100, 24);
        r.render(&mut chat, size);

        // Header selection stays bounded to the detail header row (row 2 0-based, col 37).
        chat.input(b"\x1b[<0;37;3M\x1b[<32;90;10M\x1b[<0;90;10m");
        assert!(r.exec_input(&mut chat).is_none());
        let header_copy = r.selection_input(&mut chat, false).unwrap();
        assert_eq!(header_copy, "supervisor/worker · From supervisor");

        // Subagent message body selection stays bounded to its message.
        let task_row = (0..size.1)
            .find(|&row| {
                matches!(
                    r.selection_map.hit(41, row),
                    Some((selection::RegionId::AgentMessage(_), _))
                )
            })
            .unwrap();
        let msg_row = task_row + 1;
        chat.input(
            format!(
                "\x1b[<0;40;{}M\x1b[<32;90;{}M\x1b[<0;90;{}m",
                msg_row + 1,
                msg_row + 5,
                msg_row + 5
            )
            .as_bytes(),
        );
        assert!(r.exec_input(&mut chat).is_none());
        assert_eq!(
            r.selection_input(&mut chat, false).as_deref(),
            Some("check")
        );

        // Input mode selection is bounded to the message bar.
        chat.input(b"mhello world");
        r.render(&mut chat, size);
        let input_col = (1..size.0)
            .find(|&col| {
                matches!(
                    r.selection_map.hit(col, size.1 - 2),
                    Some((selection::RegionId::AgentInput, _))
                )
            })
            .unwrap();
        chat.input(
            format!(
                "\x1b[<0;{input_col};{}M\x1b[<32;{};{}M\x1b[<0;{};{}m",
                size.1 - 1,
                size.0 - 1,
                size.1 - 1,
                size.0 - 1,
                size.1 - 1
            )
            .as_bytes(),
        );
        assert!(r.exec_input(&mut chat).is_none());
        assert_eq!(
            r.selection_input(&mut chat, false).as_deref(),
            Some("hello world")
        );
        let sel_style = selection::selection_style(r.shimmer_style);
        assert!(r.render(&mut chat, size).contains(sel_style));
        chat.input(b"\x1b");
        assert!(chat.expire_escape());

        // Subagent inspector selection stays bounded to the expanded tool box.
        let make_exec_action = || {
            let mut action =
                crate::chat::Action::started("exec".into(), "echo sub-out".into(), None);
            action.exec = Some(crate::chat::ExecDetail {
                command: "echo sub-out".into(),
                output: "sub-line-1\nsub-line-2".into(),
            });
            action.state = crate::chat::ActionState::Succeeded;
            action
        };
        let agent = AgentView {
            name: "worker".into(),
            path: "supervisor/worker".into(),
            parent: Some(0),
            status: Status::Idle,
            model: None,
            effort: None,
            log: vec!["Tool · exec echo sub-out".into(), "Result · done".into()],
        };
        let mut tool_chat = Chat::default();
        tool_chat.input(b"/agents\r");
        let mut transcript = Transcript::default();
        let mut map = selection::SelectionMap::default();
        let p = tool_chat.panel.as_mut().unwrap();
        p.page = 20;
        let actions = BTreeMap::from([(0, make_exec_action())]);
        transcript.update(&agent, actions, p, (36, 4, 60));
        let mut rows = Vec::new();
        transcript.draw(&mut rows, Default::default(), None, &mut map);
        let mut tr = Renderer {
            agent_transcript: Some(Box::new(transcript)),
            ..Default::default()
        };
        tool_chat.input(b"\x0f");
        assert!(tr.exec_input(&mut tool_chat).is_none());
        let mut transcript = tr.agent_transcript.take().unwrap();
        let p = tool_chat.panel.as_mut().unwrap();
        let actions = BTreeMap::from([(0, make_exec_action())]);
        transcript.update(&agent, actions, p, (36, 4, 60));
        rows.clear();
        map.clear();
        transcript.draw(&mut rows, Default::default(), None, &mut map);
        tr.agent_transcript = Some(transcript);
        tr.selection_map = map;
        let inspector_row = (0..size.1)
            .find(|&row| {
                matches!(
                    tr.selection_map.hit(41, row),
                    Some((selection::RegionId::AgentInspector(_, _), _))
                )
            })
            .expect("expanded subagent inspector row");
        tool_chat.input(
            format!(
                "\x1b[<0;41;{}M\x1b[<32;90;{}M\x1b[<0;90;{}m",
                inspector_row + 1,
                inspector_row + 5,
                inspector_row + 5
            )
            .as_bytes(),
        );
        assert!(tr.exec_input(&mut tool_chat).is_none());
        let inspector_copy = tr.selection_input(&mut tool_chat, false).unwrap();
        assert!(inspector_copy.contains("sub-line-1"), "{inspector_copy:?}");
        assert!(inspector_copy.contains("sub-line-2"), "{inspector_copy:?}");
        assert!(!inspector_copy.contains("done"), "{inspector_copy:?}");
        team.close();
    }

    #[test]
    fn roster_scrolls_independently_with_wheel_scrollbar_and_keyboard() {
        use crate::{
            config::Provider,
            llm::{Llm, tools::Tools},
            storage::SessionDir,
            team::Team,
        };
        use serde_json::json;

        let temp = tempfile::tempdir().unwrap();
        let dir = SessionDir::pending(temp.path(), chrono::Local::now().date_naive());
        let mut entries = vec![json!({
            "name": "supervisor",
            "parent": null,
            "status": "Running",
            "log": [],
            "inbox": [],
            "draft": ""
        })];
        for i in 1..=20 {
            let log: Vec<String> = if i == 1 {
                (1..=30).map(|n| format!("line {n}")).collect()
            } else {
                vec![format!("Result · worker {i}")]
            };
            entries.push(json!({
                "name": format!("w{i:02}"),
                "parent": 0,
                "status": "Idle",
                "log": log,
                "inbox": [],
                "draft": ""
            }));
        }
        std::fs::write(
            dir.writable_path().unwrap().join("agents.json"),
            serde_json::Value::Array(entries).to_string(),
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

        // Wide layout: 100x20 -> left = 33, stride = 2, list_rows = 8, max_start = 12,
        // scrollbar_col = 35 (left + 2), track_rows = 16.
        let wide = (100, 20);
        let initial = renderer.render(&mut chat, wide).to_owned();
        let roster = chat.panel.as_ref().unwrap().roster;
        assert_eq!(roster.left, 33);
        assert_eq!(roster.stride, 2);
        assert_eq!(roster.list_rows, 8);
        assert_eq!(roster.count, 20);
        assert_eq!(roster.start, 0);
        assert_eq!(roster.max_start(), 12);
        assert_eq!(roster.scrollbar_col, 35);
        assert_eq!(roster.track_rows, 16);
        assert_eq!(roster.thumb_start, 0);
        assert!(roster.thumb_len > 0 && roster.thumb_len < roster.track_rows);
        assert!(
            initial.contains(&format!("\x1b[3;35H{ACCENT}┃{RESET}")),
            "{initial:?}"
        );
        assert!(
            initial.contains(&format!("\x1b[18;35H{MUTED}│{RESET}")),
            "{initial:?}"
        );
        let initial_plain = crate::team::strip_ansi(&initial);
        assert!(initial_plain.contains("w01") && !initial_plain.contains("w20"));

        // Wheel down over roster moves start by 1 per notch without changing selected or log offset.
        for expected in 1..=3 {
            chat.input(b"\x1b[<65;10;5M");
            let frame = renderer.render(&mut chat, wide);
            let p = chat.panel.as_ref().unwrap();
            assert_eq!(p.roster.start, expected);
            assert_eq!(p.roster_start, expected);
            assert!(p.roster_manual);
            assert_eq!(p.selected, 1);
            assert_eq!(p.offset, 0);
            assert!(!frame.is_empty());
        }
        // Clamp at 0 when scrolling up past the top, and no-op render at bound.
        for _ in 0..5 {
            chat.input(b"\x1b[<64;10;5M");
            renderer.render(&mut chat, wide);
        }
        assert_eq!(chat.panel.as_ref().unwrap().roster.start, 0);
        chat.input(b"\x1b[<64;10;5M");
        assert!(renderer.render(&mut chat, wide).is_empty());

        // Clamp at max_start when scrolling down past the bottom, and no-op render at bound.
        for _ in 0..20 {
            chat.input(b"\x1b[<65;10;5M");
            renderer.render(&mut chat, wide);
        }
        let at_bottom = renderer.render(&mut chat, wide);
        assert!(at_bottom.is_empty());
        let p = chat.panel.as_ref().unwrap();
        assert_eq!(p.roster.start, 12);
        assert_eq!(p.selected, 1);
        assert_eq!(p.offset, 0);
        let bottom_frame = {
            let mut tmp_r = Renderer::default();
            tmp_r.render(&mut chat, wide).to_owned()
        };
        assert!(
            bottom_frame.contains(&format!("\x1b[18;35H{ACCENT}┃{RESET}")),
            "{bottom_frame:?}"
        );
        let bottom_plain = crate::team::strip_ansi(&bottom_frame);
        assert!(bottom_plain.contains("w20") && bottom_plain.contains("w13"));

        // Clicking a visible agent in the scrolled roster selects it without jumping roster_start.
        chat.input(b"\x1b[<0;10;3M\x1b[<0;10;3m");
        renderer.render(&mut chat, wide);
        let p = chat.panel.as_ref().unwrap();
        assert_eq!(p.selected, 13);
        assert_eq!(p.roster.start, 12);
        assert!(!p.roster_manual);

        // Scroll away manually to the top while agent 13 stays selected, then press j to re-follow.
        for _ in 0..12 {
            chat.input(b"\x1b[<64;10;5M");
            renderer.render(&mut chat, wide);
        }
        assert_eq!(chat.panel.as_ref().unwrap().roster.start, 0);
        assert_eq!(chat.panel.as_ref().unwrap().selected, 13);
        assert!(chat.panel.as_ref().unwrap().roster_manual);
        chat.input(b"j");
        renderer.render(&mut chat, wide);
        let p = chat.panel.as_ref().unwrap();
        assert_eq!(p.selected, 14);
        assert!(!p.roster_manual);
        assert!(
            p.roster.start <= 13 && 13 < p.roster.start + p.roster.list_rows,
            "selected index 13 not revealed in {}..{}",
            p.roster.start,
            p.roster.start + p.roster.list_rows
        );

        // Clicking and dragging the scrollbar jumps/scrubs without triggering text selection.
        chat.input(b"\x1b[<0;35;3M\x1b[<32;35;18M\x1b[<0;35;18m");
        renderer.render(&mut chat, wide);
        let p = chat.panel.as_ref().unwrap();
        assert_eq!(p.roster.start, 12);
        assert!(p.roster_drag.is_none());
        assert!(renderer.selection.is_none());
        chat.input(b"\x1b[<0;35;3M\x1b[<0;35;3m");
        renderer.render(&mut chat, wide);
        assert_eq!(chat.panel.as_ref().unwrap().roster.start, 0);
        assert!(renderer.selection.is_none());

        // Dragging from inside the thumb scrubs back to the bottom.
        chat.input(b"\x1b[<0;35;3M\x1b[<32;35;18M\x1b[<0;35;18m");
        renderer.render(&mut chat, wide);
        assert_eq!(chat.panel.as_ref().unwrap().roster.start, 12);

        // Wheel over the right-hand detail pane scrolls the detail log without moving roster.start
        // and without clearing the screen.
        chat.input(b"\x1b[<0;10;3M\x1b[<0;10;3m");
        // Select agent 1 via keyboard Home/Up so we have the 30-line log.
        for _ in 0..20 {
            chat.input(b"k");
        }
        renderer.render(&mut chat, wide);
        assert_eq!(chat.panel.as_ref().unwrap().selected, 1);
        let before_roster = chat.panel.as_ref().unwrap().roster.start;
        chat.input(b"\x1b[<64;80;5M");
        let detail_update = renderer.render(&mut chat, wide);
        assert!(!detail_update.contains("\x1b[2J"), "detail scroll cleared");
        let p = chat.panel.as_ref().unwrap();
        assert!(p.offset > 0);
        assert_eq!(p.roster.start, before_roster);

        // Narrow layout: 50x15 -> left = 48, stride = 1, list_rows = 3, scrollbar_col = 50 (cols).
        let narrow = (50, 15);
        let narrow_frame = renderer.render(&mut chat, narrow).to_owned();
        let nr = chat.panel.as_ref().unwrap().roster;
        assert_eq!(nr.left, 48);
        assert_eq!(nr.stride, 1);
        assert_eq!(nr.list_rows, 3);
        assert_eq!(nr.bottom_row, 5);
        assert_eq!(nr.scrollbar_col, 50);
        assert_eq!(nr.track_rows, 3);
        assert!(
            narrow_frame.contains("\x1b[3;50H\x1b[33m┃\x1b[0m"),
            "{narrow_frame:?}"
        );
        assert!(
            narrow_frame.contains("\x1b[5;50H\x1b[2m│\x1b[0m"),
            "{narrow_frame:?}"
        );

        // Wheel over narrow roster (1-based row 3) scrolls roster without changing log offset.
        let prev_offset = chat.panel.as_ref().unwrap().offset;
        let prev_start = chat.panel.as_ref().unwrap().roster.start;
        chat.input(b"\x1b[<65;10;3M");
        renderer.render(&mut chat, narrow);
        assert_eq!(chat.panel.as_ref().unwrap().roster.start, prev_start + 1);
        assert_eq!(chat.panel.as_ref().unwrap().offset, prev_offset);

        // Wheel below narrow roster (1-based row 10) scrolls the detail log, not roster.
        let start_before_detail = chat.panel.as_ref().unwrap().roster.start;
        chat.input(b"\x1b[<65;10;10M");
        renderer.render(&mut chat, narrow);
        assert_eq!(
            chat.panel.as_ref().unwrap().roster.start,
            start_before_detail
        );
        assert!(chat.panel.as_ref().unwrap().offset < prev_offset);

        // Clicking below narrow roster (1-based row 10) is not swallowed by roster selection.
        let selected_before = chat.panel.as_ref().unwrap().selected;
        chat.input(b"\x1b[<0;10;10M\x1b[<0;10;10m");
        renderer.render(&mut chat, narrow);
        assert_eq!(chat.panel.as_ref().unwrap().selected, selected_before);

        team.close();
    }
}
