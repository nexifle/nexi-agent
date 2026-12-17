use super::*;
use crate::{
    chat::agents::{Mode, RosterLayout, resolve_selected},
    team::{ROOT_NAME, Status, tree_order},
    wizard::fit,
};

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

pub(super) fn draw(frame: &mut String, chat: &mut Chat, cols: usize, rows: usize) {
    frame.push_str("\x1b[0m\x1b[H\x1b[2J");
    let p = chat.panel.as_mut().unwrap();
    p.sync_team(chat.team.as_ref());
    let mut agents = chat
        .team
        .as_ref()
        .map(|t| t.snapshot(p.selected))
        .unwrap_or_default();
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
    let mut put = |row: usize, col: usize, style: &str, text: &str| {
        if row <= rows && col < cols {
            write!(
                frame,
                "\x1b[{row};{col}H{style}{}{RESET}",
                fit(&clean(text).replace('\n', " "), cols - col)
            )
            .unwrap();
        }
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
        return;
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
        let style = match a.status {
            Status::Running => "\x1b[32m",
            Status::Failed => "\x1b[31m",
            Status::Waiting => ACCENT,
            _ => MUTED,
        };
        put(row, left - 7, style, &format!("{:?}", a.status));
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
            let text = clean(entry);
            let mut breaks = vec![];
            wrap_words(&text, w, |i| breaks.push(i));
            breaks.push(text.len());
            for pair in breaks.windows(2) {
                lines.push(text[pair[0]..pair[1]].trim_end().to_string());
            }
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
        put(top, x, "\x1b[1m", &header);
        for (i, line) in lines[end.saturating_sub(p.page)..end].iter().enumerate() {
            let style = if line.starts_with("Tool ·") {
                MUTED
            } else if line.starts_with("Failed ·") || line.starts_with("Error ·") {
                "\x1b[31m"
            } else if line.starts_with("From ") || line.starts_with("To ") {
                ACCENT
            } else {
                BASE
            };
            put(top + i + 1, x, style, line);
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
            frame,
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
}
