use super::*;
use crate::wizard::fit;

pub(super) fn draw(frame: &mut String, chat: &mut Chat, cols: usize, rows: usize) {
    frame.push_str("\x1b[0m\x1b[H\x1b[2J");
    let p = chat.picker.as_mut().unwrap();
    let mut put = |row: usize, style: &str, text: &str| {
        write!(
            frame,
            "\x1b[{row};2H{style}{}{RESET}",
            fit(&clean(text).replace('\n', " "), cols - 2)
        )
        .unwrap();
    };
    let count = p.matches.len();
    if cols < 16 {
        put(1, ACCENT, "Resume");
        put(2, MUTED, "Resize");
        put(rows, BASE, "Esc");
        return;
    }
    put(
        1,
        ACCENT,
        &format!(
            "Resume   {}/{}   {}",
            (p.selected + 1).min(count),
            count,
            chat.workdir
        ),
    );
    if rows < 6 {
        put(2, MUTED, "Resize to view sessions");
        put(rows, BASE, "Esc back");
        return;
    }
    put(2, BASE, &format!("Search › {}▏", p.query));
    let stride = if rows >= 10 { 2 } else { 1 };
    p.page = (rows - 4) / stride;
    let start = p
        .selected
        .saturating_sub(p.page / 2)
        .min(count.saturating_sub(p.page));
    for i in start..(start + p.page).min(count) {
        let s = p.entry(i).unwrap();
        let row = 3 + (i - start) * stride;
        let selected = i == p.selected;
        let arrow = if selected { "›" } else { " " };
        put(
            row,
            if selected { "\x1b[1;7m" } else { BASE },
            &format!("{arrow} {}", s.title),
        );
        if stride == 2 {
            let when = chrono::DateTime::from_timestamp_millis(s.updated)
                .map(|t| {
                    t.with_timezone(&chrono::Local)
                        .format("%Y-%m-%d %H:%M")
                        .to_string()
                })
                .unwrap_or_default();
            put(
                row + 1,
                MUTED,
                &format!(
                    "  {when} · {} {} · {} {} · {}",
                    s.messages,
                    if s.messages == 1 {
                        "message"
                    } else {
                        "messages"
                    },
                    s.agents,
                    if s.agents == 1 { "agent" } else { "agents" },
                    s.model.as_deref().unwrap_or("local")
                ),
            );
        }
    }
    if count == 0 {
        put(
            3,
            MUTED,
            if p.query.is_empty() {
                "No sessions in this directory"
            } else {
                "No matching sessions"
            },
        );
    }
    if !p.error.is_empty() {
        put(rows - 1, "\x1b[31m", &p.error);
    } else if let Some(s) = p.entry(p.selected) {
        let current = if chat.directory.as_ref().is_some_and(|d| d.path() == s.path) {
            "Current · "
        } else {
            ""
        };
        put(rows - 1, MUTED, &format!("{current}ID  {}", s.id()));
    }
    put(
        rows,
        BASE,
        "↑↓ select   Enter resume   Esc back   PgUp/PgDn scroll   Home/End",
    );
}
