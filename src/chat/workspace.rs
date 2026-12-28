#[path = "workspace/background.rs"]
mod background;
#[path = "workspace/git.rs"]
mod git;
use background::Background;

use super::{Command, Scroll, SelectionEvent};
use std::ffi::OsString;
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::time::{Duration, Instant};

pub(crate) use git::{ChangedFile, Diff, Snapshot};
use git::{FileStamp, Refresh, UntrackedStats};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Tab {
    #[default]
    Activity,
    Files,
    Agents,
}

impl Tab {
    pub(crate) const ALL: [Self; 3] = [Self::Activity, Self::Files, Self::Agents];

    fn cycle(&mut self, delta: isize) {
        *self = Self::ALL[(*self as isize + delta).rem_euclid(Self::ALL.len() as isize) as usize];
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Layout {
    pub header: usize,
    pub cols: usize,
    pub rows: usize,
    pub chat_cols: usize,
    pub panel: bool,
}

impl Layout {
    pub fn chat_size(self) -> (usize, usize) {
        (self.chat_cols, self.rows.saturating_sub(self.header))
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Hit {
    Toggle,
    Visibility,
    Tab(Tab),
    Background(usize),
    File(usize),
    Diff,
    Agent(usize),
    Back,
}

pub(crate) struct Pointer {
    pub row: usize,
    pub span: std::ops::Range<usize>,
    pub hit: Hit,
}

#[derive(PartialEq, Eq)]
struct DiffRequest {
    root: PathBuf,
    path: OsString,
    untracked: bool,
    untracked_stamp: Option<FileStamp>,
}

type DiffJob = (DiffRequest, Receiver<Option<Diff>>);
type RefreshJob = (Refresh, Receiver<(Snapshot, UntrackedStats)>);

const REFRESH_INTERVALS: [(Refresh, Duration); 3] = [
    (Refresh::Header, Duration::from_secs(10)),
    (Refresh::Count, Duration::from_secs(8)),
    (Refresh::Files, Duration::from_secs(3)),
];

fn background<T: Send + 'static>(task: impl FnOnce() -> T + Send + 'static) -> Receiver<T> {
    let (send, receive) = mpsc::channel();
    let _ = std::thread::Builder::new()
        .name("nexi-git".into())
        .spawn(move || {
            let _ = send.send(task());
        });
    receive
}

#[derive(Clone, Copy, Default)]
pub(crate) struct Page {
    pub total: usize,
    pub visible: usize,
}

impl Page {
    fn clamp(self, top: usize) -> usize {
        top.min(self.total.saturating_sub(self.visible))
    }
}

pub(crate) struct Workspace {
    cwd: PathBuf,
    pub project: String,
    pub snapshot: Option<Snapshot>,
    refresh_at: [Option<Instant>; 3],
    refresh_job: Option<RefreshJob>,
    unchanged_streak: u32,
    was_waiting: bool,
    unfocused: bool,
    stats_cache: UntrackedStats,
    diff_job: Option<DiffJob>,
    loaded_diff: Option<(DiffRequest, Option<Diff>)>,
    refresh_diff: bool,
    shown: Option<bool>,
    pub focused: bool,
    pub tab: Tab,
    pub layout: Layout,
    pub hits: Vec<Pointer>,
    pub selected_file: usize,
    pub file_page: Page,
    pub background: Background,
    pub activity_top: usize,
    pub activity_page: Page,
    pub selected_agent: usize,
    pub agent_top: usize,
    pub agent_ids: Vec<usize>,
    pub agent_page: Page,
    pub diff_open: bool,
    pub diff_top: usize,
    pub diff_left: usize,
    pub diff_page: Page,
    started: Option<Instant>,
    pub elapsed: u64,
    open_agent: Option<usize>,
    pressed_agent: Option<usize>,
    selection_events: Vec<SelectionEvent>,
}

impl Workspace {
    pub fn new(cwd: PathBuf) -> Self {
        Self {
            project: git::project(&cwd),
            cwd,
            snapshot: None,
            refresh_at: [None; 3],
            refresh_job: None,
            unchanged_streak: 0,
            was_waiting: false,
            unfocused: false,
            stats_cache: UntrackedStats::default(),
            diff_job: None,
            loaded_diff: None,
            refresh_diff: false,
            shown: None,
            focused: false,
            tab: Tab::Activity,
            layout: Layout::default(),
            hits: Vec::new(),
            selected_file: 0,
            file_page: Page::default(),
            background: Background::default(),
            activity_top: 0,
            activity_page: Page::default(),
            selected_agent: 0,
            agent_top: 0,
            agent_ids: Vec::new(),
            agent_page: Page::default(),
            diff_open: false,
            diff_top: 0,
            diff_left: 0,
            diff_page: Page::default(),
            started: None,
            elapsed: 0,
            open_agent: None,
            pressed_agent: None,
            selection_events: Vec::new(),
        }
    }

    /// Selection events emitted by the workspace or background detail dialog.
    pub fn take_selection_events(&mut self) -> Vec<SelectionEvent> {
        std::mem::take(&mut self.selection_events)
    }

    /// Agent that the last sidebar click asked to open, if any.
    pub fn take_open_agent(&mut self) -> Option<usize> {
        self.open_agent.take()
    }

    pub fn layout(&self, (cols, rows): (usize, usize)) -> Layout {
        let modal = self.background.detail.is_some();
        let header = usize::from(cols >= 8 && rows >= 6 || modal && cols > 0 && rows > 0);
        let panel =
            header > 0 && (self.focused || self.shown.unwrap_or(cols >= 120) && cols >= 120);
        let chat_cols = if !panel {
            cols
        } else if modal || self.diff_open || cols < 120 {
            0
        } else {
            cols - (cols / 3).clamp(32, 54)
        };
        Layout {
            header,
            cols,
            rows,
            chat_cols,
            panel,
        }
    }

    pub fn reset_session(&mut self) {
        self.focused = false;
        self.diff_open = false;
        self.background = Background::default();
        self.activity_top = 0;
        self.selected_agent = 0;
        self.agent_top = 0;
        self.open_agent = None;
        self.pressed_agent = None;
        self.started = None;
        self.elapsed = 0;
    }

    pub fn files(&self) -> &[ChangedFile] {
        self.snapshot
            .as_ref()
            .map_or(&[], |value| value.files.as_slice())
    }

    pub fn selected(&self) -> Option<&ChangedFile> {
        self.files().get(self.selected_file)
    }

    fn diff_request(&self) -> Option<DiffRequest> {
        let file = self.selected()?;
        Some(DiffRequest {
            root: self.snapshot.as_ref()?.root.clone()?,
            path: file.path.clone(),
            untracked: file.untracked,
            untracked_stamp: file.untracked_stamp,
        })
    }

    pub fn diff_result(&self) -> Option<Option<&Diff>> {
        let (request, diff) = self.loaded_diff.as_ref()?;
        (self.diff_request().as_ref() == Some(request)).then_some(diff.as_ref())
    }

    fn refresh_kind(&self) -> Refresh {
        match (self.layout.panel, self.tab) {
            (false, _) => Refresh::Header,
            (true, Tab::Files) => Refresh::Files,
            (true, _) => Refresh::Count,
        }
    }

    pub fn set_unfocused(&mut self, unfocused: bool) {
        let regained = self.unfocused && !unfocused;
        self.unfocused = unfocused;
        if regained {
            self.on_focus_regained();
        }
    }

    pub fn on_focus_regained(&mut self) {
        self.unchanged_streak = 0;
        self.refresh_at = [None; 3];
    }

    pub fn is_busy(&self) -> bool {
        self.refresh_job.is_some() || self.diff_job.is_some()
    }

    pub fn next_refresh_wait(&self, now: Instant, waiting: bool) -> Option<Duration> {
        if self.is_busy() {
            return Some(Duration::from_millis(50));
        }
        if waiting {
            return Some(Duration::from_millis(250));
        }
        if self.unfocused {
            return None;
        }
        let kind = self.refresh_kind();
        Some(
            self.refresh_at[kind as usize]
                .map_or(Duration::ZERO, |at| at.saturating_duration_since(now)),
        )
    }

    fn schedule_next_refresh(
        &mut self,
        now: Instant,
        completed: Refresh,
        changed: bool,
        waiting: bool,
    ) {
        if changed || waiting || self.focused {
            self.unchanged_streak = 0;
        } else {
            self.unchanged_streak = self.unchanged_streak.saturating_add(1).min(3);
        }
        let multiplier = 1u32 << self.unchanged_streak;
        for (kind, interval) in REFRESH_INTERVALS.into_iter().take(completed as usize + 1) {
            let backed_off = (interval * multiplier).min(Duration::from_secs(30));
            self.refresh_at[kind as usize] = Some(now + backed_off);
        }
    }

    fn apply_snapshot(&mut self, snapshot: Snapshot, kind: Refresh) -> bool {
        if kind != Refresh::Files
            && let Some(previous) = self.snapshot.as_mut()
            && previous.root == snapshot.root
        {
            let changed = previous.branch != snapshot.branch
                || kind == Refresh::Count && previous.file_count != snapshot.file_count;
            previous.branch = snapshot.branch;
            if kind == Refresh::Count {
                previous.file_count = snapshot.file_count;
            }
            return changed;
        }
        if self.snapshot.as_ref() == Some(&snapshot) {
            return false;
        }
        let selected = self.selected().map(|file| file.path.as_os_str());
        let index = selected
            .and_then(|path| snapshot.files.iter().position(|file| file.path == path))
            .unwrap_or_else(|| {
                self.selected_file
                    .min(snapshot.files.len().saturating_sub(1))
            });
        if selected != snapshot.files.get(index).map(|file| file.path.as_os_str()) {
            self.diff_top = 0;
            self.diff_left = 0;
            self.diff_open &= !snapshot.files.is_empty();
        }
        self.selected_file = index;
        self.snapshot = Some(snapshot);
        true
    }

    pub fn tick(&mut self, now: Instant, waiting: bool) -> bool {
        let previous_elapsed = self.elapsed;
        if waiting {
            let start = self.started.get_or_insert(now);
            self.elapsed = now.saturating_duration_since(*start).as_secs();
        } else {
            self.started = None;
        }
        let mut redraw = previous_elapsed != self.elapsed;
        if self.was_waiting && !waiting {
            self.unchanged_streak = 0;
            self.refresh_at = [None; 3];
        }
        self.was_waiting = waiting;

        if let Some((kind, job)) = self.refresh_job.take() {
            match job.try_recv() {
                Ok((snapshot, cache)) => {
                    self.stats_cache = cache;
                    let changed = self.apply_snapshot(snapshot, kind);
                    self.schedule_next_refresh(now, kind, changed, waiting);
                    redraw |= changed;
                    self.refresh_diff |= kind == Refresh::Files;
                }
                Err(TryRecvError::Disconnected) => {
                    // Preserve base intervals without backoff when a job drops unexpectedly.
                    self.schedule_next_refresh(now, kind, true, waiting);
                }
                Err(TryRecvError::Empty) => self.refresh_job = Some((kind, job)),
            }
        }
        let kind = self.refresh_kind();
        if (!self.unfocused || waiting)
            && self.refresh_job.is_none()
            && self.refresh_at[kind as usize].is_none_or(|at| now >= at)
        {
            let cwd = self.cwd.clone();
            let mut cache = std::mem::take(&mut self.stats_cache);
            self.refresh_job = Some((
                kind,
                background(move || {
                    let snapshot = git::snapshot(&cwd, kind, &mut cache);
                    (snapshot, cache)
                }),
            ));
        }

        if let Some((request, task)) = self.diff_job.take() {
            match task.try_recv() {
                Ok(diff) if self.diff_request().as_ref() == Some(&request) => {
                    let result = (request, diff);
                    if self.loaded_diff.as_ref() != Some(&result) {
                        redraw = true;
                        self.loaded_diff = Some(result);
                    }
                }
                Err(TryRecvError::Empty) => self.diff_job = Some((request, task)),
                _ => {}
            }
        }
        if self.layout.panel
            && self.tab == Tab::Files
            && self.diff_job.is_none()
            && let Some(request) = self.diff_request()
            && (self.refresh_diff && !request.untracked
                || self.loaded_diff.as_ref().map(|(request, _)| request) != Some(&request))
        {
            self.refresh_diff = false;
            let root = request.root.clone();
            let path = request.path.clone();
            let untracked = request.untracked;
            self.diff_job = Some((
                request,
                background(move || git::diff(&root, &path, untracked)),
            ));
        }
        redraw
    }

    fn toggle(&mut self) {
        if self.layout.header == 0 {
            return;
        }
        self.focused = !self.focused;
        self.shown = Some(self.focused);
        self.diff_open = false;
        self.unchanged_streak = 0;
    }

    pub fn escape(&mut self) -> bool {
        self.background.clear_pointer();
        if self.background.confirming.take().is_some() || self.background.detail.take().is_some() {
            self.selection_events.push(SelectionEvent::Clear);
            return true;
        }
        if self.diff_open {
            self.diff_open = false;
        } else if self.focused {
            self.focused = false;
        } else {
            return false;
        }
        self.selection_events.push(SelectionEvent::Clear);
        true
    }

    fn select_file(&mut self, index: usize) {
        let index = index.min(self.files().len().saturating_sub(1));
        if self.selected_file != index {
            self.selected_file = index;
            self.diff_top = 0;
            self.diff_left = 0;
        }
    }

    fn move_row(&mut self, delta: isize) {
        if self.diff_open {
            self.diff_top = self
                .diff_page
                .clamp(self.diff_top.saturating_add_signed(delta));
        } else {
            match self.tab {
                Tab::Activity => {
                    self.activity_top = self
                        .activity_page
                        .clamp(self.activity_top.saturating_add_signed(delta));
                }
                Tab::Files => self.select_file(self.selected_file.saturating_add_signed(delta)),
                Tab::Agents => {
                    self.selected_agent = self
                        .selected_agent
                        .saturating_add_signed(delta)
                        .min(self.agent_ids.len().saturating_sub(1));
                }
            }
        }
    }

    pub(super) fn navigate(&mut self, key: &Command) -> bool {
        if !self.focused {
            return false;
        }
        self.background.clear_pointer();
        if self.background.confirming.is_some() {
            return true;
        }
        if let Some(detail) = &mut self.background.detail {
            detail.navigate(key);
            return true;
        }
        if self.tab == Tab::Activity && self.background.has_entries() {
            let step = match *key {
                Command::Vertical(delta) => Some(delta),
                Command::Home => Some(-isize::MAX),
                Command::End => Some(isize::MAX),
                _ => None,
            };
            if let Some(delta) = step {
                self.background.select(delta);
                return true;
            }
        }
        match *key {
            Command::Vertical(delta) => self.move_row(delta),
            Command::Page(delta) | Command::HistoryPage(delta) => {
                let page = if self.diff_open {
                    self.diff_page
                } else {
                    match self.tab {
                        Tab::Activity => self.activity_page,
                        Tab::Files => self.file_page,
                        Tab::Agents => self.agent_page,
                    }
                };
                self.move_row(delta * page.visible.max(1) as isize);
            }
            Command::Home => self.move_row(-isize::MAX),
            Command::End => self.move_row(isize::MAX),
            Command::Left | Command::Right => {
                let delta = if matches!(key, Command::Left) { -1 } else { 1 };
                if self.diff_open {
                    self.diff_left = self.diff_left.saturating_add_signed(delta * 8);
                } else {
                    self.tab.cycle(delta);
                }
            }
            _ => {}
        }
        true
    }

    pub(super) fn previous_tab(&mut self) -> bool {
        if !self.focused || self.diff_open {
            return false;
        }
        self.background.clear_pointer();
        if self.background.detail.is_none() && self.background.confirming.is_none() {
            self.tab.cycle(-1);
        }
        true
    }

    fn activate(&mut self) -> Option<usize> {
        if self.diff_open {
            self.diff_open = false;
        } else if self.tab == Tab::Files && self.selected().is_some() {
            self.diff_open = true;
        } else if self.tab == Tab::Activity {
            self.background.open(self.background.selected);
        } else if self.tab == Tab::Agents {
            return Some(
                self.agent_ids
                    .get(self.selected_agent)
                    .copied()
                    .unwrap_or(0),
            );
        }
        None
    }

    pub fn key(&mut self, byte: u8) -> (bool, Option<usize>) {
        if byte != 27 {
            self.background.clear_pointer();
        }
        if self.focused
            && self.tab == Tab::Activity
            && !matches!(byte, 3 | 4 | 27)
            && self.background.key(byte)
        {
            return (true, None);
        }
        if byte == 24 {
            self.toggle();
            self.selection_events.push(SelectionEvent::Clear);
            return (true, None);
        }
        if !self.focused || matches!(byte, 3 | 4 | 20 | 27) {
            return (false, None);
        }
        match byte {
            9 if !self.diff_open => self.tab.cycle(1),
            13 => return (true, self.activate()),
            _ => {}
        }
        (true, None)
    }

    pub fn tracks_motion(&self) -> bool {
        self.layout.panel
            && (self.background.detail.is_some()
                || self
                    .hits
                    .iter()
                    .any(|p| matches!(p.hit, Hit::Background(_))))
    }

    fn hit(&self, col: usize, row: usize) -> Option<Hit> {
        self.hits
            .iter()
            .find(|hit| hit.row == row && hit.span.contains(&col))
            .map(|target| target.hit)
    }

    // Hover never transfers keyboard focus or changes the target of X/Enter.
    pub(super) fn hover(&mut self, col: usize, row: usize) -> bool {
        if let Some(detail) = &mut self.background.detail {
            let hovered = detail.over_close(col, row);
            let copy = detail.over_copy(col, row) && self.background.confirming.is_none();
            let changed = detail.close_hovered != hovered || detail.copy_hovered != copy;
            detail.close_hovered = hovered;
            detail.copy_hovered = copy;
            return changed;
        }
        let hovered = match self.hit(col, row) {
            Some(Hit::Background(index)) if self.background.confirming.is_none() => Some(index),
            _ => None,
        };
        std::mem::replace(&mut self.background.hovered, hovered) != hovered
    }

    pub(super) fn pointer(
        &mut self,
        mouse: &super::Mouse,
        event: Option<Scroll>,
    ) -> Option<Scroll> {
        if mouse.is_motion() {
            self.hover(mouse.col, mouse.row);
            return None;
        }
        let pointer = event?;
        if let Some(id) = self.pressed_agent {
            match pointer {
                Scroll::Release { .. } => {
                    self.pressed_agent = None;
                    if mouse.button == 0
                        && let Some(Hit::Agent(index)) = self.hit(mouse.col, mouse.row)
                        && self.agent_ids.get(index).copied() == Some(id)
                    {
                        self.open_agent = Some(id);
                    }
                    return None;
                }
                Scroll::Drag { .. } => return None,
                _ => self.pressed_agent = None,
            }
        }
        if let Some(index) = self.background.pressed {
            match pointer {
                Scroll::Release { .. } => {
                    self.background.pressed = None;
                    if mouse.button == 0
                        && self.hit(mouse.col, mouse.row) == Some(Hit::Background(index))
                    {
                        self.background.open(index);
                    }
                    return None;
                }
                Scroll::Drag { .. } => return None,
                _ => self.background.clear_pointer(),
            }
        }
        let layout = self.layout;
        if let Some(detail) = &mut self.background.detail {
            match pointer {
                Scroll::Press {
                    col,
                    row,
                    ctrl: false,
                } if detail.over_close(col, row) => {
                    self.background.confirming = None;
                    self.background.detail = None;
                    self.selection_events.push(SelectionEvent::Clear);
                }
                Scroll::Press {
                    col,
                    row,
                    ctrl: false,
                } if detail.over_copy(col, row) && self.background.confirming.is_none() => {
                    detail.copy_requested = true;
                    self.selection_events.push(SelectionEvent::Clear);
                }
                Scroll::Press {
                    col,
                    row,
                    ctrl: false,
                } if self.background.confirming.is_none() => {
                    self.selection_events
                        .push(SelectionEvent::Press { col, row });
                }
                Scroll::Press { .. } => {
                    self.selection_events.push(SelectionEvent::Clear);
                }
                Scroll::Drag { col, row } if self.background.confirming.is_none() => {
                    self.selection_events
                        .push(SelectionEvent::Drag { col, row });
                }
                Scroll::Release { col, row } if self.background.confirming.is_none() => {
                    self.selection_events
                        .push(SelectionEvent::Release { col, row });
                }
                Scroll::Wheel { delta, .. } if self.background.confirming.is_none() => {
                    detail.scroll(delta)
                }
                _ => {}
            }
            return None;
        }
        if self.background.confirming.is_some() {
            return None;
        }
        if matches!(pointer, Scroll::Press { .. }) {
            self.background.clear_pointer();
        }
        match pointer {
            Scroll::Press { col, row, ctrl }
                if row < layout.header || layout.panel && col > layout.chat_cols =>
            {
                self.selection_events.push(SelectionEvent::Clear);
                if ctrl {
                    return None;
                }
                match self.hit(col, row) {
                    Some(Hit::Toggle) => self.toggle(),
                    Some(Hit::Visibility) => {
                        self.focused = !layout.panel;
                        self.shown = Some(self.focused);
                        self.diff_open = false;
                    }
                    Some(Hit::Tab(tab)) => {
                        self.focused = true;
                        self.tab = tab;
                    }
                    Some(Hit::Background(index)) => {
                        self.focused = true;
                        self.background.pressed = Some(index);
                    }
                    Some(Hit::File(index)) => {
                        self.focused = true;
                        self.select_file(index);
                    }
                    Some(Hit::Agent(index)) => {
                        self.focused = true;
                        self.selected_agent = index;
                        // Press highlights the row; the release opens the agent.
                        // Arrow keys and wheel steps only move the selection.
                        self.pressed_agent = self.agent_ids.get(index).copied();
                    }
                    Some(Hit::Diff) => {
                        self.focused = true;
                        self.activate();
                    }
                    Some(Hit::Back) => {
                        self.escape();
                    }
                    None if row >= layout.header => self.focused = true,
                    None => {}
                }
                None
            }
            Scroll::Wheel { col, row, delta }
                if row < layout.header || layout.panel && col > layout.chat_cols =>
            {
                // One notch moves a sidebar list by one row; `scroll_lines`
                // only applies to the chat transcript.
                if matches!(self.hit(col, row), Some(Hit::Background(_))) {
                    self.background.scroll(row, delta.signum());
                } else if row >= layout.header {
                    let step = if self.diff_open {
                        delta
                    } else {
                        delta.signum()
                    };
                    self.move_row(step);
                }
                None
            }
            Scroll::Press { col, row, ctrl } => {
                self.focused = false;
                Some(Scroll::Press {
                    col,
                    row: row - layout.header,
                    ctrl,
                })
            }
            Scroll::Wheel { col, row, delta } => Some(Scroll::Wheel {
                col,
                row: row - layout.header,
                delta,
            }),
            Scroll::Drag { col, row } => {
                if row < layout.header {
                    Some(Scroll::Drag { col: 0, row: 0 })
                } else {
                    Some(Scroll::Drag {
                        col,
                        row: row - layout.header,
                    })
                }
            }
            Scroll::Release { col, row } => {
                if row < layout.header {
                    Some(Scroll::Release { col: 0, row: 0 })
                } else {
                    Some(Scroll::Release {
                        col,
                        row: row - layout.header,
                    })
                }
            }
            other => Some(other),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refresh_scope_tracks_the_visible_tab() {
        let mut workspace = Workspace::new(PathBuf::new());
        workspace.tab = Tab::Files;
        assert_eq!(workspace.refresh_kind(), Refresh::Header);
        workspace.layout.panel = true;
        assert_eq!(workspace.refresh_kind(), Refresh::Files);
        workspace.tab = Tab::Activity;
        assert_eq!(workspace.refresh_kind(), Refresh::Count);
        workspace.tab = Tab::Agents;
        assert_eq!(workspace.refresh_kind(), Refresh::Count);
    }

    #[test]
    fn files_refresh_waits_after_slow_jobs_and_leaves_lighter_checks_covered() {
        let mut workspace = Workspace::new(PathBuf::new());
        workspace.layout.panel = true;
        workspace.tab = Tab::Files;
        let (send, receive) = mpsc::channel();
        workspace.refresh_job = Some((Refresh::Files, receive));
        let now = Instant::now() + Duration::from_secs(30);
        workspace.tick(now, false);
        assert!(workspace.refresh_job.is_some());
        drop(send);
        workspace.tick(now, false);
        assert!(workspace.refresh_job.is_none());
        assert_eq!(
            workspace.refresh_at,
            [
                Some(now + Duration::from_secs(10)),
                Some(now + Duration::from_secs(8)),
                Some(now + Duration::from_secs(3)),
            ]
        );
        workspace.tick(now + Duration::from_secs(2), false);
        assert!(workspace.refresh_job.is_none());
    }
}
