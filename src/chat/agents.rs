use super::{Chat, Command, Scroll};
use crate::team::Status;

use unicode_segmentation::UnicodeSegmentation;

#[derive(PartialEq)]
pub enum Mode {
    Browse,
    Message,
    Stop,
}

pub struct Panel {
    pub selected: usize,
    pub offset: usize,
    pub page: usize,
    pub mode: Mode,
    pub text: String,
    pub cursor: usize,
    pub error: String,
}

impl Panel {
    pub fn insert(&mut self, text: &str) {
        if self.mode == Mode::Message {
            self.text.insert_str(self.cursor, text);
            self.cursor += text.len();
            self.error.clear();
        }
    }
    fn left(&self) -> usize {
        self.text[..self.cursor]
            .grapheme_indices(true)
            .next_back()
            .map_or(0, |(i, _)| i)
    }
    fn right(&self) -> usize {
        self.cursor
            + self.text[self.cursor..]
                .graphemes(true)
                .next()
                .map_or(0, str::len)
    }
    pub fn scroll(&mut self, delta: isize) {
        self.offset = self.offset.saturating_add_signed(-delta);
    }
    pub(super) fn navigate(&mut self, key: Command, count: usize) {
        match key {
            Command::Page(n) | Command::HistoryPage(n) => self.scroll(n * self.page as isize),
            Command::Vertical(n) if self.mode == Mode::Browse => {
                self.selected = self
                    .selected
                    .saturating_add_signed(n)
                    .clamp(1, count.max(1));
                self.offset = 0;
            }
            Command::Home if self.mode == Mode::Browse => self.offset = usize::MAX,
            Command::End if self.mode == Mode::Browse => self.offset = 0,
            Command::Left => self.cursor = self.left(),
            Command::Right => self.cursor = self.right(),
            Command::Home => self.cursor = 0,
            Command::End => self.cursor = self.text.len(),
            Command::Delete => {
                self.text.drain(self.cursor..self.right());
            }
            _ => {}
        }
    }
}

impl Chat {
    pub(super) fn open_agents(&mut self) {
        self.panel = Some(Panel {
            selected: 1,
            offset: 0,
            page: 1,
            mode: Mode::Browse,
            text: String::new(),
            cursor: 0,
            error: String::new(),
        });
    }
    pub(super) fn panel_escape(&mut self) {
        let Some(p) = &mut self.panel else { return };
        if p.mode != Mode::Browse {
            p.mode = Mode::Browse;
            p.text.clear();
            p.cursor = 0;
            p.error.clear();
        } else {
            self.panel = None;
        }
    }
    pub(super) fn panel_pointer(&mut self, action: Option<Scroll>) {
        if let Some(Scroll::Wheel { delta, .. }) = action
            && let Some(p) = &mut self.panel
        {
            p.scroll(delta);
        }
    }
    pub(super) fn panel_key(&mut self, key: u8) -> bool {
        let p = self.panel.as_mut().unwrap();
        if key == 4 || key == 3 && p.text.is_empty() && self.draft.is_empty() {
            return false;
        }
        if key == 3 {
            if p.text.is_empty() {
                self.edit(0..self.draft.len(), "");
            } else {
                p.text.clear();
                p.cursor = 0;
                p.error.clear();
            }
            return true;
        }
        if key == 20 {
            self.panel_escape();
            return true;
        }
        let Some(team) = &self.team else { return true };
        if key >= 128 || !self.pending.is_empty() {
            self.pending.push(key);
            match std::str::from_utf8(&self.pending) {
                Ok(t) => p.insert(&super::clean(t)),
                Err(e) if e.error_len().is_none() => return true,
                _ => {}
            }
            self.pending.clear();
            return true;
        }
        if p.mode == Mode::Message {
            match key {
                13 => match team.send(None, p.selected, &p.text) {
                    Ok(()) => {
                        p.offset = 0;
                        self.panel_escape();
                    }
                    Err(e) => p.error = e.to_string(),
                },
                8 | 127 => {
                    let left = p.left();
                    p.text.drain(left..p.cursor);
                    p.cursor = left;
                }
                10 => p.insert("\n"),
                32..=126 => p.insert(&(key as char).to_string()),
                _ => {}
            }
        } else if p.mode == Mode::Stop {
            if key == b'y' {
                team.stop(p.selected);
            }
            self.panel_escape();
        } else {
            match key {
                b'x' | b'm' | 13 => {
                    if team
                        .snapshot(usize::MAX)
                        .get(p.selected)
                        .is_some_and(|a| !matches!(a.status, Status::Stopped | Status::Failed))
                    {
                        p.mode = if key == b'x' {
                            Mode::Stop
                        } else {
                            Mode::Message
                        };
                    }
                }
                b'j' | b'k' => p.navigate(
                    Command::Vertical(if key == b'j' { 1 } else { -1 }),
                    team.count(),
                ),
                _ => {}
            }
        }
        true
    }
}
