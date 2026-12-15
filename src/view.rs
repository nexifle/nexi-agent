use crate::chat::Chat;
use std::fmt::Write;
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

fn wrap(text: &str, width: usize) -> Vec<&str> {
    let mut lines = Vec::new();
    let (mut start, mut used) = (0, 0);
    for (i, cluster) in text.grapheme_indices(true) {
        let cells = cluster.width();
        if used > 0 && used + cells > width {
            lines.push(&text[start..i]);
            start = i;
            used = 0;
        }
        used += cells;
    }
    lines.push(&text[start..]);
    lines
}

pub fn render(chat: &Chat, (cols, rows): (usize, usize)) -> String {
    let mut frame = String::from("\x1b[?25l\x1b[H\x1b[2J");
    if cols < 8 || rows < 3 {
        return frame;
    }
    // Reserve one cell at the right edge to avoid terminal auto-wrap.
    let width = cols - 4;
    let mut draft = wrap(&chat.draft, width);
    if draft.last().unwrap().width() == width {
        draft.push("");
    }
    let mut offset = chat.cursor;
    let mut line = 0;
    while line + 1 < draft.len() && offset >= draft[line].len() {
        offset -= draft[line].len();
        line += 1;
    }
    let column = 4 + draft[line][..offset].width();
    let height = draft.len().min(rows / 3);
    let first = (line + 1).saturating_sub(height);
    let divider = rows - height;
    let mut history = Vec::new();
    if chat.waiting {
        history.push(('…', ""));
    }
    'messages: for (mark, message) in chat.messages.iter().rev() {
        for (row, paragraph) in message
            .split('\n')
            .collect::<Vec<_>>()
            .into_iter()
            .enumerate()
            .rev()
        {
            for (index, text) in wrap(paragraph, width).into_iter().enumerate().rev() {
                if history.len() >= divider - 1 {
                    break 'messages;
                }
                history.push((if row == 0 && index == 0 { *mark } else { ' ' }, text));
            }
        }
    }
    let status = crate::chat::clean(chat.status.as_deref().unwrap_or("LLM belum terhubung."));
    if history.len() < divider - 1 && cols >= 10 {
        let label = wrap(status.lines().next().unwrap_or_default(), cols - 8)[0];
        write!(
            frame,
            "\x1b[{};2H\x1b[1;36mnexi\x1b[0m  {label}",
            divider - history.len() - 1
        )
        .unwrap();
    }
    for (i, (mark, text)) in history.iter().enumerate() {
        write!(
            frame,
            "\x1b[{};2H\x1b[36m{mark}\x1b[0m {text}",
            divider - i - 1
        )
        .unwrap();
    }

    write!(
        frame,
        "\x1b[{divider};2H\x1b[2m{}\x1b[0m",
        "─".repeat(cols - 2)
    )
    .unwrap();
    for (i, text) in draft[first..first + height].iter().enumerate() {
        let prefix = if i == 0 {
            "\x1b[1;36m❯\x1b[0m "
        } else {
            "  "
        };
        write!(frame, "\x1b[{};2H{prefix}{text}", divider + i + 1).unwrap();
    }
    if chat.draft.is_empty() && width >= 15 {
        frame.push_str("\x1b[2mTulis pesan...\x1b[0m");
    }
    write!(
        frame,
        "\x1b[{};{column}H\x1b[?25h",
        divider + 1 + line - first
    )
    .unwrap();
    frame
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wraps_by_cells() {
        assert_eq!(wrap("abc界d", 4), ["abc", "界d"]);
    }

    #[test]
    fn cursor_wraps_and_moves_back() {
        let mut chat = Chat::default();
        chat.input(b"abcd");
        assert!(render(&chat, (8, 6)).ends_with("\x1b[6;4H\x1b[?25h"));
        chat.input(b"\x1b[D");
        assert!(render(&chat, (8, 6)).ends_with("\x1b[5;7H\x1b[?25h"));
    }
}
