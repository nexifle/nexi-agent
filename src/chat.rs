use crate::usage::{Reply, Usage};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;
// Report byte offsets so wrapped lines can borrow the original message.
fn wrap_paragraph(text: &str, width: usize, mut start: impl FnMut(usize)) {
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

pub fn wrap(text: &str, width: usize, mut start: impl FnMut(usize)) {
    let mut offset = 0;
    for paragraph in text.split('\n') {
        wrap_paragraph(paragraph, width, |i| start(offset + i));
        offset += paragraph.len() + 1;
    }
}

pub fn draft_rows(text: &str, width: usize, rows: &mut Vec<usize>) {
    rows.clear();
    wrap(text, width, |i| rows.push(i));
    if text[*rows.last().unwrap()..].width() == width {
        rows.push(text.len());
    }
}
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Scroll {
    Lines(isize),
    Wheel { row: usize, delta: isize },
    Page(isize),
    Top,
    Bottom,
    Press { col: usize, row: usize },
    Drag(usize),
    Release,
}
fn arrow(sequence: &[u8]) -> Option<u8> {
    let data = sequence
        .strip_prefix(b"\x1b[")
        .or_else(|| sequence.strip_prefix(b"\x1bO"))?;
    let (&end, params) = data.split_last()?;
    if !matches!(end, b'A'..=b'D' | b'u') {
        return None;
    }
    let mut fields = std::str::from_utf8(params).ok()?.split(';');
    let key = fields.next()?.split(':').next()?;
    let mut flags = fields.next().unwrap_or("1").split(':');
    let modifiers = flags.next()?.parse::<u16>().ok()?.checked_sub(1)? & !(64 | 128);
    if modifiers != 0 || flags.next() == Some("3") {
        return None;
    }
    match (end, key) {
        (b'u', "57350") => Some(b'D'),
        (b'u', "57351") => Some(b'C'),
        (b'u', "57352") => Some(b'A'),
        (b'u', "57353") => Some(b'B'),
        (b'A'..=b'D', "" | "1") => Some(end),
        _ => None,
    }
}

// Normalize Kitty CSI-u and xterm modifyOtherKeys to the same control
// bytes as legacy terminals. Lock state is independent of the shortcut.
fn control_byte(sequence: &[u8]) -> Option<u8> {
    let params = std::str::from_utf8(sequence.strip_prefix(b"\x1b[")?).ok()?;
    let (key, modifiers) = if let Some(params) = params.strip_suffix('u') {
        let mut fields = params.split(';');
        (
            fields.next()?.split(':').next()?,
            fields.next().unwrap_or("1"),
        )
    } else {
        let (mods, key) = params
            .strip_prefix("27;")?
            .strip_suffix('~')?
            .split_once(';')?;
        (key, mods)
    };
    let mut fields = modifiers.split(':');
    let modifiers = fields.next()?.parse::<u16>().ok()?.checked_sub(1)? & !(64 | 128);
    if fields.next() == Some("3") {
        return None;
    } // Key release
    let key = key.parse::<u8>().ok()?;
    match (key, modifiers) {
        (13, 0) => Some(b'\r'),
        (13, 1) | (10, 0) => Some(b'\n'),
        (8 | 127, 0) => Some(127),
        (b'a'..=b'z' | b'A'..=b'Z', 4) => Some(key & 0x1f),
        (3 | 4 | 10, 4) => Some(key),
        _ => None,
    }
}
fn pointer(sequence: &[u8]) -> Option<Scroll> {
    let params = sequence.strip_prefix(b"\x1b[<")?;
    let (&end, params) = params.split_last()?;
    let mut fields = std::str::from_utf8(params).ok()?.split(';');
    let button = fields.next()?;
    let col = fields.next()?.parse::<u16>().ok()? as usize;
    let row = (fields.next()?.parse::<u16>().ok()? as usize).checked_sub(1)?;
    match (end, button) {
        (b'm', _) => Some(Scroll::Release),
        (b'M', "0") => Some(Scroll::Press { col, row }),
        (b'M', "32") => Some(Scroll::Drag(row)),
        (b'M', "64") => Some(Scroll::Wheel { row, delta: -3 }),
        (b'M', "65") => Some(Scroll::Wheel { row, delta: 3 }),
        _ => None,
    }
}

pub fn clean(text: &str) -> String {
    text.replace('\t', "    ")
        .chars()
        .filter(|c| *c == '\n' || !c.is_control())
        .collect()
}
#[derive(Default)]
pub struct Composer {
    pub width: usize,
    pub area: std::ops::Range<usize>,
    pub padding: usize,
    pub top: usize,
    pub max_top: usize,
    pub manual: bool,
    preferred_column: Option<usize>,
}

#[derive(Default)]
pub struct Chat {
    pub messages: Vec<(char, String)>,
    pub scroll: Vec<Scroll>,
    pub status: Option<String>,
    pub effort: Option<String>,
    pub context_window: Option<u64>,
    pub workdir: String,
    pub usage: Usage,
    pub waiting: bool,
    pub submission: Option<String>,
    pub draft: String,
    pub cursor: usize,
    pub composer: Composer,
    pending: Vec<u8>,
}

impl Chat {
    fn newline(&mut self) {
        self.draft.insert(self.cursor, '\n');
        self.cursor += 1;
    }

    fn vertical(&mut self, step: isize) {
        let width = if self.composer.width == 0 {
            usize::MAX
        } else {
            self.composer.width
        };
        let mut rows = Vec::new();
        draft_rows(&self.draft, width, &mut rows);
        if rows.len() == 1 {
            self.scroll.push(Scroll::Lines(step));
            return;
        }
        let current = rows.partition_point(|&i| i <= self.cursor) - 1;
        let target = current.saturating_add_signed(step).min(rows.len() - 1);
        if target == current {
            return;
        }
        let col = *self
            .composer
            .preferred_column
            .get_or_insert_with(|| self.draft[rows[current]..self.cursor].width());
        self.move_to_cell(&rows, target, col);
    }

    fn move_to_cell(&mut self, rows: &[usize], target: usize, col: usize) {
        let start = rows[target];
        let end = rows.get(target + 1).copied().unwrap_or(self.draft.len());
        let mut used = 0;
        self.cursor = start;
        for g in self.draft[start..end].graphemes(true) {
            if g == "\n"
                || used + g.width() > col
                || Some(&(self.cursor + g.len())) == rows.get(target + 1)
            {
                break;
            }
            used += g.width();
            self.cursor += g.len();
        }
    }

    fn click(&mut self, col: usize, row: usize) {
        let mut rows = Vec::new();
        draft_rows(&self.draft, self.composer.width, &mut rows);
        let row = row.clamp(self.composer.area.start, self.composer.area.end - 1);
        let target = (self.composer.top + row - self.composer.area.start).min(rows.len() - 1);
        self.move_to_cell(&rows, target, col.saturating_sub(4));
        self.composer.manual = false;
        self.composer.preferred_column = None;
    }

    pub fn finish(&mut self, result: anyhow::Result<Reply>) {
        self.waiting = false;
        let (mark, text) = match result {
            Ok(reply) => {
                self.usage = reply.usage;
                self.effort = reply.effort;
                ('●', reply.text)
            }
            Err(error) => ('!', error.to_string()),
        };
        self.messages.push((mark, clean(&text)));
    }
    fn left(&self) -> usize {
        self.draft[..self.cursor]
            .grapheme_indices(true)
            .next_back()
            .map_or(0, |(i, _)| i)
    }

    fn right(&self) -> usize {
        self.cursor
            + self.draft[self.cursor..]
                .graphemes(true)
                .next()
                .map_or(0, str::len)
    }

    fn submit(&mut self) {
        if self.waiting {
            return;
        }
        let message = self.draft.as_str();
        if !message.trim().is_empty() {
            self.messages.push(('›', message.to_owned()));
            self.scroll.push(Scroll::Bottom);
            if self.status.is_some() {
                self.submission = Some(message.to_owned());
                self.waiting = true;
            }
        }
        self.draft.clear();
        self.cursor = 0;
    }

    pub fn expire_escape(&mut self) {
        if self.pending.first() == Some(&27) {
            self.pending.clear();
        }
    }

    // Reads can split both UTF-8 characters and terminal escape sequences.
    pub fn input(&mut self, bytes: &[u8]) -> bool {
        for mut byte in bytes.iter().copied() {
            if byte >= 0x20 && self.pending.first() == Some(&27) {
                self.pending.push(byte);
                if matches!(byte, b'u' | b'~')
                    && let Some(control) = control_byte(&self.pending)
                {
                    self.pending.clear();
                    byte = control;
                } else {
                    let seq = self.pending.as_slice();
                    if let Some(direction) = arrow(seq) {
                        self.composer.manual = false;
                        if matches!(direction, b'C' | b'D') {
                            self.composer.preferred_column = None;
                        }
                        match direction {
                            b'A' => self.vertical(-1),
                            b'B' => self.vertical(1),
                            b'C' => self.cursor = self.right(),
                            _ => self.cursor = self.left(),
                        }
                        self.pending.clear();
                        continue;
                    }
                    if !seq.starts_with(b"\x1b[<") && seq.len() > 2 && (0x40..=0x7e).contains(&byte)
                    {
                        self.composer.manual = false;
                        self.composer.preferred_column = None;
                    }
                    match self.pending.as_slice() {
                        b"\x1b[" | b"\x1bO" => continue,
                        b"\x1b[5~" => self.scroll.push(Scroll::Page(-1)),
                        b"\x1b[6~" => self.scroll.push(Scroll::Page(1)),
                        b"\x1b[1;5H" => self.scroll.push(Scroll::Top),
                        b"\x1b[1;5F" => self.scroll.push(Scroll::Bottom),
                        seq if seq.starts_with(b"\x1b[<") && matches!(byte, b'M' | b'm') => {
                            match pointer(seq) {
                                Some(Scroll::Press { col, row })
                                    if row + self.composer.padding >= self.composer.area.start
                                        && row < self.composer.area.end + self.composer.padding
                                        && col < self.composer.width + 4 =>
                                {
                                    self.click(col, row)
                                }
                                Some(action) => self.scroll.push(action),
                                None => {}
                            }
                        }
                        b"\x1b[H" | b"\x1bOH" => self.cursor = 0,
                        b"\x1b[F" | b"\x1bOF" => self.cursor = self.draft.len(),
                        b"\x1b[3~" => {
                            self.draft.drain(self.cursor..self.right());
                        }
                        _ if self.pending.len() < 32 && (0x20..=0x3f).contains(&byte) => continue,
                        _ => {}
                    }
                    self.pending.clear();
                    continue;
                }
            }
            if matches!(byte, 3 | 4) {
                return false;
            }
            if !matches!(byte, 0x80..=0xbf) {
                self.pending.clear();
            }
            if byte != 27 {
                self.composer.manual = false;
                self.composer.preferred_column = None;
            }
            match byte {
                27 => self.pending.push(byte),
                13 => self.submit(),
                10 => self.newline(),
                8 | 127 => {
                    let start = self.left();
                    self.draft.drain(start..self.cursor);
                    self.cursor = start;
                }
                1 => self.cursor = 0,
                5 => self.cursor = self.draft.len(),
                0..=31 => {}
                _ => {
                    self.pending.push(byte);
                    match std::str::from_utf8(&self.pending) {
                        Ok(s) => {
                            if !s.contains(char::is_control) {
                                self.draft.insert_str(self.cursor, s);
                                self.cursor += s.len();
                            }
                        }
                        Err(e) if e.error_len().is_none() => continue,
                        Err(_) => {}
                    }
                    self.pending.clear();
                }
            }
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn extended_exit_keys() {
        for seq in [
            "\x1b[99;5u",
            "\x1b[99;133u",
            "\x1b[27;5;99~",
            "\x1b[99;5:1u",
            "\x1b[99;197u",
            "\x1b[100;133u",
            "\x03",
        ] {
            assert!(!Chat::default().input(seq.as_bytes()), "{seq:?}");
            let mut chat = Chat::default();
            assert!(!seq.bytes().all(|b| chat.input(&[b])));
        }
    }

    #[test]
    fn extended_newlines() {
        for seq in [
            "\x1b[106;5u",
            "\x1b[106;133u",
            "\x1b[13;130u",
            "\x1b[13;2:1u",
            "\x1b[27;2;13~",
            "\n",
        ] {
            let mut chat = Chat::default();
            chat.input(seq.as_bytes());
            assert_eq!(chat.draft, "\n", "{seq:?}");
            for b in seq.bytes() {
                assert!(chat.input(&[b]));
            }
            assert_eq!(chat.draft, "\n\n");
        }
    }

    #[test]
    fn edits_split_input() {
        let mut chat = Chat::default();
        for byte in "a界c\x1b[D\x7fb\r  \r".bytes() {
            assert!(chat.input(&[byte]));
        }
        assert_eq!(chat.messages[0].1, "abc");
        assert!(chat.draft.is_empty());
        assert!(!chat.input(&[3]));
    }

    #[test]
    fn removes_whole_grapheme() {
        let mut chat = Chat::default();
        chat.input("a👩‍💻\x7f".as_bytes());
        assert_eq!(chat.draft, "a");
    }
}
