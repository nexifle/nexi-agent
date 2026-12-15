use crate::usage::{Reply, Usage};
use unicode_segmentation::UnicodeSegmentation;
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Scroll {
    Lines(isize),
    Page(isize),
    Top,
    Bottom,
    Press { col: usize, row: usize },
    Drag(usize),
    Release,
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
        (b'M', "64") => Some(Scroll::Lines(-3)),
        (b'M', "65") => Some(Scroll::Lines(3)),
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
    pending: Vec<u8>,
}

impl Chat {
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
        let message = self.draft.trim();
        if !message.is_empty() {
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
        for &byte in bytes {
            if matches!(byte, 3 | 4) {
                return false;
            }
            if self.pending.first() == Some(&27) {
                self.pending.push(byte);
                match self.pending.as_slice() {
                    b"\x1b[" | b"\x1bO" => continue,
                    b"\x1b[D" | b"\x1bOD" => self.cursor = self.left(),
                    b"\x1b[A" | b"\x1bOA" => self.scroll.push(Scroll::Lines(-1)),
                    b"\x1b[B" | b"\x1bOB" => self.scroll.push(Scroll::Lines(1)),
                    b"\x1b[5~" => self.scroll.push(Scroll::Page(-1)),
                    b"\x1b[6~" => self.scroll.push(Scroll::Page(1)),
                    b"\x1b[1;5H" => self.scroll.push(Scroll::Top),
                    b"\x1b[1;5F" => self.scroll.push(Scroll::Bottom),
                    seq if seq.starts_with(b"\x1b[<") && matches!(byte, b'M' | b'm') => {
                        if let Some(action) = pointer(seq) {
                            self.scroll.push(action);
                        }
                    }
                    b"\x1b[C" | b"\x1bOC" => self.cursor = self.right(),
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
            if !matches!(byte, 0x80..=0xbf) {
                self.pending.clear();
            }
            match byte {
                27 => self.pending.push(byte),
                13 | 10 => self.submit(),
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
