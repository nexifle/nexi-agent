use super::*;
use crate::{chat::agents::Mode, team::Status, wizard::fit};

pub(super) fn draw(frame: &mut String, chat: &mut Chat, cols: usize, rows: usize) {
    frame.push_str("\x1b[0m\x1b[H\x1b[2J");
    let p = chat.panel.as_mut().unwrap();
    let agents = chat
        .team
        .as_ref()
        .map(|t| t.snapshot(p.selected))
        .unwrap_or_default();
    let count = agents.len().saturating_sub(1);
    let active = agents
        .iter()
        .skip(1)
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
    let start = p
        .selected
        .saturating_sub(list_rows / 2)
        .min((count + 1).saturating_sub(list_rows))
        .max(1);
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
    for (i, (id, a)) in agents
        .iter()
        .enumerate()
        .skip(start)
        .take(list_rows)
        .enumerate()
    {
        let row = 3 + i * stride;
        let selected = id == p.selected;
        let marker = if selected { "›" } else { " " };
        let color = if selected { "\x1b[1;33m" } else { BASE };
        let name = clean(&a.name).replace('\n', " ");
        put(
            row,
            2,
            color,
            &fit(&format!("{marker} #{id} {name}"), left - 10),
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
            put(row + 1, 4, MUTED, &fit(&preview, left - 3));
        }
    }
    if let Some(a) = agents.get(p.selected) {
        let (top, x) = if wide {
            for row in 3..=bottom {
                put(row, left + 2, MUTED, "│");
            }
            (3, left + 4)
        } else {
            (3 + list_rows, 2)
        };
        let parent = match a.parent {
            Some(0) => "Main".into(),
            Some(id) => format!("#{id}"),
            None => "Main".into(),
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
        put(
            top,
            x,
            "\x1b[1m",
            &format!("#{} · From {parent}{scroll} · {}", p.selected, a.name),
        );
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
    if p.mode == Mode::Message {
        let label = format!("To #{} › ", p.selected);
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
        put(rows - 1, 2, ACCENT, &format!("Stop agent #{}?", p.selected));
        put(rows, 2, BASE, "y confirm   Esc cancel");
    } else {
        put(rows - 1, 2, MUTED, &"─".repeat(width));
        let available = agents
            .get(p.selected)
            .is_some_and(|a| !matches!(a.status, Status::Stopped | Status::Failed));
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
