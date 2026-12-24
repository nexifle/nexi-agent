use super::*;
use crate::{storage::Summary, wizard::fit};

fn heading(workdir: &str, position: usize, count: usize, width: usize) -> String {
    let counter = format!("{position}/{count}");
    let mut title = "Resume".to_owned();
    let room = width.saturating_sub(title.len() + counter.len() + 4);
    if room >= 8 {
        let folder = Path::new(workdir)
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or(workdir);
        let name = if workdir.width() <= room {
            workdir
        } else {
            folder
        };
        title.push_str("  ");
        title.push_str(&fit(name, room));
    }
    let gap = width.saturating_sub(title.width() + counter.len());
    if gap > 0 {
        title.push_str(&" ".repeat(gap));
        title.push_str(&counter);
    }
    title
}

pub(super) fn search(query: &str, width: usize) -> String {
    let label = if width >= 24 || query.width() + 10 <= width {
        "Search › "
    } else {
        "› "
    };
    let available = width.saturating_sub(label.width() + 1);
    if query.width() <= available {
        return format!("{label}{query}▏");
    }
    let mut start = query.len();
    let mut room = available.saturating_sub(1);
    for (i, cluster) in query.grapheme_indices(true).rev() {
        let Some(left) = room.checked_sub(cluster.width()) else {
            break;
        };
        room = left;
        start = i;
    }
    format!("{label}…{}▏", &query[start..])
}

fn metadata(s: &Summary, width: usize, today: chrono::NaiveDate) -> String {
    let mut line = chrono::DateTime::from_timestamp_millis(s.updated)
        .map(|t| {
            let t = t.with_timezone(&chrono::Local);
            t.format(if width >= 50 {
                "%Y-%m-%d %H:%M"
            } else if t.date_naive() == today {
                "%H:%M"
            } else if width >= 22 {
                "%Y-%m-%d"
            } else {
                "%m-%d"
            })
            .to_string()
        })
        .unwrap_or_default();
    let messages = if width >= 50 {
        if s.messages == 1 {
            "message"
        } else {
            "messages"
        }
    } else {
        "msg"
    };
    for field in [
        format!("{} {messages}", s.messages),
        if s.agents == 0 {
            String::new()
        } else {
            format!(
                "{} {}",
                s.agents,
                if s.agents == 1 { "agent" } else { "agents" }
            )
        },
        s.model.as_deref().unwrap_or("local").to_owned(),
    ] {
        if !field.is_empty() && line.width() + 3 + field.width() <= width {
            line.push_str(" · ");
            line.push_str(&field);
        }
    }
    line
}

fn hints(width: usize) -> &'static str {
    [
        "↑↓ select   Enter resume   Esc back   PgUp/PgDn scroll   Home/End",
        "↑↓ select   Enter resume   Esc back   PgUp/PgDn",
        "↑↓ select   Enter resume   Esc back",
        "↑↓ move  Enter open  Esc back",
        "↑↓  Enter open  Esc back",
        "↑↓  Enter  Esc",
        "↑↓ Enter Esc",
        "Enter Esc",
        "Esc",
    ]
    .into_iter()
    .find(|hint| hint.width() <= width)
    .unwrap()
}

pub(super) fn draw(frame: &mut String, chat: &mut Chat, cols: usize, rows: usize) {
    frame.push_str("\x1b[0m\x1b[H\x1b[2J");
    let p = chat.picker.as_mut().unwrap();
    let width = cols - 2;
    const SELECTED: &str = "\x1b[1;7m";
    let mut put = |row: usize, style: &str, text: &str| {
        let mut line = fit(&clean(text).replace('\n', " "), width);
        if style == SELECTED {
            line.push_str(&" ".repeat(width.saturating_sub(line.width())));
        }
        write!(frame, "\x1b[{row};2H{style}{line}{RESET}").unwrap();
    };
    let count = p.matches.len();
    put(
        1,
        "\x1b[1;33m",
        &heading(&chat.workdir, (p.selected + 1).min(count), count, width),
    );
    if rows < 5 || width < 10 {
        put(2, MUTED, "Resize");
        put(rows, BASE, "Esc");
        return;
    }
    put(2, BASE, &search(&p.query, width));
    let divider = usize::from(rows >= 14);
    if divider != 0 {
        put(3, MUTED, &"─".repeat(width));
    }
    let stride = if rows >= 10 { 2 } else { 1 };
    let is_current = |s: &Summary| chat.directory.as_ref().is_some_and(|d| d.path() == s.path);
    let badge = |s: &Summary| match (is_current(s), s.forked, width) {
        (true, true, 32..) => "[Active] [Fork] ",
        (true, true, 24..) => "[Active][F] ",
        (true, true, _) => "✓F ",
        (true, false, 24..) => "[Active] ",
        (true, false, _) => "✓ ",
        (false, true, 24..) => "[Fork] ",
        (false, true, _) => "F ",
        (false, false, _) => "",
    };
    // Expand the selection without leaving fewer than two items on a page.
    let mut breaks = Vec::new();
    if let Some(s) = p.entry(p.selected) {
        let title_width = width.saturating_sub(2 + badge(s).width()).max(1);
        let max_extra = (rows - 4 - divider).saturating_sub(2 * stride).min(2);
        wrap_words(&s.title, title_width, |pos| {
            if pos > 0 && breaks.len() < max_extra {
                breaks.push(pos);
            }
        });
    }
    p.page = (rows - 4 - divider - breaks.len()) / stride;
    let start = p
        .selected
        .saturating_sub(p.page / 2)
        .min(count.saturating_sub(p.page));
    let mut row = 3 + divider;
    let today = chrono::Local::now().date_naive();
    let mut show_model = true;
    for i in start..(start + p.page).min(count) {
        let s = p.entry(i).unwrap();
        let selected = i == p.selected;
        let style = if selected { SELECTED } else { BASE };
        let arrow = if selected { "› " } else { "  " };
        let mark = badge(s);
        let mut from = 0;
        let lines = if selected { breaks.as_slice() } else { &[] };
        for end in lines.iter().copied().chain([s.title.len()]) {
            let text = s.title[from..end].trim();
            if from == 0 {
                put(row, style, &format!("{arrow}{mark}{text}"));
            } else {
                put(row, style, &format!("  {text}"));
            }
            row += 1;
            from = end;
        }
        if stride == 2 {
            let info = metadata(s, width - 2, today);
            if selected {
                show_model = s.model.as_ref().is_some_and(|model| !info.ends_with(model));
            }
            put(row, MUTED, &format!("  {info}"));
            row += 1;
        }
    }
    if count == 0 {
        let message = match (p.query.is_empty(), width) {
            (true, 28..) => "No sessions in this directory",
            (true, _) => "No sessions",
            (false, 20..) => "No matching sessions",
            _ => "No matches",
        };
        put(3 + divider, MUTED, message);
    }
    if !p.error.is_empty() {
        put(rows - 1, "\x1b[31m", &p.error);
    } else if let Some(s) = p.entry(p.selected) {
        let current = is_current(s);
        let id = if s.id().len() + 3 <= width {
            s.id()
        } else {
            &s.id()[..8]
        };
        let label = match (current, width - id.len()) {
            (true, 10..) => "Current · ",
            (true, _) => "* ",
            (false, 11..) => "Selected · ",
            (false, 3..) => "ID ",
            (false, _) => "",
        };
        let mut detail = format!("{label}{id}");
        if let Some(model) = &s.model
            && show_model
            && detail.width() + 8 <= width
        {
            detail.push_str(" · ");
            detail.push_str(model);
        }
        put(rows - 1, MUTED, &detail);
    }
    put(rows, BASE, hints(width));
}
