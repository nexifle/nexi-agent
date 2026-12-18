use super::{Command, Page};
use crate::commands::{Info, Status};

#[derive(Default)]
pub(crate) struct Background {
    entries: Vec<(String, bool)>,
    pub selected: usize,
    pub first_row: usize,
    pub detail: Option<Detail>,
    pub confirming: Option<String>,
    pub stop_requested: Option<String>,
}

impl Background {
    // Keep selection and confirmation attached to an ID as jobs leave the running group.
    pub fn sync(&mut self, commands: &[Info]) {
        let selected = self.entries.get(self.selected).map(|entry| &entry.0);
        let index = commands.iter().position(|info| Some(&info.id) == selected);
        if index.is_none() {
            self.detail = None;
        }
        self.selected = index.unwrap_or(0);
        self.entries = commands
            .iter()
            .map(|info| (info.id.clone(), info.status == Status::Running))
            .collect();
        if self.confirming.is_some() && self.confirming.as_ref() != self.running() {
            self.confirming = None;
        }
    }

    pub fn has_entries(&self) -> bool {
        !self.entries.is_empty()
    }

    pub fn running(&self) -> Option<&String> {
        self.entries
            .get(self.selected)
            .filter(|entry| entry.1)
            .map(|entry| &entry.0)
    }

    pub fn select(&mut self, delta: isize) {
        self.selected = self
            .selected
            .saturating_add_signed(delta)
            .min(self.entries.len().saturating_sub(1));
    }

    pub fn open(&mut self, index: usize) {
        if index < self.entries.len() {
            self.selected = index;
            self.detail = Some(Detail {
                follow: true,
                ..Default::default()
            });
        }
    }

    pub fn key(&mut self, byte: u8) -> bool {
        if self.confirming.is_some() {
            match byte {
                b'y' | b'Y' => self.stop_requested = self.confirming.take(),
                b'n' | b'N' | 13 => self.confirming = None,
                _ => {}
            }
            return true;
        }
        if matches!(byte, b'x' | b'X') {
            self.confirming = self.running().cloned();
            return true;
        }
        self.detail.is_some()
    }
}

#[derive(Default)]
pub(crate) struct Detail {
    pub page: Page,
    pub top: usize,
    pub left: usize,
    pub follow: bool,
}

impl Detail {
    pub fn scroll(&mut self, delta: isize) {
        self.top = self.page.clamp(self.top.saturating_add_signed(delta));
        self.follow = delta > 0 && self.top == self.page.clamp(usize::MAX);
    }

    pub(super) fn navigate(&mut self, key: &Command) {
        match *key {
            Command::Vertical(delta) => self.scroll(delta),
            Command::Page(delta) | Command::HistoryPage(delta) => {
                self.scroll(delta * self.page.visible.max(1) as isize)
            }
            Command::Home => self.scroll(-isize::MAX),
            Command::End => self.scroll(isize::MAX),
            Command::Left => self.left = self.left.saturating_sub(8),
            Command::Right => self.left = self.left.saturating_add(8),
            _ => {}
        }
    }
}
