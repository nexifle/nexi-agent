use crate::chat::{Chat, Scroll, clean, draft_rows, wrap};
use std::fmt::Write;
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

const BASE: &str = "\x1b[48;2;18;14;12;38;2;229;218;205m";
const USER: &str = "\x1b[48;2;57;43;35;38;2;236;221;202m";
const COMPOSER: &str = "\x1b[48;2;42;33;28;38;2;236;223;208m";
const ACCENT: &str = "\x1b[38;2;209;174;141m";
const MUTED: &str = "\x1b[38;2;169;148;131m";
const RESET: &str = "\x1b[0m";

// Build the footer only when the session data or terminal dimensions change.
fn footer(frame: &mut String, chat: &Chat, cols: usize, rows: usize) -> usize {
    if rows < 8 || cols < 28 {
        return 0;
    }
    let width = cols - 4;
    let usage = chat.usage;
    let mut items = Vec::new();
    if let Some(effort) = chat
        .effort
        .as_deref()
        .or(chat.status.as_ref().map(|_| "default"))
    {
        items.push(format!("thinking {}", compact(effort, 12)));
    }
    if let (Some(n), Some(window)) = (usage.total, chat.context_window) {
        items.push(format!("ctx {:.1}%", 100.0 * n as f64 / window as f64));
    }
    for (label, value) in [
        ("in", usage.input),
        ("out", usage.output),
        ("total", usage.total),
    ] {
        if let Some(value) = value {
            items.push(format!("{label} {value}"));
        }
    }
    if let Some(rate) = usage.cache_rate() {
        items.push(format!("cache {rate:.1}%"));
    }

    let model = compact(chat.status.as_deref().unwrap_or("local"), width);
    let mut used = model.width();
    let mut lines = vec![format!("{ACCENT}{model}{MUTED}")];
    for item in items {
        let item = compact(&item, width);
        if used + 3 + item.width() > width {
            lines.push(String::new());
            used = 0;
        }
        let line = lines.last_mut().unwrap();
        if used > 0 {
            line.push_str(" · ");
            used += 3;
        }
        line.push_str(&item);
        used += item.width();
    }

    // Give the project directory the free space at the right edge.
    let max_lines = rows - rows / 3 - 2 - 2 * usize::from(rows >= 12);
    if !chat.workdir.is_empty() {
        let mut room = width.saturating_sub(used + 3);
        if room < 12.min(chat.workdir.width()) && lines.len() < max_lines {
            lines.push(String::new());
            used = 0;
            room = width;
        }
        if room > 0 {
            let path = compact(&chat.workdir, room);
            let gap = width - used - path.width();
            write!(lines.last_mut().unwrap(), "{:gap$}{path}", "").unwrap();
        }
    }
    lines.truncate(max_lines);
    for (i, line) in lines.iter().enumerate() {
        write!(
            frame,
            "\x1b[{};1H{BASE}\x1b[K  {MUTED}{line}{RESET}",
            rows - lines.len() + i + 1
        )
        .unwrap();
    }
    lines.len()
}

fn compact(text: &str, limit: usize) -> String {
    let text = clean(text).replace('\n', " ");
    if text.width() <= limit {
        return text;
    }
    if limit == 0 {
        return String::new();
    }
    let mut start = text.len();
    let mut used = 1;
    for (i, part) in text.grapheme_indices(true).rev() {
        used += part.width();
        if used > limit {
            break;
        }
        start = i;
    }
    format!("…{}", &text[start..])
}

#[derive(Default)]
struct History {
    width: usize,
    padded: bool,
    // Largest unwrapped paragraph. Wider terminals can reuse the same offsets.
    max_width: usize,
    indexed: usize,
    // Each message already implies one line. Only continuations need offsets.
    extra: Vec<(usize, usize)>,
    // None follows the live end. Otherwise keep the first visible line pinned.
    top: Option<usize>,
    grab: Option<(bool, usize)>,
}

impl History {
    // Continuation k of the index occupies visual row message_id + k + 1.
    fn start(&self, row: usize) -> (usize, usize) {
        let (mut lo, mut hi) = (0, self.extra.len());
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            let (id, offset) = self.extra[mid];
            match (id + mid + 1).cmp(&row) {
                std::cmp::Ordering::Equal => return (id, offset),
                std::cmp::Ordering::Less => lo = mid + 1,
                std::cmp::Ordering::Greater => hi = mid,
            }
        }
        (row - lo, 0)
    }

    fn update(&mut self, chat: &Chat, width: usize, padded: bool) {
        let mut anchor = None;
        if self.padded != padded || (self.width != width && self.width.min(width) < self.max_width)
        {
            anchor = self.top.map(|i| self.start(i));
            if let Some((id, offset)) = &mut anchor
                && self.padded != padded
                && chat.messages[*id].0 == '›'
            {
                *offset = if padded {
                    *offset + 1
                } else {
                    offset.saturating_sub(1)
                };
            }
            self.extra.clear();
            self.indexed = 0;
            self.max_width = 0;
        }
        self.width = width;
        self.padded = padded;
        for (id, (mark, text)) in chat.messages.iter().enumerate().skip(self.indexed) {
            // Index user bubbles as if surrounded by newlines, without copying the text.
            if padded && *mark == '›' {
                self.max_width = self.max_width.max(text.len() + 3);
                wrap(text, width - 3, |start| self.extra.push((id, start + 1)));
                self.extra.push((id, text.len() + 2));
                continue;
            }
            if text.len() <= width && text.is_ascii() && !text.contains('\n') {
                self.max_width = self.max_width.max(text.len());
                continue;
            }
            self.max_width = self.max_width.max(text.len());
            wrap(text, width, |start| {
                if start > 0 {
                    self.extra.push((id, start));
                }
            });
        }
        self.indexed = chat.messages.len();
        if let Some(anchor) = anchor {
            self.top = Some(anchor.0 + self.extra.partition_point(|&line| line <= anchor));
        }
    }
    fn position(
        &mut self,
        chat: &mut Chat,
        height: usize,
        draft_area: std::ops::Range<usize>,
    ) -> (usize, usize) {
        let total = self.indexed + self.extra.len() + usize::from(chat.waiting);
        let max = total.saturating_sub(height);
        let mut top = self.top.unwrap_or(max).min(max);
        let composer = &mut chat.composer;
        for action in chat.scroll.drain(..) {
            match action {
                Scroll::Wheel { row, delta } if draft_area.contains(&row) => {
                    composer.top = composer
                        .top
                        .saturating_add_signed(delta)
                        .min(composer.max_top);
                    composer.manual = true;
                    continue;
                }
                Scroll::Press { col, row } => {
                    self.grab = None;
                    if col != self.width + 4 {
                        continue;
                    }
                    let in_draft = draft_area.contains(&row);
                    let (pos, len, limit, y) = if in_draft {
                        (
                            composer.top,
                            draft_area.len(),
                            composer.max_top,
                            row - draft_area.start,
                        )
                    } else if row < height {
                        (top, height, max, row)
                    } else {
                        continue;
                    };
                    if limit == 0 {
                        continue;
                    }
                    let bar = thumb(pos, len + limit, len);
                    let inside = bar.contains(&y);
                    let offset = if inside { y - bar.start } else { bar.len() / 2 };
                    self.grab = Some((in_draft, offset));
                    if inside {
                        continue;
                    }
                }
                Scroll::Release => self.grab = None,
                _ => {}
            }
            top = match action {
                Scroll::Lines(n) | Scroll::Wheel { delta: n, .. } => top.saturating_add_signed(n),
                Scroll::Page(n) => top.saturating_add_signed(n * (height - 1).max(1) as isize),
                Scroll::Top => 0,
                Scroll::Bottom => max,
                Scroll::Release => continue,
                Scroll::Press { row, .. } | Scroll::Drag(row) => {
                    let Some((in_draft, offset)) = self.grab else {
                        continue;
                    };
                    if in_draft {
                        let len = draft_area.len();
                        let size = thumb(0, composer.max_top + len, len).len();
                        composer.top = scroll_target(
                            row.saturating_sub(draft_area.start),
                            offset,
                            len,
                            size,
                            composer.max_top,
                        );
                        composer.manual = true;
                        continue;
                    }
                    scroll_target(row, offset, height, thumb(top, total, height).len(), max)
                }
            }
            .min(max);
        }

        self.top = (top < max).then_some(top);
        (top, total)
    }

    fn line<'a>(&self, chat: &'a Chat, i: usize) -> (char, &'a str) {
        let (id, start) = self.start(i);
        let Some((mark, text)) = chat.messages.get(id) else {
            return ('…', "");
        };
        let end = match self.extra.get(i - id) {
            Some(&(next, offset)) if next == id => offset,
            _ => text.len(),
        };
        if self.padded && *mark == '›' {
            if start == 0 || start == text.len() + 2 {
                return (' ', "");
            }
            let end = (end - 1).min(text.len());
            return (
                if start == 1 { *mark } else { ' ' },
                text[start - 1..end].trim_end_matches('\n'),
            );
        }
        (
            if start == 0 { *mark } else { ' ' },
            text[start..end].trim_end_matches('\n'),
        )
    }
}

fn scroll_target(row: usize, offset: usize, height: usize, size: usize, max: usize) -> usize {
    let travel = height.saturating_sub(size);
    if travel == 0 {
        return 0;
    }
    (row.saturating_sub(offset).min(travel) * max + travel / 2) / travel
}

fn thumb(top: usize, total: usize, height: usize) -> std::ops::Range<usize> {
    if total <= height {
        return 0..0;
    }
    let size = (height * height / total).max(1);
    let start = (height - size) * top / (total - height);
    start..start + size
}
#[derive(Clone, Copy, Default, PartialEq)]
struct Viewport {
    top: usize,
    total: usize,
    height: usize,
    waiting: bool,
}

impl Viewport {
    fn draw(self, previous: Self, cols: usize, history: &History, chat: &Chat, frame: &mut String) {
        let Self {
            top, total, height, ..
        } = self;
        let blank = height.saturating_sub(total);
        let bar = thumb(top, total, height);
        let old_bar = thumb(previous.top, previous.total, previous.height);
        // Scroll only the chat region. Retained rows need at most a scrollbar correction.
        let delta = top as isize - previous.top as isize;
        let shift = previous.height == height
            && previous.total == total
            && previous.waiting == self.waiting
            && delta != 0
            && delta.unsigned_abs() < height;
        if shift {
            let op = if delta > 0 { 'S' } else { 'T' };
            write!(
                frame,
                "\x1b[1;{height}r\x1b[{}{op}\x1b[r",
                delta.unsigned_abs()
            )
            .unwrap();
        }
        for row in 0..height {
            let old = row.wrapping_add_signed(delta);
            if shift && old < height {
                if old_bar.contains(&old) == bar.contains(&row) {
                    continue;
                }
                write!(frame, "\x1b[{};{cols}H", row + 1).unwrap();
            } else {
                write!(frame, "\x1b[{};1H{BASE}\x1b[K", row + 1).unwrap();
                if row < blank {
                    continue;
                }
                let index = top + row - blank;
                let (mark, text) = history.line(chat, index);
                let user =
                    mark == '›' || (mark == ' ' && chat.messages[history.start(index).0].0 == '›');
                if user {
                    let inset = if history.padded { "  " } else { " " };
                    write!(frame, "{USER}\x1b[K{inset}{mark} {text}{RESET}").unwrap();
                } else {
                    let color = if mark == '!' {
                        "\x1b[38;2;219;150;129m"
                    } else {
                        ACCENT
                    };
                    write!(frame, " {color}{mark}{BASE} {text}").unwrap();
                }
                if bar.is_empty() {
                    continue;
                }
                write!(frame, "\x1b[{cols}G").unwrap();
            }
            frame.push_str(BASE);
            frame.push_str(if bar.contains(&row) {
                "\x1b[38;2;178;148;121m┃\x1b[0m"
            } else {
                "\x1b[38;2;81;64;53m│\x1b[0m"
            });
        }
    }
}

#[derive(Default)]
pub struct Renderer {
    history: History,
    frame: String,
    draft: Vec<usize>,
    size: (usize, usize),
    viewport: Viewport,
    usage: crate::usage::Usage,
    footer_lines: usize,
    hidden: (usize, usize),
    effort: Option<String>,
}

fn composer_limit(rows: usize) -> usize {
    match rows {
        0..=5 => 1,
        6..=11 => 2,
        12..=19 => 3,
        _ => rows * 2 / 5,
    }
}

impl Renderer {
    pub fn render(&mut self, chat: &mut Chat, size: (usize, usize)) -> &str {
        let (cols, rows) = size;
        let frame = &mut self.frame;
        frame.clear();
        let resized = self.size != size;
        self.size = size;
        frame.push_str("\x1b[?25l");
        if resized {
            frame.push_str(BASE);
            frame.push_str("\x1b[H\x1b[2J");
            frame.push_str(RESET);
        }
        if cols < 8 || rows < 3 {
            return frame;
        }
        let width = cols - 4;
        let draft = &mut self.draft;
        chat.composer.width = width;
        draft_rows(&chat.draft, width, draft);
        let line = draft.partition_point(|&start| start <= chat.cursor) - 1;
        let column = 4 + chat.draft[draft[line]..chat.cursor].width();
        let height = draft.len().min(composer_limit(rows));
        let old_lines = self.footer_lines;
        if resized || self.usage != chat.usage || self.effort != chat.effort {
            self.footer_lines = footer(frame, chat, cols, rows);
            self.usage = chat.usage;
            self.effort.clone_from(&chat.effort);
        }
        let pad = usize::from(rows >= 12);
        let divider = rows - self.footer_lines - height - pad;
        let composer = &mut chat.composer;
        composer.area = divider..divider + height;
        composer.padding = pad;
        composer.max_top = draft.len() - height;
        composer.top = composer.top.min(composer.max_top);
        if resized {
            composer.manual = false;
        }
        if !composer.manual {
            composer.top = composer.top.clamp((line + 1).saturating_sub(height), line);
        }
        let visible = divider - 1 - pad;
        let layout_changed =
            resized || old_lines != self.footer_lines || self.viewport.height != visible;
        self.history.update(chat, width, rows >= 8 && cols >= 10);
        let (top, total) = self
            .history
            .position(chat, visible, divider..divider + height);
        let first = chat.composer.top;
        let bar = thumb(first, draft.len(), height);
        let viewport = Viewport {
            top,
            total,
            height: visible,
            waiting: chat.waiting,
        };
        if resized || self.viewport != viewport {
            let previous = if resized {
                Viewport::default()
            } else {
                self.viewport
            };
            viewport.draw(previous, cols, &self.history, chat, frame);
            self.viewport = viewport;
        }
        if layout_changed && pad > 0 {
            write!(frame, "\x1b[{};1H{BASE}\x1b[K{RESET}", visible + 1).unwrap();
        }
        let hidden = (first, chat.composer.max_top - first);
        if layout_changed || self.hidden != hidden {
            self.hidden = hidden;
            if pad > 0 {
                for (row, arrow, count) in [
                    (divider, '↑', hidden.0),
                    (divider + height + 1, '↓', hidden.1),
                ] {
                    write!(frame, "\x1b[{row};1H{COMPOSER}\x1b[K").unwrap();
                    if count > 0 {
                        let label = if cols >= 20 {
                            format!("{arrow} {count} baris")
                        } else {
                            format!("{arrow}{count}")
                        };
                        let col = cols.saturating_sub(label.width() + 1).max(1);
                        write!(frame, "\x1b[{col}G{MUTED}{label}").unwrap();
                    }
                    frame.push_str(RESET);
                }
            } else {
                write!(frame, "\x1b[{};1H{BASE}\x1b[K", visible + 1).unwrap();
                if hidden != (0, 0) {
                    let label = format!("↑{} ↓{}", hidden.0, hidden.1);
                    if label.width() < cols {
                        write!(frame, "{MUTED} {label}").unwrap();
                    }
                }
                frame.push_str(RESET);
            }
        }
        for i in first..first + height {
            let end = draft.get(i + 1).copied().unwrap_or(chat.draft.len());
            write!(frame, "\x1b[{};1H{COMPOSER}\x1b[K", divider + 1 + i - first).unwrap();
            if i == first {
                write!(frame, " {ACCENT}❯ \x1b[38;2;236;223;208m").unwrap();
            } else {
                frame.push_str("   ");
            }
            if chat.draft.is_empty() && width >= 15 {
                frame.push_str("\x1b[38;2;171;151;133mTulis pesan…");
            } else {
                frame.push_str(chat.draft[draft[i]..end].trim_end_matches('\n'));
            }
            if !bar.is_empty() {
                let glyph = if bar.contains(&(i - first)) {
                    "┃"
                } else {
                    "│"
                };
                write!(frame, "\x1b[{cols}G{MUTED}{glyph}").unwrap();
            }
            frame.push_str(RESET);
        }
        if !(first..first + height).contains(&line) {
            return frame;
        }
        write!(
            frame,
            "\x1b[{};{column}H\x1b[?25h",
            divider + 1 + line - first
        )
        .unwrap();
        frame
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn page_keys_move_in_overflowing_composer_and_leave_history_alone() {
        let mut chat = Chat::default();
        let mut r = Renderer::default();
        chat.input(b"aa\nbb\ncc\ndd\nee\nff");
        r.render(&mut chat, (60, 16));
        chat.input(b"\x1b[5;129~");
        assert_eq!(chat.cursor, 11);
        r.render(&mut chat, (60, 16));
        chat.input(b"\x1b[57354u");
        assert_eq!(chat.cursor, 5);
        chat.input(b"\x1b[6~\x1b[57355u");
        assert_eq!(chat.cursor, chat.draft.len());
        assert!(chat.scroll.is_empty());
        chat.input(b"\x1b[5;5~\x1b[6;5~");
        assert_eq!(chat.scroll, [Scroll::Page(-1), Scroll::Page(1)]);
    }
    #[test]
    fn composer_grows_with_terminal_height_before_scrolling() {
        let mut chat = Chat::default();
        let mut r = Renderer::default();
        chat.input(format!("\x1b[200~{}last\x1b[201~", "line\n".repeat(19)).as_bytes());
        for (rows, height) in [(43, 17), (60, 20), (24, 9)] {
            r.render(&mut chat, (191, rows));
            assert_eq!(chat.composer.area.len(), height);
            assert_eq!(r.hidden, (20 - height, 0));
        }
    }

    #[test]
    fn composer_hidden_counts_and_click_after_scrolling() {
        let mut chat = Chat::default();
        let mut r = Renderer::default();
        chat.input(b"one\ntwo\nthree\nfour\nfive\nsix\nseven\neight");
        let size = (60, 16);
        assert!(r.render(&mut chat, size).contains("↑ 5 baris"));
        chat.input(b"\x1b[<64;5;13M");
        let frame = r.render(&mut chat, size);
        assert!(frame.contains("↑ 2 baris") && frame.contains("↓ 3 baris"));
        chat.input(b"\x1b[<0;5;13M\x1b[<0;5;13mX");
        assert!(chat.draft.contains("fXour"));
        assert!(r.render(&mut chat, size).ends_with("\x1b[13;6H\x1b[?25h"));
        chat.input(b"\x1b[1;129A\x1b[1;129C\x1b[1;129B\x1b[1;129D");
        assert_eq!(chat.cursor, "one\ntwo\nthree\nfX".len());
        chat.input(b"\r");
        let frame = r.render(&mut chat, size);
        assert!(!frame.contains("baris"));
        assert_eq!(r.hidden, (0, 0));
    }
    #[test]
    fn composer_arrow_variants() {
        for left in [
            "\x1b[D",
            "\x1bOD",
            "\x1b[1;129D",
            "\x1b[1;129:2D",
            "\x1b[57350;129u",
        ] {
            let mut chat = Chat::default();
            chat.input(b"abcd");
            chat.input(left.as_bytes());
            assert_eq!(chat.cursor, 3, "{left:?}");
        }
    }

    #[test]
    fn composer_click_scrolled_text_and_type() {
        let mut chat = Chat::default();
        let mut r = Renderer::default();
        chat.input("a\nb\nc\nd\ne\n界ab".as_bytes());
        r.render(&mut chat, (80, 24));
        chat.input(b"\x1b[<0;6;22M\x1b[<0;6;22mX");
        r.render(&mut chat, (80, 24));
        assert!(chat.draft.ends_with("界Xab"), "{}", chat.draft);
    }
    #[test]
    fn multiline_input_and_submission_preserve_indentation() {
        for key in [
            "\n",
            "\x1b[13;2u",
            "\x1b[27;2;13~",
            "\x1b[106;5u",
            "\x1b[27;5;106~",
        ] {
            let mut chat = Chat::default();
            chat.status = Some("test".into());
            let mut r = Renderer::default();
            for byte in format!("  hello{key}{key}  世界").bytes() {
                assert!(chat.input(&[byte]));
            }
            assert!(chat.messages.is_empty());
            let frame = r.render(&mut chat, (50, 24));
            assert!(!frame.contains('\n'));
            chat.input(b"\r");
            assert_eq!(chat.submission.as_deref(), Some("  hello\n\n  世界"));
            assert_eq!(chat.messages.len(), 1);
            let frame = r.render(&mut chat, (50, 24));
            assert!(!frame.contains('\n'));
            assert_eq!(r.history.line(&chat, 2).1, "");
            assert_eq!(r.history.line(&chat, 3).1, "  世界");
            assert!(chat.draft.is_empty());
        }
    }

    #[test]
    fn composer_scroll_follows_edits_and_resize() {
        let mut chat = Chat::default();
        let mut r = Renderer::default();
        chat.input(b"1\n2\n3\n4\n5\n6\n7\n8\n9\n10\n11\n12");
        let size = (80, 24);
        r.render(&mut chat, size);
        assert_eq!(chat.composer.top, 3);
        chat.input(b"\x1b[<64;3;20M");
        assert!(!r.render(&mut chat, size).contains("\x1b[?25h"));
        assert_eq!(chat.composer.top, 0);
        assert_eq!(r.viewport.top, 0);
        chat.input(b"x");
        r.render(&mut chat, size);
        assert_eq!(chat.composer.top, 3);
        chat.input(b"\x1b[<0;80;22M\x1b[<32;78;18M\x1b[<0;78;18m");
        r.render(&mut chat, size);
        assert_eq!(chat.composer.top, 0);
        r.render(&mut chat, (80, 40));
        assert_eq!(chat.composer.max_top, 0);
        r.render(&mut chat, (80, 12));
        assert_eq!(chat.composer.top, 9);
        chat.input(b"\x1b[A\x1b[A\x1b[A");
        r.render(&mut chat, (80, 12));
        assert_eq!(chat.composer.top, 8);
    }

    #[test]
    fn moves_by_display_columns_and_handles_soft_wraps() {
        let mut r = Renderer::default();
        let mut chat = Chat::default();
        r.render(&mut chat, (10, 14));
        chat.input("界z\n\nabc\x1b[A\x1b[A".as_bytes());
        assert_eq!(chat.cursor, "界z".len());
        chat.input(b"\x1b[B\x1b[B");
        assert_eq!(chat.cursor, chat.draft.len());
        chat.input(b"\rabcdefgh\x1b[A");
        assert_eq!(chat.cursor, 2);
        chat.input(b"\x1b[B");
        assert_eq!(chat.cursor, 8);
    }
    #[test]
    fn bubble_padding_wraps_once_and_leaves_original_message_intact() {
        let mut chat = Chat::default();
        chat.input("abc界d\r".as_bytes());
        let mut r = Renderer::default();
        let frame = r.render(&mut chat, (11, 12));
        assert_eq!(frame.matches(USER).count(), 4);
        assert!(frame.contains("  › abc"));
        assert_eq!(r.history.line(&chat, 0), (' ', ""));
        assert_eq!(r.history.line(&chat, 2), (' ', "界d"));
        assert_eq!(r.history.line(&chat, 3), (' ', ""));
        r.render(&mut chat, (80, 12));
        assert_eq!(r.viewport.total, 3);
        assert_eq!(chat.messages[0].1, "abc界d");
    }
    #[test]
    fn footer_wraps_whole_fields_and_preserves_reported_zeroes() {
        let mut chat = Chat::default();
        chat.status = Some("cloud/model".into());
        chat.workdir = "~/project".into();
        let mut frame = String::new();
        assert_eq!(footer(&mut frame, &chat, 80, 24), 1);
        assert!(!frame.contains("ctx ") && !frame.contains("cache ") && !frame.contains("total "));
        chat.usage.input = Some(100);
        chat.usage.output = Some(0);
        chat.usage.cached = Some(0);
        frame.clear();
        assert_eq!(footer(&mut frame, &chat, 100, 24), 1);
        assert!(frame.contains("in 100 · out 0 · cache 0.0%"));
        assert!(!frame.contains("total "));
        frame.clear();
        assert!(footer(&mut frame, &chat, 36, 24) > 1);
        assert!(frame.contains("cache 0.0%"));
    }

    #[test]
    fn grabs_thumb_and_releases_outside_track() {
        let mut chat = Chat::default();
        let mut r = Renderer::default();
        for _ in 0..8 {
            chat.input(b"line\r");
        }
        let size = (80, 17);
        r.render(&mut chat, size);
        assert_eq!(r.viewport.top, 12);
        chat.input(b"\x1b[<0;80;9M\x1b[<32;73;3M");
        r.render(&mut chat, size);
        assert_eq!(r.viewport.top, 0);
        chat.input(b"\x1b[<0;73;3m\x1b[<32;80;12M");
        r.render(&mut chat, size);
        assert_eq!(r.viewport.top, 0);
        chat.input(b"\x1b[<0;80;12M");
        r.render(&mut chat, size);
        assert_eq!(r.viewport.top, 12);
        assert!(chat.draft.is_empty());
    }

    #[test]
    fn footer_reports_last_usage_and_escapes_terminal_controls() {
        let mut chat = Chat::default();
        chat.status = Some("cloud/model".into());
        chat.workdir = "/test/\x1b[2Jdir".into();
        chat.context_window = Some(2000);
        let mut r = Renderer::default();
        chat.input(b"user\r");
        let frame = r.render(&mut chat, (100, 20));
        assert!(frame.contains(USER) && frame.contains(COMPOSER));
        assert!(!frame.contains("cache") && !frame.contains("—"));
        chat.finish(Ok(crate::usage::Reply {
            text: "hello".into(),
            effort: Some("high".into()),
            usage: crate::usage::Usage {
                input: Some(400),
                output: Some(100),
                total: Some(500),
                cached: Some(80),
            },
        }));
        let frame = r.render(&mut chat, (100, 20));
        for part in [
            "ctx 25.0%",
            "in 400",
            "out 100",
            "total 500",
            "cache 20.0%",
            "thinking high",
            "cloud/model",
            "dir",
        ] {
            assert!(frame.contains(part), "{part}");
        }
        assert!(!frame.contains("\x1b[2J"));
    }
    #[test]
    fn sparse_offsets_across_messages() {
        let mut chat = Chat::default();
        let mut history = History::default();
        for msg in ["abc", "12345", "x", "y\n", "z"] {
            chat.messages.push(('›', msg.into()));
            history.update(&chat, 4, false);
        }
        assert_eq!(history.extra, [(1, 4), (3, 2)]);
        let expected = ["abc", "1234", "5", "x", "y", "", "z"];
        for (i, text) in expected.into_iter().enumerate() {
            assert_eq!(history.line(&chat, i).1, text);
        }
        history.top = Some(5);
        history.update(&chat, 10, false);
        assert_eq!(history.top, Some(4));
        assert_eq!(history.line(&chat, 5).1, "z");
    }

    #[test]
    fn wraps_by_cells_and_preserves_empty_lines() {
        let mut chat = Chat::default();
        chat.messages.push(('●', "abc界d\n\n12345".into()));
        let mut history = History::default();
        history.update(&chat, 4, false);
        let lines: Vec<_> = (0..history.indexed + history.extra.len())
            .map(|i| history.line(&chat, i))
            .collect();
        assert_eq!(
            lines,
            [
                ('●', "abc"),
                (' ', "界d"),
                (' ', ""),
                (' ', "1234"),
                (' ', "5")
            ]
        );
    }

    #[test]
    fn cursor_wraps_and_moves_back() {
        let mut chat = Chat::default();
        let mut renderer = Renderer::default();
        chat.input(b"abcd");
        assert!(
            renderer
                .render(&mut chat, (8, 6))
                .ends_with("\x1b[6;4H\x1b[?25h")
        );
        chat.input(b"\x1b[D");
        assert!(
            renderer
                .render(&mut chat, (8, 6))
                .ends_with("\x1b[5;7H\x1b[?25h")
        );
    }

    #[test]
    fn scroll_with_keyboard_and_split_mouse_events() {
        let mut chat = Chat::default();
        let mut r = Renderer::default();
        chat.input(b"1\r2\r3\r4\r5\r6\r7\r8\rdraft");
        let size = (30, 6);
        assert!(r.render(&mut chat, size).contains('┃'));
        assert_eq!(r.viewport.top, 4);
        chat.input(b"\x1b[<64;1");
        chat.input(b"2;3M");
        assert!(r.render(&mut chat, size).contains("\x1b[3T"));
        assert_eq!(r.viewport.top, 1);
        chat.input(b"\x1b[5~");
        r.render(&mut chat, size);
        assert_eq!(r.viewport.top, 0);
        chat.input(b"\x1b[6~");
        r.render(&mut chat, size);
        assert_eq!(r.viewport.top, 3);
        chat.input(b"\x1b[<65;12;3M");
        r.render(&mut chat, size);
        assert_eq!(r.history.top, None);
        assert_eq!(chat.draft, "draft");
    }

    #[test]
    fn anchors_on_reflow_and_reply_then_follows_on_submit() {
        let mut chat = Chat::default();
        let mut r = Renderer::default();
        chat.input(b"abcdefghi\rsecond\rthird\rlast\r\x1b[1;5H\x1b[B");
        r.render(&mut chat, (8, 5));
        assert_eq!(r.viewport.top, 1);
        chat.finish(Ok(crate::usage::Reply {
            text: "another".into(),
            usage: Default::default(),
            effort: None,
        }));
        r.render(&mut chat, (8, 5));
        assert_eq!(r.viewport.top, 1);
        r.render(&mut chat, (10, 5));
        assert_eq!(r.viewport.top, 0);
        chat.input(b"new\r");
        r.render(&mut chat, (10, 5));
        assert_eq!(r.history.top, None);
    }

    #[test]
    fn typing_skips_history_and_one_line_reply_replaces_wait_marker() {
        let mut chat = Chat::default();
        chat.status = Some("test".into());
        let mut r = Renderer::default();
        chat.input(b"hello\r");
        assert!(r.render(&mut chat, (30, 6)).contains('…'));
        chat.finish(Ok(crate::usage::Reply {
            text: "reply".into(),
            usage: Default::default(),
            effort: None,
        }));
        assert!(r.render(&mut chat, (30, 6)).contains("reply"));
        chat.input(b"x");
        let frame = r.render(&mut chat, (30, 6));
        assert!(!frame.contains("reply") && !frame.contains("\x1b[2J"));
    }

    #[test]
    fn bar_tracks_edges_and_hides_when_content_fits() {
        assert!(thumb(0, 4, 4).is_empty());
        assert_eq!(thumb(0, 8, 4), 0..2);
        assert_eq!(thumb(4, 8, 4), 2..4);
        assert_eq!(thumb(999, 1000, 1), 0..1);
    }
}
