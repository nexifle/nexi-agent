use super::{Command, Page};
use crate::commands::{Info, Status};

#[derive(Default)]
pub(crate) struct Background {
    entries: Vec<(String, bool)>,
    pub selected: usize,
    pub hovered: Option<usize>,
    pub pressed: Option<usize>,
    pub first_row: usize,
    offset: usize,
    visible: usize,
    manual: bool,
    pub detail: Option<Detail>,
    pub confirming: Option<String>,
    pub stop_requested: Option<String>,
}

impl Background {
    // Follow the newest row by default. Keep an explicit selection, open detail,
    // or stop confirmation attached to its command when the list reorders.
    pub fn sync(&mut self, commands: &[Info]) {
        let selected = self.entries.get(self.selected).map(|entry| &entry.0);
        let index = commands.iter().position(|info| Some(&info.id) == selected);
        if index.is_none() {
            self.detail = None;
        }
        // Never activate a different command if the registry reorders between
        // press and release (for example when a running command completes).
        if self.pressed.is_some_and(|i| {
            self.entries.get(i).map(|e| &e.0) != commands.get(i).map(|info| &info.id)
        }) {
            self.pressed = None;
        }
        if index != Some(self.selected) {
            self.hovered = None;
        }
        let follow_top = self.selected == 0
            && !self.manual
            && self.detail.is_none()
            && self.confirming.is_none();
        self.selected = if follow_top { 0 } else { index.unwrap_or(0) };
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

    pub(super) fn clear_pointer(&mut self) {
        self.hovered = None;
        self.pressed = None;
    }

    pub fn window(&mut self, first_row: usize, visible: usize) -> usize {
        self.first_row = first_row;
        self.visible = visible;
        self.offset = self.offset.min(self.entries.len().saturating_sub(visible));
        if !self.manual {
            self.offset = self
                .offset
                .clamp(self.selected.saturating_sub(visible - 1), self.selected);
        }
        self.offset
    }

    // The wheel moves the viewport, not the target of Enter or X.
    pub(super) fn scroll(&mut self, row: usize, delta: isize) {
        self.offset = self
            .offset
            .saturating_add_signed(delta)
            .min(self.entries.len().saturating_sub(self.visible));
        self.manual = self.offset != 0 || self.selected != 0;
        self.hovered = Some(self.offset + row - self.first_row);
    }

    pub fn select(&mut self, delta: isize) {
        self.manual = false;
        self.clear_pointer();
        self.selected = self
            .selected
            .saturating_add_signed(delta)
            .min(self.entries.len().saturating_sub(1));
    }

    pub fn open(&mut self, index: usize) {
        if index < self.entries.len() {
            self.clear_pointer();
            self.manual = false;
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
        if matches!(byte, b'c' | b'C')
            && let Some(detail) = &mut self.detail
        {
            detail.copy_requested = true;
        }
        self.detail.is_some()
    }
}

#[derive(Default)]
pub(crate) struct Detail {
    pub close: Option<(usize, std::ops::Range<usize>)>,
    pub close_hovered: bool,
    pub copy: Option<(usize, std::ops::Range<usize>)>,
    pub copy_hovered: bool,
    pub copy_requested: bool,
    pub copy_feedback: Option<bool>,
    pub command: String,
    pub page: Page,
    pub top: usize,
    pub left: usize,
    pub follow: bool,
}

impl Detail {
    pub(super) fn over_copy(&self, col: usize, row: usize) -> bool {
        self.copy
            .as_ref()
            .is_some_and(|(y, span)| *y == row && span.contains(&col))
    }

    pub(super) fn over_close(&self, col: usize, row: usize) -> bool {
        self.close
            .as_ref()
            .is_some_and(|(y, span)| *y == row && span.contains(&col))
    }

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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chat::Chat;
    use crate::chat::workspace::{Hit, Pointer, Workspace};

    fn list() -> Chat {
        let mut pane = Workspace::new(Default::default());
        pane.layout = pane.layout((120, 20));
        assert!(!pane.tracks_motion());
        pane.background.entries = vec![("a".into(), true), ("b".into(), true)];
        for index in 0..2 {
            pane.hits.push(Pointer {
                row: 16 + index,
                span: 81..121,
                hit: Hit::Background(index),
            });
        }
        assert!(pane.tracks_motion());
        Chat {
            workspace: Some(pane),
            ..Default::default()
        }
    }

    fn background(chat: &Chat) -> &Background {
        &chat.workspace.as_ref().unwrap().background
    }

    #[test]
    fn newest_commands_stay_visible_until_the_user_navigates_away() {
        let mut bg = Background::default();
        let mut jobs = Vec::new();
        let job = |id: usize| -> Info {
            serde_json::from_value(serde_json::json!({
                "id": format!("cmd-{id}"), "owner": "supervisor", "command": "true",
                "cwd": ".", "started_ms": id, "elapsed_ms": 0, "background": true,
                "user_backgrounded": false, "status": "running"
            }))
            .unwrap()
        };
        for id in 1..=6 {
            jobs.insert(0, job(id));
            bg.sync(&jobs);
            assert_eq!(bg.window(10, 2), 0);
            assert_eq!(bg.selected, 0);
        }
        bg.select(1);
        jobs.insert(0, job(7));
        bg.sync(&jobs);
        assert_eq!(bg.selected, 2);
        assert_eq!(bg.window(10, 2), 1);
        bg.select(-isize::MAX);
        assert_eq!(bg.window(10, 2), 0);
        bg.scroll(10, 1);
        jobs.insert(0, job(8));
        bg.sync(&jobs);
        assert_eq!(bg.window(10, 2), 1);
        assert_eq!(bg.running(), Some(&jobs[1].id));
        bg.select(-isize::MAX);
        bg.key(b'x');
        jobs.insert(0, job(9));
        bg.sync(&jobs);
        assert_eq!(bg.confirming.as_ref(), Some(&jobs[1].id));
        assert_eq!(bg.running(), bg.confirming.as_ref());
    }

    #[test]
    fn motion_and_click_stay_separate_from_keyboard_selection() {
        let mut chat = list();
        for byte in b"\x1b[<35;90;18M" {
            chat.input(&[*byte]);
        }
        assert_eq!(background(&chat).hovered, Some(1));
        assert!(!chat.workspace_focused());
        assert_eq!(chat.motion(b"\x1b[<51;99;18M"), Some(false));
        assert_eq!(chat.motion(b"\x1b[<35;80;18M"), Some(true));
        assert_eq!(background(&chat).hovered, None);
        chat.input(b"\x1b[<0;81;18M");
        assert_eq!(background(&chat).pressed, Some(1));
        assert_eq!(background(&chat).selected, 0);
        assert!(background(&chat).detail.is_none());
        chat.input(b"\x1b[<32;80;17M\x1b[<0;80;17m");
        assert_eq!(background(&chat).pressed, None);
        assert!(background(&chat).detail.is_none());
        assert!(chat.scroll.is_empty());
        chat.input(b"\x1b[<0;81;18M\x1b[<0;120;18m");
        assert_eq!(background(&chat).selected, 1);
        assert!(background(&chat).detail.is_some());
        chat.input(b"\x1b\x1b[<35;80;18M");
        assert!(background(&chat).detail.is_none());
        chat.input(b"\x1b[A\r");
        assert_eq!(background(&chat).selected, 0);
        assert!(background(&chat).detail.is_some());
        assert!(chat.draft.is_empty());
    }

    #[test]
    fn wheel_moves_only_the_window_and_keeps_hover_under_the_pointer() {
        let mut chat = list();
        let bg = &mut chat.workspace.as_mut().unwrap().background;
        bg.entries.push(("c".into(), true));
        bg.entries.push(("d".into(), true));
        bg.window(16, 2);
        chat.input(b"\x1b[<35;90;18M\x1b[<65;90;18M");
        let bg = background(&chat);
        assert_eq!(bg.selected, 0);
        assert_eq!(bg.hovered, Some(bg.offset + 1));
        assert!(bg.offset > 0);
        assert!(!chat.workspace_focused());
        chat.input(b"\x1b[<64;90;18M");
        assert_eq!(background(&chat).hovered, Some(1));
        assert_eq!(background(&chat).selected, 0);
        chat.input(b"\x1b[<65;90;18M\x18\x1b[B");
        let bg = &mut chat.workspace.as_mut().unwrap().background;
        assert_eq!(bg.selected, 1);
        assert!(bg.window(16, 2) <= 1);
        assert!(bg.hovered.is_none());
    }

    #[test]
    fn release_cannot_open_a_replacement_at_the_same_position() {
        let mut chat = list();
        let job = chat
            .command_registry
            .run(
                crate::team::ROOT_NAME,
                "true",
                std::path::Path::new("."),
                true,
                None,
                Default::default(),
            )
            .unwrap();
        chat.input(b"\x1b[<0;81;17M");
        assert_eq!(background(&chat).pressed, Some(0));
        chat.workspace.as_mut().unwrap().background.sync(&[job]);
        chat.input(b"\x1b[<0;81;17m");
        assert!(background(&chat).pressed.is_none());
        assert!(background(&chat).detail.is_none());
    }

    #[test]
    fn close_hit_is_exclusive_and_cancels_stop_confirmation() {
        let mut chat = list();
        chat.input(b"\x18\rx");
        let pane = chat.workspace.as_mut().unwrap();
        pane.hits.clear();
        assert!(pane.tracks_motion());
        pane.background.detail.as_mut().unwrap().close = Some((2, 90..93));
        chat.input(b"\x1b[<35;92;3M");
        assert!(background(&chat).detail.as_ref().unwrap().close_hovered);
        chat.input(b"\x1b[<35;93;3M\x1b[<0;93;3M\x1b[<16;90;3M");
        assert!(!background(&chat).detail.as_ref().unwrap().close_hovered);
        assert!(background(&chat).confirming.is_some());
        chat.input(b"\x1b[<0;90;3M");
        assert!(background(&chat).detail.is_none());
        assert!(background(&chat).confirming.is_none());
        assert!(background(&chat).stop_requested.is_none());
        assert!(chat.link_click.is_none());
    }
}
