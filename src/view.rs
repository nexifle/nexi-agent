use crate::chat::{Chat, Scroll, clean};
use std::fmt::Write;
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

// Report byte offsets so wrapped lines can borrow the original message.
fn wrap(text: &str, width: usize, mut start: impl FnMut(usize)) {
    start(0);
    if text.is_ascii() {
        for i in (width..text.len()).step_by(width) {
            start(i);
        }
        return;
    }
    let mut used = 0;
    for (i, cluster) in text.grapheme_indices(true) {
        let cells = cluster.width();
        if used > 0 && used + cells > width {
            start(i);
            used = 0;
        }
        used += cells;
    }
}

#[derive(Default)]
struct History {
    width: usize,
    // Largest unwrapped paragraph. Wider terminals can reuse the same offsets.
    max_width: usize,
    indexed: usize,
    // Each message already implies one line. Only continuations need offsets.
    extra: Vec<(usize, usize)>,
    // None follows the live end. Otherwise keep the first visible line pinned.
    top: Option<usize>,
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

    fn update(&mut self, chat: &Chat, width: usize) {
        let mut anchor = None;
        if self.width != width && self.width.min(width) < self.max_width {
            anchor = self.top.map(|i| self.start(i));
            self.extra.clear();
            self.indexed = 0;
            self.max_width = 0;
        }
        self.width = width;
        for (id, (_, text)) in chat.messages.iter().enumerate().skip(self.indexed) {
            if text.len() <= width && text.is_ascii() && !text.contains('\n') {
                self.max_width = self.max_width.max(text.len());
                continue;
            }
            let mut offset = 0;
            for paragraph in text.split('\n') {
                self.max_width = self.max_width.max(paragraph.len());
                wrap(paragraph, width, |start| {
                    if offset + start > 0 {
                        self.extra.push((id, offset + start));
                    }
                });
                offset += paragraph.len() + 1;
            }
        }
        self.indexed = chat.messages.len();
        if let Some(anchor) = anchor {
            self.top = Some(anchor.0 + self.extra.partition_point(|&line| line <= anchor));
        }
    }

    fn position(&mut self, chat: &mut Chat, height: usize) -> (usize, usize) {
        let total = self.indexed + self.extra.len() + usize::from(chat.waiting);
        let max = total.saturating_sub(height);
        let mut top = self.top.unwrap_or(max).min(max);
        for action in chat.scroll.drain(..) {
            top = match action {
                Scroll::Lines(n) => top.saturating_add_signed(n),
                Scroll::Page(n) => top.saturating_add_signed(n * (height - 1).max(1) as isize),
                Scroll::Top => 0,
                Scroll::Bottom => max,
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
        (
            if start == 0 { *mark } else { ' ' },
            text[start..end].trim_end_matches('\n'),
        )
    }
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
                write!(frame, "\x1b[{};1H\x1b[K", row + 1).unwrap();
                if row < blank {
                    if row + 1 == blank && cols >= 10 {
                        let status =
                            clean(chat.status.as_deref().unwrap_or("LLM belum terhubung."));
                        let text = status.lines().next().unwrap_or_default();
                        let mut end = text.len();
                        wrap(text, cols - 8, |i| {
                            if i > 0 {
                                end = end.min(i)
                            }
                        });
                        write!(frame, " \x1b[1;36mnexi\x1b[0m  {}", &text[..end]).unwrap();
                    }
                    continue;
                }
                let (mark, text) = history.line(chat, top + row - blank);
                write!(frame, " \x1b[36m{mark}\x1b[0m {text}").unwrap();
                if bar.is_empty() {
                    continue;
                }
                write!(frame, "\x1b[{cols}G").unwrap();
            }
            frame.push_str(if bar.contains(&row) {
                "\x1b[36m┃\x1b[0m"
            } else {
                "\x1b[2m│\x1b[0m"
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
            frame.push_str("\x1b[H\x1b[2J");
        }
        if cols < 8 || rows < 3 {
            return frame;
        }
        let width = cols - 4;
        let draft = &mut self.draft;
        draft.clear();
        wrap(&chat.draft, width, |i| draft.push(i));
        if chat.draft[*draft.last().unwrap()..].width() == width {
            draft.push(chat.draft.len());
        }
        let line = draft.partition_point(|&start| start <= chat.cursor) - 1;
        let column = 4 + chat.draft[draft[line]..chat.cursor].width();
        let height = draft.len().min(rows / 3);
        let first = (line + 1).saturating_sub(height);
        let divider = rows - height;
        let visible = divider - 1;
        self.history.update(chat, width);
        let (top, total) = self.history.position(chat, visible);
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
            if resized || self.viewport.height != visible {
                write!(
                    frame,
                    "\x1b[{divider};1H\x1b[K \x1b[2m{}\x1b[0m",
                    "─".repeat(cols - 2)
                )
                .unwrap();
            }
            self.viewport = viewport;
        }
        for i in first..first + height {
            let prefix = if i == first {
                " \x1b[1;36m❯\x1b[0m "
            } else {
                "   "
            };
            let end = draft.get(i + 1).copied().unwrap_or(chat.draft.len());
            write!(
                frame,
                "\x1b[{};1H\x1b[K{prefix}{}",
                divider + 1 + i - first,
                &chat.draft[draft[i]..end]
            )
            .unwrap();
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
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn sparse_offsets_across_messages() {
        let mut chat = Chat::default();
        let mut history = History::default();
        for msg in ["abc", "12345", "x", "y\n", "z"] {
            chat.messages.push(('›', msg.into()));
            history.update(&chat, 4);
        }
        assert_eq!(history.extra, [(1, 4), (3, 2)]);
        let expected = ["abc", "1234", "5", "x", "y", "", "z"];
        for (i, text) in expected.into_iter().enumerate() {
            assert_eq!(history.line(&chat, i).1, text);
        }
        history.top = Some(5);
        history.update(&chat, 10);
        assert_eq!(history.top, Some(4));
        assert_eq!(history.line(&chat, 5).1, "z");
    }

    #[test]
    fn wraps_by_cells_and_preserves_empty_lines() {
        let mut chat = Chat::default();
        chat.messages.push(('●', "abc界d\n\n12345".into()));
        let mut history = History::default();
        history.update(&chat, 4);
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
        chat.finish(Ok("another".into()));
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
        chat.finish(Ok("reply".into()));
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
