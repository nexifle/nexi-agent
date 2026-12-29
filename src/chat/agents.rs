use super::{Chat, Command, ExecKey, Scroll, SelectionEvent};
use crate::team::{Status, Team, tree_order};

use unicode_segmentation::UnicodeSegmentation;

#[derive(PartialEq)]
pub enum Mode {
    Browse,
    Message,
    Stop,
}

#[derive(Clone, Copy, Default)]
pub(crate) struct RosterLayout {
    pub(crate) left: usize,
    pub(crate) stride: usize,
    pub(crate) list_rows: usize,
    pub(crate) start: usize,
    pub(crate) count: usize,
    /// Exclusive 0-based screen row where the roster region ends.
    pub(crate) bottom_row: usize,
    /// 1-based column of the roster scrollbar when overflowing, or 0.
    pub(crate) scrollbar_col: usize,
    /// Number of terminal rows spanned by the scrollbar track (starting at 0-based row 2).
    pub(crate) track_rows: usize,
    /// Thumb start and length within `0..track_rows`.
    pub(crate) thumb_start: usize,
    pub(crate) thumb_len: usize,
}

impl RosterLayout {
    pub(crate) fn max_start(&self) -> usize {
        self.count.saturating_sub(self.list_rows)
    }

    pub(crate) fn contains_wheel(&self, col: usize, row: usize) -> bool {
        self.stride > 0
            && self.list_rows > 0
            && row >= 2
            && row < self.bottom_row
            && col <= self.left + 2
    }

    pub(crate) fn hit_scrollbar(&self, col: usize, row: usize) -> Option<usize> {
        (self.scrollbar_col > 0
            && self.track_rows > 0
            && col == self.scrollbar_col
            && row >= 2
            && row < 2 + self.track_rows)
            .then(|| row - 2)
    }

    pub(crate) fn scroll_target(&self, track_row: usize, grab: usize) -> usize {
        let max = self.max_start();
        let travel = self.track_rows.saturating_sub(self.thumb_len);
        if max == 0 || travel == 0 {
            return 0;
        }
        (track_row.saturating_sub(grab).min(travel) * max + travel / 2) / travel
    }
}

pub(crate) fn resolve_selected(selected: usize, order: &[(usize, usize)]) -> usize {
    if selected > 0 && order.iter().any(|&(id, _)| id == selected) {
        selected
    } else {
        order.first().map_or(1, |&(id, _)| id)
    }
}

pub struct Panel {
    pub selected: usize,
    pub offset: usize,
    pub page: usize,
    pub mode: Mode,
    pub text: String,
    pub cursor: usize,
    pub error: String,
    pub(crate) roster: RosterLayout,
    pub(crate) roster_start: usize,
    pub(crate) roster_manual: bool,
    pub(crate) roster_selected_seen: Option<usize>,
    pub(crate) roster_drag: Option<usize>,
    pub(crate) transcript_key: Option<ExecKey>,
    pub(crate) transcript_copy: bool,
    pub(crate) transcript_scroll: Vec<Scroll>,
    team: Option<Team>,
}

impl Panel {
    pub fn insert(&mut self, text: &str) {
        if self.mode == Mode::Message {
            self.text.insert_str(self.cursor, text);
            self.cursor += text.len();
            self.error.clear();
        }
    }
    pub(crate) fn sync_team(&mut self, team: Option<&Team>) {
        self.team = team.cloned();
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
    pub(crate) fn apply_transcript_scroll(&mut self, event: Scroll) {
        match event {
            Scroll::Wheel { delta, .. } | Scroll::Lines(delta) => self.scroll(delta),
            Scroll::PanelPage(n) | Scroll::Page(n) => self.scroll(n * self.page as isize),
            _ => {}
        }
    }
    pub(crate) fn flush_transcript_scroll(&mut self) {
        for event in std::mem::take(&mut self.transcript_scroll) {
            self.apply_transcript_scroll(event);
        }
    }
    fn reset_transcript_input(&mut self) {
        self.transcript_key = None;
        self.transcript_copy = false;
        self.transcript_scroll.clear();
    }
    fn move_selection(&mut self, delta: isize, order: &[(usize, usize)]) {
        self.roster_manual = false;
        self.roster_drag = None;
        if order.is_empty() {
            self.selected = 1;
            self.offset = 0;
            self.reset_transcript_input();
            return;
        }
        let prev = self.selected;
        let next = match order
            .iter()
            .position(|&(id, _)| id == self.selected && id > 0)
        {
            Some(index) => {
                let target = index.saturating_add_signed(delta).min(order.len() - 1);
                order[target].0
            }
            None => order[0].0,
        };
        self.selected = next;
        if next != prev {
            self.offset = 0;
            self.reset_transcript_input();
        }
    }
    pub(super) fn navigate(&mut self, key: Command, count: usize) {
        match key {
            Command::Page(n) if self.mode == Mode::Browse => {
                self.transcript_scroll.push(Scroll::PanelPage(n));
            }
            Command::Page(n) | Command::HistoryPage(n) => {
                self.flush_transcript_scroll();
                self.scroll(n * self.page as isize);
            }
            Command::Vertical(n) if self.mode == Mode::Browse => {
                if count > 0
                    && let Some(team) = self.team.clone()
                {
                    let agents = team.snapshot(usize::MAX);
                    let order = tree_order(&agents);
                    self.move_selection(n, &order);
                } else {
                    self.roster_manual = false;
                    self.roster_drag = None;
                    let prev = self.selected;
                    self.selected = if self.selected == 0 || self.selected > count {
                        1
                    } else {
                        self.selected
                            .saturating_add_signed(n)
                            .clamp(1, count.max(1))
                    };
                    if self.selected != prev {
                        self.offset = 0;
                        self.reset_transcript_input();
                    }
                }
            }
            Command::Home | Command::End if self.mode == Mode::Browse => {
                self.flush_transcript_scroll();
                self.offset = if matches!(key, Command::Home) {
                    usize::MAX
                } else {
                    0
                };
            }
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
        let selected = self.team.as_ref().map_or(1, |team| {
            let agents = team.snapshot(usize::MAX);
            resolve_selected(0, &tree_order(&agents))
        });
        self.panel = Some(Panel {
            selected,
            offset: 0,
            page: 1,
            mode: Mode::Browse,
            text: String::new(),
            cursor: 0,
            error: String::new(),
            roster: RosterLayout::default(),
            roster_start: 0,
            roster_manual: false,
            roster_selected_seen: None,
            roster_drag: None,
            transcript_key: None,
            transcript_copy: false,
            transcript_scroll: Vec::new(),
            team: self.team.clone(),
        });
    }

    /// Open the agents panel with `id` selected. `id` 0 keeps the default
    /// selection, matching what Enter on the supervisor row does.
    pub(super) fn open_agents_at(&mut self, id: usize) {
        self.open_agents();
        if id > 0
            && let Some(panel) = &mut self.panel
        {
            panel.selected = id;
        }
    }

    /// Agent that the last sidebar click asked to open, if any.
    pub(super) fn sidebar_agent_click(&mut self) -> Option<usize> {
        self.workspace
            .as_mut()
            .and_then(|pane| pane.take_open_agent())
    }

    pub(super) fn panel_escape(&mut self) {
        self.selection_events.push(SelectionEvent::Clear);
        let Some(p) = &mut self.panel else { return };
        p.roster_drag = None;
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
        let Some(p) = &mut self.panel else { return };
        p.sync_team(self.team.as_ref());
        match action {
            Some(Scroll::Wheel { col, row, delta }) if p.roster.contains_wheel(col, row) => {
                let max = p.roster.max_start();
                if max > 0 {
                    let next = p
                        .roster_start
                        .min(max)
                        .saturating_add_signed(delta.signum())
                        .min(max);
                    p.roster_start = next;
                    p.roster.start = next;
                    p.roster_manual = true;
                }
            }
            Some(event @ Scroll::Wheel { .. }) if p.mode == Mode::Browse => {
                p.transcript_scroll.push(event);
            }
            Some(Scroll::Wheel { delta, .. }) => p.scroll(delta),
            Some(Scroll::Press {
                col,
                row,
                ctrl: false,
            }) if let Some(track_row) = p.roster.hit_scrollbar(col, row) => {
                self.selection_events.push(SelectionEvent::Clear);
                let in_thumb = track_row >= p.roster.thumb_start
                    && track_row < p.roster.thumb_start + p.roster.thumb_len;
                if in_thumb {
                    p.roster_drag = Some(track_row - p.roster.thumb_start);
                } else {
                    let grab = p.roster.thumb_len / 2;
                    let next = p.roster.scroll_target(track_row, grab);
                    p.roster_start = next;
                    p.roster.start = next;
                    p.roster_manual = true;
                    p.roster_drag = Some(grab);
                }
            }
            Some(Scroll::Press {
                col,
                row,
                ctrl: false,
            }) if p.mode == Mode::Browse
                && p.roster.stride > 0
                && p.roster.list_rows > 0
                && row >= 2
                && row < p.roster.bottom_row
                && (2..=p.roster.left).contains(&col) =>
            {
                self.selection_events.push(SelectionEvent::Clear);
                p.roster_drag = None;
                let visual = (row - 2) / p.roster.stride;
                if visual < p.roster.list_rows
                    && let Some(team) = &self.team
                {
                    let agents = team.snapshot(usize::MAX);
                    let order = tree_order(&agents);
                    if let Some(&(slot_id, _)) = p
                        .roster
                        .start
                        .checked_add(visual)
                        .and_then(|i| order.get(i))
                        && slot_id > 0
                    {
                        p.roster_manual = false;
                        if slot_id != p.selected {
                            p.selected = slot_id;
                            p.offset = 0;
                            p.reset_transcript_input();
                        }
                    }
                }
            }
            Some(
                event @ Scroll::Press {
                    col,
                    row,
                    ctrl: false,
                },
            ) => {
                p.roster_drag = None;
                if p.mode == Mode::Browse {
                    self.link_click = Some((col, row));
                    p.transcript_scroll.push(event);
                }
                self.selection_events
                    .push(SelectionEvent::Press { col, row });
            }
            Some(Scroll::Press {
                col,
                row,
                ctrl: true,
            }) if p.mode == Mode::Browse => {
                self.link_click = Some((col, row));
                self.selection_events.push(SelectionEvent::Clear);
            }
            Some(Scroll::Drag { row, .. }) if let Some(grab) = p.roster_drag => {
                let next = p.roster.scroll_target(row.saturating_sub(2), grab);
                p.roster_start = next;
                p.roster.start = next;
                p.roster_manual = true;
            }
            Some(Scroll::Drag { col, row }) => {
                self.selection_events
                    .push(SelectionEvent::Drag { col, row });
            }
            Some(Scroll::Release { .. }) if p.roster_drag.take().is_some() => {}
            Some(Scroll::Release { col, row }) => {
                self.selection_events
                    .push(SelectionEvent::Release { col, row });
            }
            _ => {}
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
        if p.mode == Mode::Browse {
            let exec = match key {
                7 => {
                    p.transcript_copy = true;
                    return true;
                }
                15 => Some(ExecKey::Toggle),
                21 => Some(ExecKey::Older),
                14 => Some(ExecKey::Newer),
                18 => Some(ExecKey::Output),
                _ => None,
            };
            if exec.is_some() {
                p.transcript_key = exec;
                return true;
            }
        }
        p.sync_team(self.team.as_ref());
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
                13 if p.selected > 0 => match team.send(None, p.selected, &p.text) {
                    Ok(()) => {
                        p.offset = 0;
                        self.panel_escape();
                    }
                    Err(e) => p.error = e.to_string(),
                },
                13 => p.error = "Unknown agent".into(),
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
            if key == b'y' && p.selected > 0 && p.selected <= team.count() {
                team.stop(p.selected);
            }
            self.panel_escape();
        } else {
            match key {
                b'x' | b'm' | 13 => {
                    let agents = team.snapshot(usize::MAX);
                    let order = tree_order(&agents);
                    let resolved = resolve_selected(p.selected, &order);
                    if resolved != p.selected {
                        p.selected = resolved;
                        p.offset = 0;
                        p.reset_transcript_input();
                    }
                    if !order.is_empty()
                        && p.selected > 0
                        && agents
                            .get(p.selected)
                            .is_some_and(|a| !matches!(a.status, Status::Stopped | Status::Failed))
                    {
                        p.flush_transcript_scroll();
                        p.reset_transcript_input();
                        p.roster_drag = None;
                        p.mode = if key == b'x' {
                            Mode::Stop
                        } else {
                            Mode::Message
                        };
                    }
                }
                b'j' | b'k' => {
                    let agents = team.snapshot(usize::MAX);
                    let order = tree_order(&agents);
                    p.move_selection(if key == b'j' { 1 } else { -1 }, &order);
                }
                _ => {}
            }
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn panel(selected: usize) -> Panel {
        Panel {
            selected,
            offset: 7,
            page: 10,
            mode: Mode::Browse,
            text: String::new(),
            cursor: 0,
            error: String::new(),
            roster: RosterLayout::default(),
            roster_start: 0,
            roster_manual: false,
            roster_selected_seen: None,
            roster_drag: None,
            transcript_key: None,
            transcript_copy: false,
            transcript_scroll: Vec::new(),
            team: None,
        }
    }

    #[test]
    fn resolve_and_move_follow_tree_order() {
        let order = [(1, 0), (3, 1), (4, 2), (2, 0)];
        assert_eq!(resolve_selected(3, &order), 3);
        assert_eq!(resolve_selected(0, &order), 1);
        assert_eq!(resolve_selected(99, &order), 1);
        assert_eq!(resolve_selected(5, &[]), 1);

        let mut p = panel(1);
        p.move_selection(-1, &order);
        assert_eq!((p.selected, p.offset), (1, 7));

        p.move_selection(1, &order);
        assert_eq!((p.selected, p.offset), (3, 0));

        p.offset = 4;
        p.move_selection(1, &order);
        assert_eq!((p.selected, p.offset), (4, 0));

        p.move_selection(1, &order);
        assert_eq!(p.selected, 2);

        p.offset = 5;
        p.move_selection(1, &order);
        assert_eq!((p.selected, p.offset), (2, 5));

        p.move_selection(-1, &order);
        assert_eq!((p.selected, p.offset), (4, 0));

        let mut invalid = panel(0);
        invalid.move_selection(1, &order);
        assert_eq!((invalid.selected, invalid.offset), (1, 0));

        let mut out_of_range = panel(99);
        out_of_range.move_selection(-1, &order);
        assert_eq!((out_of_range.selected, out_of_range.offset), (1, 0));

        let mut empty = panel(3);
        empty.move_selection(1, &[]);
        assert_eq!((empty.selected, empty.offset), (1, 0));
    }
}
