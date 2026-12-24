use super::*;
use crate::{chat::picker::Picker, wizard::fit};

const FOCUS: &str = "\x1b[1;33m";

fn hints(width: usize) -> &'static str {
    [
        "↑↓ move   Enter select   Esc cancel   PgUp/PgDn scroll",
        "↑↓ move   Enter select   Esc cancel",
        "↑↓ move  Enter pick  Esc back",
        "↑↓  Enter pick  Esc",
        "↑↓ Enter Esc",
        "Enter Esc",
        "Esc",
    ]
    .into_iter()
    .find(|s| s.width() <= width)
    .unwrap_or("")
}

// Occupy the footer while searching. Keep the composer and history in place
// above the panel, giving unused result rows back to the transcript.
pub(super) fn draw(frame: &mut String, p: &mut Picker, cols: usize, rows: usize) -> usize {
    let available = rows.saturating_sub(3 + 2 * usize::from(rows >= 12));
    let count = p.matches.len();
    let wide_value = p.wide_value();
    let limit = available.min((rows / 2).clamp(5, 12));
    let detail = limit >= 6 && count != 0;
    let height = limit.min(count.max(1) + 3 + usize::from(detail));
    if height == 0 {
        return 0;
    }
    let width = cols - 4;
    let mut row = rows - height;
    let mut put = |style: &str, text: &str| {
        row += 1;
        let edge = if row == rows - height + 1 && height >= 3 {
            "╭─"
        } else if row == rows && height >= 4 {
            "╰─"
        } else {
            "│ "
        };
        write!(
            frame,
            "\x1b[{row};1H{RESET}\x1b[K {MUTED}{edge}{RESET}{style}{}{RESET}",
            fit(text, width)
        )
        .unwrap();
    };
    let header = height >= 3;
    let search = height >= 2;
    let footer = height >= 4;
    p.page = height
        - usize::from(header)
        - usize::from(search)
        - usize::from(footer)
        - usize::from(detail);
    if header {
        let counter = format!(" {}/{}", (p.selected + 1).min(count), count);
        let label = if width >= 32 {
            p.heading(true)
        } else if width >= 8 + counter.len() {
            p.heading(false)
        } else {
            ""
        };
        let rule = "─".repeat(width.saturating_sub(label.width() + counter.len()));
        put(FOCUS, &format!("{label}{rule}{counter}"));
    }
    if search {
        put(BASE, &resume::search(&p.query, width));
    }
    let first = p
        .selected
        .saturating_sub(p.page / 2)
        .min(count.saturating_sub(p.page));
    for i in first..first + p.page {
        let Some(choice) = p.choice(i) else {
            put(MUTED, p.empty_message());
            continue;
        };
        let selected = i == p.selected;
        let arrow = if selected { "›" } else { " " };
        let show_mark = p.show_active_mark();
        let mark_prefix = if show_mark {
            if choice.active { "✓ " } else { "  " }
        } else {
            ""
        };
        let prefix_width = 2 + usize::from(show_mark) * 2;
        let room = if p.wide_panel() {
            width.saturating_sub(prefix_width)
        } else {
            width.saturating_sub(4).min(64)
        };
        let value = if wide_value && room >= 12 {
            fit(&choice.value, room - 8)
        } else if room >= 16 {
            fit(&choice.value, room / 3)
        } else {
            String::new()
        };
        let name_budget = room.saturating_sub(value.width() + 2 * usize::from(!value.is_empty()));
        let name = if p.truncate_name_end() {
            fit(&clean(&choice.name).replace('\n', " "), name_budget)
        } else {
            compact(&choice.name, name_budget)
        };
        let gap = room.saturating_sub(name.width() + value.width());
        put(
            if selected { FOCUS } else { BASE },
            &format!("{arrow} {mark_prefix}{name}{}{value}", " ".repeat(gap)),
        );
    }
    if detail {
        let detail = &p.choice(p.selected).unwrap().detail;
        let text = if p.truncate_name_end() {
            fit(&clean(detail).replace('\n', " "), width)
        } else {
            compact(detail, width)
        };
        put(MUTED, &text);
    }
    if footer {
        if p.error.is_empty() {
            put(MUTED, &format!(" {}", hints(width - 1)));
        } else {
            put("\x1b[31m", &clean(&p.error).replace('\n', " "));
        }
    }
    height
}
