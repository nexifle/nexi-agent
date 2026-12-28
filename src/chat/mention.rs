//! `@` file mentions in the composer.
//!
//! The picker opens above the composer whenever the cursor sits in an `@`
//! token. It is not modal: typing keeps editing the draft, left/right moves
//! the cursor, and the query follows the text between `@` and the cursor.
//!
//! The layer keeps the three pieces that fx (the upstream of
//! `nexi_file_index`) has outside its file index:
//!
//! - the `@` token codec: a bare token holds path-safe characters only, and a
//!   path with spaces or punctuation is quoted (`@"my folder/file.txt"`) with
//!   canonical escapes. Token boundaries are this grammar, not shell syntax:
//!   nothing here is expanded or passed to a shell.
//! - recent paths from the global prompt history: only canonical tokens that
//!   name a representable path are promoted, and the index decides whether
//!   the path still exists.
//! - the folder job: explicit-path queries run in a worker thread with a
//!   cooperative cancel flag, tagged with an episode and the scope epoch, and
//!   a result is applied only when both still match.
//!
//! Before insertion the selected row is revalidated against the file system
//! (`is_current_candidate_kind*`), so a row that goes stale after it was
//! listed is refused instead of inserted.

use super::*;
use nexi_file_index::{
    AccessScope, CandidateKind, FileIndex, MAX_PATH_LEN, MAX_RECENT_CANDIDATES, PICKER_CAPACITY,
    PathCompletionError, QueryMode, Revision, SearchResult, State, complete_cancellable,
    is_current_candidate_kind_in, parse_explicit_query, query_mode,
};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, TryRecvError};

/// The maximum number of rows the picker keeps, matching fx's picker window.
const MAX_ROWS: usize = PICKER_CAPACITY;

/// One `@` token around the composer cursor.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Token {
    /// Byte offset of the `@`.
    pub start: usize,
    /// Byte offset just past the whole token.
    pub end: usize,
    /// Decoded query up to the cursor.
    pub query: String,
    /// Whether the token is quoted (`@"…"`).
    pub quoted: bool,
}

/// Which lookup produced the rows shown right now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Source {
    /// The workspace file index.
    Index,
    /// A one-folder listing.
    Folder,
}

/// Where the last painted picker sits on screen, in the chat area's own
/// coordinates: zero-based rows and one-based columns. Pointer hits use it so
/// a click can only land on a row that was actually drawn.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PanelView {
    pub top: usize,
    pub height: usize,
    pub items_top: usize,
    pub items: usize,
    pub first: usize,
    pub count: usize,
    pub cols: usize,
}

struct FolderJob {
    episode: u64,
    scope_epoch: u64,
    cancel: Arc<AtomicBool>,
    receiver: Receiver<Result<Vec<SearchResult>, PathCompletionError>>,
}

/// The `@` picker state, including the background index and the folder job.
pub struct Mention {
    index: FileIndex,
    index_activated: bool,
    attached: bool,
    workspace_root: String,
    workspace_label: String,
    home: Option<String>,
    scope: AccessScope,
    scope_epoch: u64,
    open: bool,
    token: Option<Token>,
    query: String,
    source: Source,
    rows: Vec<SearchResult>,
    selected: usize,
    error: String,
    pending: bool,
    episode: u64,
    job: Option<FolderJob>,
    /// Token snapshot closed with Esc or consumed by an insertion, so a
    /// render or cursor sync does not reopen the panel immediately.
    dismissed: Option<(usize, usize, String)>,
    revision: Option<Revision>,
    recent_cache: Vec<String>,
    recent_key: Option<(usize, Option<String>)>,
    view: Option<PanelView>,
    /// Row index held down by the pointer. Selection happens on release.
    pressed: Option<usize>,
    /// Avoids scheduling repeated refreshes on every keystroke while open.
    refreshed_this_open: bool,
    /// Tracks whether the user moved selection manually since the query changed.
    selection_moved: bool,
    /// Cooldown timestamp for focus-regain workspace refreshes to avoid
    /// redundant rescans/snapshot rewrites when switching tabs rapidly.
    last_focus_refresh: Option<std::time::Instant>,
}

impl Default for Mention {
    fn default() -> Self {
        Self {
            index: FileIndex::new(),
            index_activated: false,
            attached: false,
            workspace_root: String::new(),
            workspace_label: String::new(),
            home: None,
            scope: AccessScope::primary_only(""),
            scope_epoch: 0,
            open: false,
            token: None,
            query: String::new(),
            source: Source::Index,
            rows: Vec::new(),
            selected: 0,
            error: String::new(),
            pending: false,
            episode: 0,
            job: None,
            dismissed: None,
            revision: None,
            recent_cache: Vec::new(),
            recent_key: None,
            view: None,
            pressed: None,
            refreshed_this_open: false,
            selection_moved: false,
            last_focus_refresh: None,
        }
    }
}

impl Drop for Mention {
    fn drop(&mut self) {
        self.cancel_job();
    }
}

impl Mention {
    /// Starts indexing `root` and remembers it as the directory explicit-path
    /// queries and stale checks resolve against. A missing workspace keeps the
    /// picker closed instead of listing another directory.
    pub fn attach(&mut self, root: &Path, cache: Option<&Path>) {
        self.cancel_job();
        let canonical = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
        let Some(root_text) = canonical.to_str().map(str::to_owned) else {
            self.attached = false;
            self.close();
            return;
        };
        if self.attached && self.workspace_root == root_text {
            return;
        }
        self.workspace_label = canonical
            .file_name()
            .and_then(|name| name.to_str())
            .filter(|name| !name.is_empty())
            .unwrap_or("workspace")
            .to_owned();
        self.workspace_root = root_text.clone();
        self.scope = AccessScope::primary_only(&root_text);
        self.scope_epoch = self.scope_epoch.wrapping_add(1);
        self.index = match cache {
            Some(dir) => FileIndex::with_cache_dir(dir),
            None => FileIndex::new(),
        };
        self.index_activated = false;
        self.revision = None;
        self.recent_cache.clear();
        self.recent_key = None;
        self.dismissed = None;
        self.attached = true;
        self.close();
        if self.home.is_none() {
            self.home = std::env::home_dir().and_then(|dir| dir.to_str().map(str::to_owned));
        }
    }

    fn cancel_job(&mut self) {
        if let Some(job) = self.job.take() {
            job.cancel.store(true, Ordering::Release);
        }
    }

    /// Closes the panel and cancels any folder job. The dismissal snapshot is
    /// kept: it belongs to the token, not to the open panel.
    pub fn close(&mut self) {
        self.cancel_job();
        self.open = false;
        self.token = None;
        self.query.clear();
        self.rows.clear();
        self.selected = 0;
        self.error.clear();
        self.pending = false;
        self.view = None;
        self.pressed = None;
        self.refreshed_this_open = false;
        self.selection_moved = false;
        self.episode = self.episode.wrapping_add(1);
    }

    /// Lazily starts the background file index on first `@` mention lookup.
    pub(crate) fn ensure_index_started(&mut self) {
        if !self.attached || self.index_activated {
            return;
        }
        self.index_activated = true;
        self.index.ensure_scope_epoch(&self.scope, self.scope_epoch);
    }

    /// Requests a background refresh of the attached workspace index when idle.
    pub(crate) fn refresh_workspace(&mut self) {
        if !self.attached || !self.index_activated || self.index.is_loading() {
            return;
        }
        self.index.refresh();
    }

    /// Focus-regain refresh throttled with a 30s cooldown to avoid unnecessary
    /// workspace rescans and disposable snapshot rewrites on rapid tab switches.
    pub(crate) fn refresh_workspace_on_focus(&mut self) {
        if !self.attached || !self.index_activated || self.index.is_loading() {
            return;
        }
        const FOCUS_REFRESH_COOLDOWN: std::time::Duration = std::time::Duration::from_secs(30);
        let now = std::time::Instant::now();
        if self
            .last_focus_refresh
            .is_some_and(|prev| now.duration_since(prev) < FOCUS_REFRESH_COOLDOWN)
        {
            return;
        }
        self.last_focus_refresh = Some(now);
        self.index.refresh();
    }

    /// Drops transient editor state after a session switch; the workspace
    /// index and its scope stay attached.
    pub fn reset_editor(&mut self) {
        self.close();
        self.dismissed = None;
        self.refresh_workspace();
    }

    pub fn is_open(&self) -> bool {
        self.open
    }

    pub(crate) fn rows(&self) -> &[SearchResult] {
        &self.rows
    }

    pub(crate) fn selected(&self) -> usize {
        self.selected
    }

    pub(crate) fn error(&self) -> &str {
        &self.error
    }

    pub(crate) fn pending(&self) -> bool {
        self.pending
    }

    pub(crate) fn index_loading(&self) -> bool {
        self.index.state() == State::Loading
    }

    /// Records where the last frame painted the panel. A press is cancelled
    /// when the panel moves or closes under the pointer.
    pub(crate) fn set_panel_view(&mut self, view: Option<PanelView>) {
        if self.pressed.is_some() && self.view != view {
            self.pressed = None;
        }
        self.view = view;
    }

    #[cfg(test)]
    pub(crate) fn panel_view(&self) -> Option<PanelView> {
        self.view
    }

    /// Row under a pointer in chat-area coordinates, when it names a drawn
    /// item. Rows and placeholders are not clickable.
    pub(crate) fn row_at(&self, col: usize, row: usize) -> Option<usize> {
        let view = self.view?;
        if col == 0 || col > view.cols {
            return None;
        }
        if row < view.items_top || row >= view.items_top.checked_add(view.items)? {
            return None;
        }
        let index = view.first.checked_add(row - view.items_top)?;
        (index < view.count && index < self.rows.len()).then_some(index)
    }

    pub(crate) fn panel_contains(&self, col: usize, row: usize) -> bool {
        self.view.is_some_and(|view| {
            col >= 1
                && col <= view.cols
                && row >= view.top
                && row < view.top.saturating_add(view.height)
        })
    }

    pub(crate) fn pressed(&self) -> Option<usize> {
        self.pressed
    }

    pub(crate) fn press_row(&mut self, index: usize) {
        self.pressed = Some(index);
    }

    pub(crate) fn clear_pressed(&mut self) {
        self.pressed = None;
    }

    fn take_pressed(&mut self) -> Option<usize> {
        self.pressed.take()
    }

    /// Header context: the folder prefix of an explicit query, or the
    /// workspace name while searching the index.
    pub(crate) fn context_label(&self) -> String {
        if let Some(parsed) = parse_explicit_query(&self.query) {
            return parsed.display_prefix.to_owned();
        }
        if self.workspace_label.is_empty() {
            "workspace".to_owned()
        } else {
            self.workspace_label.clone()
        }
    }

    /// Right-side progress note while a lookup is still in flight.
    pub(crate) fn progress_note(&self) -> Option<String> {
        if self.pending {
            return Some("listing".to_owned());
        }
        if self.source == Source::Index && self.index_loading() {
            let count = self.index.count();
            return Some(if count == 0 {
                "indexing".to_owned()
            } else {
                format!("indexing {count}")
            });
        }
        None
    }

    fn selected_path(&self) -> Option<&str> {
        self.rows.get(self.selected).map(|row| row.path.as_str())
    }

    fn recent_paths(&mut self, history: &history::PromptHistory) -> Vec<String> {
        let key = (history.len(), history.entry(0).map(str::to_owned));
        if self.recent_key.as_ref() != Some(&key) {
            let prompts = (0..history.len()).filter_map(|index| history.entry(index));
            self.recent_cache = collect_recent_paths(prompts, MAX_RECENT_CANDIDATES);
            self.recent_key = Some(key);
        }
        self.recent_cache.clone()
    }

    fn refresh_index(&mut self, recent: Vec<String>, preserve_selection: bool) {
        let previous = if preserve_selection {
            self.selected_path().map(str::to_owned)
        } else {
            None
        };
        let refs: Vec<&str> = recent.iter().map(String::as_str).collect();
        let rows = self.index.search(&self.query, &refs);
        self.rows = rows.into_iter().take(MAX_ROWS).collect();
        self.source = Source::Index;
        self.pending = false;
        self.pressed = None;
        self.error.clear();
        if self.index.state() == State::Failed && self.rows.is_empty() {
            self.error = "File index unavailable.".to_owned();
        }
        self.selected = previous
            .and_then(|path| self.rows.iter().position(|row| row.path == path))
            .unwrap_or(0);
        self.clamp_selection();
    }

    fn clamp_selection(&mut self) {
        if self.selected >= self.rows.len() {
            self.selected = self.rows.len().saturating_sub(1);
        }
    }

    /// Default selection for a folder listing: the first child rather than
    /// the folder row itself, so drilling in does not land on a no-op. An
    /// empty folder keeps the folder row selectable.
    fn apply_folder_rows(&mut self, rows: Vec<SearchResult>) {
        self.source = Source::Folder;
        self.rows = rows;
        self.pressed = None;
        self.selection_moved = false;
        self.error.clear();
        self.pending = false;
        let folder_self = self
            .query
            .strip_suffix('/')
            .filter(|folder| !folder.ends_with('/'))
            .is_some_and(|folder| {
                self.rows
                    .first()
                    .is_some_and(|row| row.kind == CandidateKind::Directory && row.path == folder)
            });
        self.selected = usize::from(folder_self && self.rows.len() > 1);
        self.clamp_selection();
    }
    fn start_folder_job(&mut self) {
        self.cancel_job();
        self.error.clear();
        self.pending = false;
        self.selected = 0;
        self.selection_moved = false;
        self.source = Source::Folder;
        self.rows.clear();
        self.pressed = None;
        let workspace_root = self.workspace_root.clone();
        let home = self.home.clone();
        let cancel = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&cancel);
        let (sender, receiver) = mpsc::channel();
        let query_for_job = self.query.clone();
        self.pending = true;
        let spawned = std::thread::Builder::new()
            .name("nexi-mention-folder".to_owned())
            .spawn(move || {
                let result = complete_cancellable(
                    &workspace_root,
                    home.as_deref(),
                    &query_for_job,
                    Some(&flag),
                    PICKER_CAPACITY,
                );
                let _ = sender.send(result);
            });
        match spawned {
            Ok(_) => {
                self.job = Some(FolderJob {
                    episode: self.episode,
                    scope_epoch: self.scope_epoch,
                    cancel,
                    receiver,
                });
            }
            Err(_) => {
                // Thread creation failing is rare; report it instead of
                // silently showing nothing.
                self.pending = false;
                self.error = "Could not start the folder lookup.".to_owned();
            }
        }
    }
}

// The two helpers below need `Chat` for the prompt history, so they live on
// `Chat` while keeping the state machine in this module.

fn scan_quoted(line: &str, content_start: usize) -> (usize, Option<usize>) {
    let mut chars = line[content_start..].char_indices();
    while let Some((offset, ch)) = chars.next() {
        let index = content_start + offset;
        if ch == '\\' {
            match chars.next() {
                Some(_) => continue,
                None => return (line.len(), None),
            }
        }
        if ch == '"' {
            return (index, Some(index));
        }
        if ch.is_control() {
            return (index, None);
        }
    }
    (line.len(), None)
}

/// Characters that need no quoting inside an `@` token. Everything else,
/// including whitespace and punctuation, is quoted so the token has exactly
/// one spelling. This is the token grammar, not shell syntax.
fn is_bare_char(ch: char) -> bool {
    if ch.is_ascii() {
        return ch.is_ascii_alphanumeric()
            || matches!(ch, '/' | '.' | '_' | '-' | '+' | '~' | '@' | '%' | '=');
    }
    if ch.is_whitespace() {
        return false;
    }
    let mut buffer = [0u8; 4];
    nexi_file_index::text::is_terminal_safe(ch.encode_utf8(&mut buffer))
}

fn at_token_boundary(previous: Option<char>) -> bool {
    previous.is_none_or(|ch| !is_bare_char(ch))
}

fn needs_quote(path: &str) -> bool {
    path.chars().any(|ch| !is_bare_char(ch))
}

fn encode_body(path: &str) -> String {
    let mut out = String::with_capacity(path.len());
    for ch in path.chars() {
        if ch == '"' || ch == '\\' {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

/// Encodes a path as the payload of a completed `@` token (without `@`).
pub fn encode_payload(path: &str) -> String {
    if needs_quote(path) {
        format!("\"{}\"", encode_body(path))
    } else {
        path.to_owned()
    }
}

/// Encodes a path as an open quoted token for folder navigation, so the user
/// can keep typing inside the same token.
fn encode_payload_open(path: &str) -> String {
    if needs_quote(path) {
        format!("\"{}", encode_body(path))
    } else {
        path.to_owned()
    }
}

/// Decodes a token payload. Accepts the grammar but does not require the
/// canonical spelling; [`decode_reference`] adds that check.
pub fn decode_payload(raw: &str) -> Option<String> {
    if raw.starts_with('"') {
        if raw.len() < 2 || !raw.ends_with('"') {
            return None;
        }
        let inner = &raw[1..raw.len() - 1];
        let mut out = String::with_capacity(inner.len());
        let mut chars = inner.chars();
        while let Some(ch) = chars.next() {
            if ch == '\\' {
                match chars.next()? {
                    '"' => out.push('"'),
                    '\\' => out.push('\\'),
                    _ => return None,
                }
            } else if ch == '"' || ch.is_control() {
                return None;
            } else {
                out.push(ch);
            }
        }
        Some(out)
    } else {
        if raw.is_empty() || raw.chars().any(|ch| !is_bare_char(ch)) {
            return None;
        }
        Some(raw.to_owned())
    }
}

/// Decodes a token from prompt history. Only canonical tokens that name a
/// representable path are promoted: a non-canonical escape or an unnecessary
/// pair of quotes does not become a recent path.
pub fn decode_reference(raw: &str) -> Option<String> {
    let decoded = decode_payload(raw)?;
    if decoded.len() > MAX_PATH_LEN
        || !nexi_file_index::text::is_representable(&decoded)
        || encode_payload(&decoded) != raw
    {
        return None;
    }
    Some(decoded)
}

/// Decodes the quoted content before the cursor. An unfinished escape at the
/// very end is ignored while the user is still typing.
fn decode_prefix(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            match chars.next() {
                Some('"') => out.push('"'),
                Some('\\') => out.push('\\'),
                Some(other) => {
                    out.push('\\');
                    out.push(other);
                }
                None => {}
            }
        } else {
            out.push(ch);
        }
    }
    out
}

/// Finds the `@` token containing `cursor` in `text`.
///
/// A token starts at `@` at the start of the text or after a character that
/// cannot continue a bare token (whitespace or punctuation). A bare token
/// holds bare characters; a quoted token starts `@"` and ends at its
/// unescaped closing quote (or at the end of the line while still open). A
/// closed quoted token is active only while the cursor is inside its quotes.
pub fn token_at(text: &str, cursor: usize) -> Option<Token> {
    let cursor = cursor.min(text.len());
    if cursor == 0 || !text.is_char_boundary(cursor) {
        return None;
    }
    let line_start = text[..cursor].rfind('\n').map_or(0, |index| index + 1);
    let line_end = text[cursor..]
        .find('\n')
        .map_or(text.len(), |index| cursor + index);
    let line = &text[line_start..line_end];
    let cursor_rel = cursor - line_start;
    let mut pos = 0usize;
    while pos <= cursor_rel && pos < line.len() {
        let ch = line[pos..].chars().next()?;
        let boundary = at_token_boundary(line[..pos].chars().next_back());
        if ch == '@' && boundary {
            let after = pos + 1;
            if line[after..].starts_with('"') {
                let content_start = after + 1;
                let (content_end, closing) = scan_quoted(line, content_start);
                let token_end = closing.map_or(content_end, |quote| quote + 1);
                if cursor_rel >= content_start && cursor_rel <= content_end {
                    let query = decode_prefix(&line[content_start..cursor_rel]);
                    return Some(Token {
                        start: line_start + pos,
                        end: line_start + token_end,
                        query,
                        quoted: true,
                    });
                }
                pos = token_end.max(pos + 1);
                continue;
            }
            let content_start = after;
            let mut end = content_start;
            for (offset, ch) in line[content_start..].char_indices() {
                if !is_bare_char(ch) {
                    break;
                }
                end = content_start + offset + ch.len_utf8();
            }
            if cursor_rel >= content_start && cursor_rel <= end {
                return Some(Token {
                    start: line_start + pos,
                    end: line_start + end,
                    query: line[content_start..cursor_rel].to_owned(),
                    quoted: false,
                });
            }
            pos = end.max(pos + 1);
            continue;
        }
        pos += ch.len_utf8();
    }
    None
}

/// Every canonical `@` mention in one prompt, in reading order.
fn mentioned_paths(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut index = 0usize;
    while index < text.len() {
        let ch = text[index..].chars().next().unwrap();
        let boundary = at_token_boundary(text[..index].chars().next_back());
        if ch == '@' && boundary {
            let after = index + 1;
            if text[after..].starts_with('"') {
                let content_start = after + 1;
                let line_end = text[content_start..]
                    .find('\n')
                    .map_or(text.len(), |offset| content_start + offset);
                let line = &text[..line_end];
                let (_, closing) = scan_quoted(line, content_start);
                if let Some(quote) = closing {
                    let payload = &text[after..=quote];
                    if let Some(path) = decode_reference(payload) {
                        out.push(path);
                    }
                    index = quote + 1;
                    continue;
                }
                index = line_end.max(index + 1);
                continue;
            }
            let mut end = after;
            for (offset, ch) in text[after..].char_indices() {
                if !is_bare_char(ch) {
                    break;
                }
                end = after + offset + ch.len_utf8();
            }
            if let Some(path) = decode_reference(&text[after..end]) {
                out.push(path);
            }
            index = end.max(index + 1);
            continue;
        }
        index += ch.len_utf8();
    }
    out
}

/// Recent mention paths from prompts, newest prompt first, deduplicated and
/// capped at `limit`. Only canonical tokens are promoted.
pub fn collect_recent_paths<'a>(
    prompts: impl IntoIterator<Item = &'a str>,
    limit: usize,
) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    if limit == 0 {
        return out;
    }
    for prompt in prompts {
        for path in mentioned_paths(prompt) {
            if out.contains(&path) {
                continue;
            }
            if out.len() == limit {
                return out;
            }
            out.push(path);
        }
    }
    out
}

impl Chat {
    /// Attaches the workspace the `@` picker searches and lists.
    pub fn attach_mention_workspace(&mut self, root: &Path, cache: Option<&Path>) {
        self.mention.attach(root, cache);
    }

    /// Whether the loop must keep waking to poll an open picker.
    pub fn mention_busy(&self) -> bool {
        (self.mention.open && self.mention.pending) || self.mention.index.is_loading()
    }

    /// Keeps the picker in step with the draft and the cursor. Called after
    /// edits, cursor moves and before keys that act on the selection.
    pub(crate) fn sync_mention(&mut self) {
        let blocked = !self.mention.attached
            || self.composer_panel.is_some()
            || self.picker.is_some()
            || self.panel.is_some()
            || self.workspace_focused()
            || self.draft.trim_start().starts_with('/');
        if blocked {
            if self.mention.open || self.mention.job.is_some() || self.mention.pending {
                self.mention.close();
            }
            return;
        }
        let Some(token) = token_at(&self.draft, self.cursor) else {
            self.mention.dismissed = None;
            if self.mention.open || self.mention.job.is_some() || self.mention.pending {
                self.mention.close();
            }
            return;
        };
        if let Some((start, end, raw)) = &self.mention.dismissed
            && *start == token.start
            && *end == token.end
            && self.draft.get(token.start..token.end) == Some(raw.as_str())
        {
            if self.mention.open || self.mention.job.is_some() {
                self.mention.close();
            } else {
                self.mention.pending = false;
            }
            return;
        }
        self.mention.dismissed = None;
        let same =
            self.mention.open
                && self.mention.token.as_ref().is_some_and(|current| {
                    current.start == token.start && current.end == token.end
                })
                && self.mention.query == token.query;
        if same {
            self.mention.token = Some(token);
            return;
        }
        self.mention.query = token.query.clone();
        self.mention.token = Some(token);
        self.mention.open = true;
        self.mention.error.clear();
        self.mention.selected = 0;
        self.mention.selection_moved = false;
        self.mention.episode = self.mention.episode.wrapping_add(1);
        self.start_mention_lookup();
    }

    fn start_mention_lookup(&mut self) {
        self.mention.cancel_job();
        let query = self.mention.query.clone();
        if query_mode(&query) == QueryMode::WorkspaceIndex {
            self.mention.ensure_index_started();
            if !self.mention.refreshed_this_open {
                self.mention.refreshed_this_open = true;
                self.mention.refresh_workspace();
            }
            let recent = self.mention.recent_paths(&self.history);
            self.mention.refresh_index(recent, false);
            return;
        }
        self.mention.start_folder_job();
    }

    fn apply_folder_result(&mut self, result: Result<Vec<SearchResult>, PathCompletionError>) {
        match result {
            Ok(rows) => self.mention.apply_folder_rows(rows),
            Err(PathCompletionError::FolderMissing) => {
                // A query that names no folder falls back to the index.
                if !self.mention.refreshed_this_open {
                    self.mention.refreshed_this_open = true;
                    self.mention.refresh_workspace();
                }
                let recent = self.mention.recent_paths(&self.history);
                self.mention.refresh_index(recent, false);
            }
            Err(PathCompletionError::PathUnavailable) => {
                self.mention.source = Source::Folder;
                self.mention.rows.clear();
                self.mention.selected = 0;
                self.mention.pending = false;
                self.mention.error = "That folder is not available.".to_owned();
            }
            Err(PathCompletionError::NoSpaceLeft) => {
                self.mention.source = Source::Folder;
                self.mention.rows.clear();
                self.mention.selected = 0;
                self.mention.pending = false;
                self.mention.error = "Too many entries in that folder.".to_owned();
            }
            Err(PathCompletionError::Cancelled) => {}
        }
    }

    fn poll_mention_job(&mut self) -> bool {
        let Some(job) = self.mention.job.as_ref() else {
            return false;
        };
        match job.receiver.try_recv() {
            Ok(result) => {
                let job = self.mention.job.take().unwrap();
                if job.episode != self.mention.episode
                    || job.scope_epoch != self.mention.scope_epoch
                {
                    return false;
                }
                self.apply_folder_result(result);
                true
            }
            Err(TryRecvError::Empty) => false,
            Err(TryRecvError::Disconnected) => {
                self.mention.job = None;
                self.mention.pending = false;
                self.mention.error = "That folder is not available.".to_owned();
                true
            }
        }
    }

    /// Reaps the background loader, polls the folder job, and refreshes the
    /// rows when a generation changes. Returns whether the frame must redraw.
    pub(crate) fn tick_mention(&mut self) -> bool {
        if !self.mention.attached {
            return false;
        }
        let mut redraw = false;
        self.mention.index.join_thread_if_done();
        let revision = self.mention.index.revision();
        if self.mention.revision != Some(revision) {
            self.mention.revision = Some(revision);
            if self.mention.open && self.mention.source == Source::Index {
                let recent = self.mention.recent_paths(&self.history);
                let preserve = self.mention.selection_moved;
                self.mention.refresh_index(recent, preserve);
                redraw = true;
            }
        }
        if self.poll_mention_job() {
            redraw = true;
        }
        redraw
    }

    /// Moves the picker selection. Returns `false` when the panel has no rows
    /// so Up/Down keeps its composer meaning.
    pub(crate) fn mention_navigate(&mut self, step: isize) -> bool {
        if !self.mention.open || self.mention.rows.is_empty() {
            return false;
        }
        let last = self.mention.rows.len().saturating_sub(1);
        self.mention.selected = self.mention.selected.saturating_add_signed(step).min(last);
        self.mention.selection_moved = true;
        self.mention.clear_pressed();
        self.mention.error.clear();
        true
    }

    /// Routes pointer events to the open picker. A press only marks the row
    /// under the pointer for feedback; a release on the same row selects and
    /// accepts it, so dragging away cancels. Returns events that belong to
    /// something else.
    pub(super) fn mention_pointer(
        &mut self,
        mouse: &Mouse,
        event: Option<Scroll>,
        header: usize,
    ) -> Option<Scroll> {
        if !self.mention.open {
            self.mention.clear_pressed();
            return event;
        }
        match event {
            None => {
                self.mention.clear_pressed();
                None
            }
            Some(Scroll::Press {
                col,
                row,
                ctrl: false,
            }) => {
                if let Some(index) = self.mention.row_at(col, row) {
                    self.mention.press_row(index);
                    None
                } else {
                    self.mention.clear_pressed();
                    if self.mention.panel_contains(col, row) {
                        None
                    } else {
                        Some(Scroll::Press {
                            col,
                            row,
                            ctrl: false,
                        })
                    }
                }
            }
            Some(Scroll::Press {
                col,
                row,
                ctrl: true,
            }) => {
                self.mention.clear_pressed();
                Some(Scroll::Press {
                    col,
                    row,
                    ctrl: true,
                })
            }
            Some(Scroll::Release { col, row }) => {
                let Some(index) = self.mention.take_pressed() else {
                    return Some(Scroll::Release { col, row });
                };
                let row = mouse.row.checked_sub(header)?;
                if mouse.button == 0 && self.mention.row_at(mouse.col, row) == Some(index) {
                    self.mention.selected = index;
                    self.mention.error.clear();
                    self.mention_accept_selected();
                }
                None
            }
            Some(Scroll::Drag { .. }) => {
                if self.mention.pressed().is_some() {
                    None
                } else {
                    event
                }
            }
            other => {
                self.mention.clear_pressed();
                other
            }
        }
    }

    /// Esc closes the panel and keeps the typed token; the same token does not
    /// reopen until its text changes or the cursor leaves it.
    pub(crate) fn dismiss_mention(&mut self) {
        if let Some(token) = token_at(&self.draft, self.cursor) {
            let raw = self.draft[token.start..token.end].to_owned();
            self.mention.dismissed = Some((token.start, token.end, raw));
        }
        self.mention.close();
    }

    /// Tab accepts the selected row and never falls through to slash
    /// completion while the mention panel owns the selection.
    pub(crate) fn mention_tab(&mut self) -> bool {
        self.sync_mention();
        if !self.mention.open {
            return false;
        }
        if !self.mention.rows.is_empty() {
            self.mention_accept_selected();
        }
        true
    }

    /// Enter accepts the selected row. With no row to accept it closes the
    /// panel and consumes the key, so a mistyped mention cannot send the
    /// prompt by accident.
    pub(crate) fn mention_enter(&mut self) -> bool {
        self.sync_mention();
        if !self.mention.open {
            return false;
        }
        if !self.mention.rows.is_empty() {
            self.mention_accept_selected();
        } else if !self.mention.pending {
            self.dismiss_mention();
        }
        true
    }

    fn mention_accept_selected(&mut self) -> bool {
        let Some(row) = self.mention.rows.get(self.mention.selected).cloned() else {
            return false;
        };
        if !nexi_file_index::text::is_representable(&row.path) {
            self.mention.error = "That path cannot be inserted.".to_owned();
            return false;
        }
        let current = match self.mention.source {
            Source::Folder => is_current_candidate_kind_in(
                &self.mention.workspace_root,
                self.mention.home.as_deref(),
                &row.path,
                row.kind,
            ),
            Source::Index => self
                .mention
                .index
                .is_current_candidate_kind(&row.path, row.kind),
        };
        if !current {
            if self.mention.source == Source::Index {
                self.mention.index.refresh();
            }
            self.mention.error = "That path is no longer available.".to_owned();
            return false;
        }
        let Some(token) = token_at(&self.draft, self.cursor) else {
            self.mention.close();
            return false;
        };
        let directory = row.kind == CandidateKind::Directory;
        let path = row.path;
        if directory {
            let target = format!("{path}/");
            if self.mention.query != target {
                // Drill into the folder; keep a quoted path open so typing
                // continues inside the same token.
                let payload = encode_payload_open(&target);
                self.edit(token.start..token.end, &format!("@{payload}"));
                self.composer.manual = false;
                self.composer.preferred_column = None;
                self.mention.dismissed = None;
                self.sync_mention();
                return true;
            }
        }
        let full = if directory { format!("{path}/") } else { path };
        let mut text = format!("@{}", encode_payload(&full));
        if token.end == self.draft.len() {
            text.push(' ');
        }
        self.edit(token.start..token.end, &text);
        self.composer.manual = false;
        self.composer.preferred_column = None;
        self.mention.close();
        if let Some(inserted) = token_at(&self.draft, self.cursor) {
            let raw = self.draft[inserted.start..inserted.end].to_owned();
            self.mention
                .dismissed
                .replace((inserted.start, inserted.end, raw));
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn token_at_finds_bare_and_quoted_tokens_and_respects_boundaries() {
        let bare = token_at("see @src/ma", 11).expect("bare token");
        assert_eq!(bare.start, 4);
        assert_eq!(bare.end, 11);
        assert_eq!(bare.query, "src/ma");
        assert!(!bare.quoted);

        // `@` must start a token.
        assert_eq!(token_at("mail foo@bar", 12), None);
        let wrapped = token_at("(@src/main.rs)", 13).expect("after punctuation");
        assert_eq!((wrapped.start, wrapped.end), (1, 13));
        assert_eq!(wrapped.query, "src/main.rs");
        // Moving the cursor out of the token closes it.
        assert_eq!(
            token_at("see @src/ma end", 9),
            Some(Token {
                start: 4,
                end: 11,
                query: "src/".into(),
                quoted: false,
            })
        );
        assert_eq!(token_at("see @src/ma end", 16), None);
        // The nearest token at a boundary wins.
        let second = token_at("@one @two", 9).expect("second token");
        assert_eq!((second.start, second.query), (5, "two".into()));

        // Quoted paths keep spaces and escapes inside one token.
        let quoted = token_at("open @\"my dir/fi", 16).expect("quoted token");
        assert_eq!(quoted.start, 5);
        assert_eq!(quoted.end, 16);
        assert_eq!(quoted.query, "my dir/fi");
        assert!(quoted.quoted);
        let closed = "@\"a \\\"b\\\" c\"";
        let inside = token_at(closed, closed.len() - 1).expect("inside quotes");
        assert_eq!(inside.query, "a \"b\" c");
        assert_eq!(inside.end, closed.len());
        // After the closing quote the token is complete and not active.
        assert_eq!(token_at(closed, closed.len()), None);
        // An inner `@` inside quoted content belongs to the quoted token.
        let inner = "@\"say @hi\"";
        assert_eq!(token_at(inner, 9).expect("inner").query, "say @hi");
    }

    #[test]
    fn payload_encoding_quotes_only_what_the_grammar_needs_and_rejects_non_canonical() {
        assert_eq!(encode_payload("src/main.rs"), "src/main.rs");
        assert_eq!(encode_payload("naïve/файл.txt"), "naïve/файл.txt");
        assert_eq!(encode_payload("my dir/file.txt"), "\"my dir/file.txt\"");
        assert_eq!(encode_payload("a,b.txt"), "\"a,b.txt\"");
        assert_eq!(encode_payload("a\"b.txt"), "\"a\\\"b.txt\"");
        assert_eq!(encode_payload("a\\b.txt"), "\"a\\\\b.txt\"");

        for (path, payload) in [
            ("src/main.rs", "src/main.rs"),
            ("my dir/file.txt", "\"my dir/file.txt\""),
            ("a\"b.txt", "\"a\\\"b.txt\""),
            ("a\\b.txt", "\"a\\\\b.txt\""),
        ] {
            assert_eq!(decode_payload(payload).as_deref(), Some(path));
            assert_eq!(decode_reference(payload).as_deref(), Some(path));
        }

        // Non-canonical or malformed tokens never promote recent paths.
        assert_eq!(decode_reference("\"plain\""), None);
        assert_eq!(decode_reference("\"a\\qb\""), None);
        assert_eq!(decode_reference("a b"), None);
        assert_eq!(decode_reference(""), None);
        assert_eq!(decode_reference("\"unterminated"), None);
    }

    #[test]
    fn recent_paths_come_from_newest_prompts_without_duplicates() {
        let prompts = [
            "look at @src/main.rs, then @\"my dir/notes.txt\"!",
            "email foo@bar and @src/main.rs",
            "bad @\"plain\" and @\"bad\\q\" stay out",
            "again (@src/lib.rs)",
        ];
        assert_eq!(
            collect_recent_paths(prompts, 16),
            ["src/main.rs", "my dir/notes.txt", "src/lib.rs"]
        );
        assert_eq!(
            collect_recent_paths(prompts, 2),
            ["src/main.rs", "my dir/notes.txt"]
        );
        assert!(collect_recent_paths(prompts, 0).is_empty());
    }

    use std::time::{Duration, Instant};

    fn workspace() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        for (path, content) in [
            ("src/main.rs", "fn main() {}\n"),
            ("src/lib.rs", ""),
            ("src/widgets/button.rs", ""),
            ("my dir/notes.txt", "notes\n"),
            ("AGENTS.md", "# guide\n"),
        ] {
            let file = root.join(path);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, content).unwrap();
        }
        dir
    }

    fn wait_for(chat: &mut Chat, condition: impl Fn(&Chat) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            chat.tick();
            if condition(chat) {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "mention state did not settle: open={} pending={} rows={} error={} state={:?}",
                chat.mention.is_open(),
                chat.mention.pending,
                chat.mention.rows.len(),
                chat.mention.error,
                chat.mention.index.state()
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn attached(dir: &tempfile::TempDir, ready: bool) -> Chat {
        let mut chat = Chat {
            status: None,
            ..Default::default()
        };
        chat.composer.width = 60;
        chat.attach_mention_workspace(dir.path(), None);
        if ready {
            chat.mention.ensure_index_started();
            wait_for(&mut chat, |chat| {
                chat.mention.index.state() == State::Ready && chat.mention.index.count() > 0
            });
        }
        chat
    }

    #[test]
    fn mention_picker_filters_navigates_inserts_and_closes() {
        let dir = workspace();
        let mut chat = attached(&dir, true);
        chat.input(b"look at @main");
        assert!(chat.mention.is_open());
        assert_eq!(chat.mention.query, "main");
        let target = chat
            .mention
            .rows
            .iter()
            .position(|row| row.path == "src/main.rs")
            .expect("indexed file");
        for _ in 0..target {
            chat.input(b"\x1b[B");
        }
        assert_eq!(chat.mention.selected, target);
        chat.input(b"\r");
        assert_eq!(chat.draft, "look at @src/main.rs ");
        assert_eq!(chat.cursor, chat.draft.len());
        assert!(!chat.mention.is_open());
        assert!(chat.messages.is_empty());
    }

    #[test]
    fn directory_selection_drills_down_and_the_folder_row_finalizes() {
        let dir = workspace();
        let mut chat = attached(&dir, true);
        chat.input(b"@src/");
        wait_for(&mut chat, |chat| {
            chat.mention.is_open() && !chat.mention.pending && !chat.mention.rows.is_empty()
        });
        let rows = chat.mention.rows.clone();
        assert_eq!(rows[0].path, "src");
        assert_eq!(rows[0].kind, CandidateKind::Directory);
        assert!(rows.iter().any(|row| row.path == "src/main.rs"));
        assert_eq!(chat.mention.selected, 1, "first child is selected");
        chat.input(b"\x1b[A");
        assert_eq!(chat.mention.selected, 0);
        chat.input(b"\r");
        assert_eq!(chat.draft, "@src/ ");
        assert!(!chat.mention.is_open());
    }

    #[test]
    fn selecting_an_index_directory_drills_into_the_explicit_listing() {
        let dir = workspace();
        let mut chat = attached(&dir, true);
        chat.input(b"@src");
        let target = chat
            .mention
            .rows
            .iter()
            .position(|row| row.path == "src" && row.kind == CandidateKind::Directory)
            .expect("directory row");
        for _ in 0..target {
            chat.input(b"\x1b[B");
        }
        chat.input(b"\r");
        assert_eq!(chat.draft, "@src/");
        assert!(chat.mention.is_open());
        wait_for(&mut chat, |chat| {
            chat.mention.is_open() && !chat.mention.pending && !chat.mention.rows.is_empty()
        });
        assert_eq!(chat.mention.rows[0].path, "src");
        assert_eq!(chat.mention.selected, 1);
    }

    #[test]
    fn mention_index_starts_lazily_on_first_at_lookup() {
        let dir = workspace();
        let mut chat = attached(&dir, false);
        assert_eq!(chat.mention.index.state(), State::Idle);
        assert!(!chat.mention.index_activated);
        // Refreshing workspace while never activated stays idle.
        chat.mention.refresh_workspace();
        assert_eq!(chat.mention.index.state(), State::Idle);
        // Typing `@` activates the background index.
        chat.input(b"@main");
        assert!(chat.mention.index_activated);
        assert_ne!(chat.mention.index.state(), State::Idle);
    }

    #[test]
    fn quoted_mentions_round_trip_and_recent_paths_promote() {
        let dir = workspace();
        let mut chat = attached(&dir, true);
        chat.input(b"@\"my dir/not");
        wait_for(&mut chat, |chat| {
            chat.mention.is_open()
                && !chat.mention.pending
                && chat
                    .mention
                    .rows
                    .iter()
                    .any(|row| row.path == "my dir/notes.txt")
        });
        chat.input(b"\r");
        assert_eq!(chat.draft, "@\"my dir/notes.txt\" ");
        assert!(!chat.mention.is_open());
        chat.input(b"\r");
        assert_eq!(chat.messages.len(), 1);
        chat.input(b"@");
        assert_eq!(
            chat.mention.rows.first().map(|row| row.path.as_str()),
            Some("my dir/notes.txt")
        );
    }

    #[test]
    fn cursor_moves_track_the_token_and_escape_dismisses_until_text_changes() {
        let dir = workspace();
        let mut chat = attached(&dir, true);
        chat.input(b"see @src/main");
        wait_for(&mut chat, |chat| {
            chat.mention.is_open() && !chat.mention.pending && !chat.mention.rows.is_empty()
        });
        assert_eq!(chat.mention.query, "src/main");
        chat.input(b"\x1b[D");
        assert_eq!(chat.mention.query, "src/mai");
        for _ in 0..20 {
            chat.input(b"\x1b[D");
        }
        assert_eq!(chat.cursor, 0);
        assert!(!chat.mention.is_open());
        chat.input(b"\x1b[F");
        assert!(chat.mention.is_open());
        assert_eq!(chat.mention.query, "src/main");
        // Esc closes the panel, keeps the draft, and typing reopens it.
        chat.input(b"\x1b");
        assert!(chat.escape_pending());
        assert!(chat.expire_escape());
        assert!(!chat.mention.is_open());
        assert_eq!(chat.draft, "see @src/main");
        chat.input(b".rs");
        assert_eq!(chat.draft, "see @src/main.rs");
        assert!(chat.mention.is_open());
        // Editing inside a dismissed token reopens the panel too.
        chat.input(b"\x1b[D\x7f");
        assert_eq!(chat.draft, "see @src/main.s");
        assert!(chat.mention.is_open());
        // Deleting the `@` closes the panel and forgets the dismissal.
        chat.input(b"\x03");
        assert!(chat.draft.is_empty() && !chat.mention.is_open());
    }

    #[test]
    fn enter_without_matches_closes_the_panel_before_submitting() {
        let dir = workspace();
        let mut chat = attached(&dir, true);
        chat.input(b"@zzzznotfound");
        assert!(chat.mention.is_open() && chat.mention.rows.is_empty());
        chat.input(b"\r");
        assert!(!chat.mention.is_open());
        assert!(chat.messages.is_empty(), "first Enter closes the panel");
        chat.input(b"\r");
        assert_eq!(chat.messages.len(), 1);
    }

    #[test]
    fn stale_rows_are_refused_before_insert() {
        let dir = workspace();
        let mut chat = attached(&dir, true);
        chat.input(b"@main");
        let target = chat
            .mention
            .rows
            .iter()
            .position(|row| row.path == "src/main.rs")
            .expect("indexed file");
        for _ in 0..target {
            chat.input(b"\x1b[B");
        }
        std::fs::remove_file(Path::new(&chat.mention.workspace_root).join("src/main.rs")).unwrap();
        chat.input(b"\r");
        assert!(chat.mention.is_open());
        assert!(
            chat.mention.error.contains("no longer available"),
            "{}",
            chat.mention.error
        );
        assert_eq!(chat.draft, "@main");
        assert!(chat.messages.is_empty());
    }

    #[test]
    fn explicit_paths_report_errors_and_fall_back_to_the_index() {
        let dir = workspace();
        let mut chat = attached(&dir, true);
        chat.input(b"@/definitely/missing-nexi-path/");
        wait_for(&mut chat, |chat| {
            chat.mention.is_open() && !chat.mention.pending
        });
        assert!(chat.mention.rows.is_empty());
        assert!(
            chat.mention.error.contains("not available"),
            "{}",
            chat.mention.error
        );
        chat.input(b"\x03@src/widgets/");
        wait_for(&mut chat, |chat| {
            chat.mention.is_open() && !chat.mention.pending && !chat.mention.rows.is_empty()
        });
        assert_eq!(chat.mention.rows[0].path, "src/widgets");
        assert!(
            chat.mention
                .rows
                .iter()
                .any(|row| row.path == "src/widgets/button.rs")
        );
        chat.input(b"\x03@nofolder/file");
        wait_for(&mut chat, |chat| {
            chat.mention.is_open() && !chat.mention.pending
        });
        assert_eq!(chat.mention.source, Source::Index);
        assert!(chat.mention.error.is_empty());
        assert!(chat.mention.rows.is_empty());
    }

    #[test]
    fn home_queries_resolve_against_the_configured_home() {
        let dir = workspace();
        let home = tempfile::tempdir().unwrap();
        std::fs::write(home.path().join("notes.txt"), "").unwrap();
        let mut chat = attached(&dir, true);
        let home = std::fs::canonicalize(home.path()).unwrap();
        chat.mention.home = home.to_str().map(str::to_owned);
        chat.input(b"@~/not");
        wait_for(&mut chat, |chat| {
            chat.mention.is_open()
                && !chat.mention.pending
                && chat
                    .mention
                    .rows
                    .iter()
                    .any(|row| row.path == "~/notes.txt")
        });
        chat.input(b"\r");
        assert_eq!(chat.draft, "@~/notes.txt ");
        assert!(!chat.mention.is_open());
    }

    #[test]
    fn batched_and_split_reads_select_at_the_right_moment() {
        let dir = workspace();
        let mut chat = attached(&dir, true);
        chat.input(b"@main\r");
        assert_eq!(chat.draft, "@src/main.rs ");
        assert!(!chat.mention.is_open());
        assert!(chat.messages.is_empty());
        chat.input(b"\x03/name @foo");
        assert!(!chat.mention.is_open());
        chat.input(b"\x03mail foo@bar");
        assert!(!chat.mention.is_open());
    }

    #[test]
    fn picker_refreshes_stale_workspace_index_on_open_and_selects_new_top_match() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        for rel in [
            "soredemo-tsuma/B20A_00.WARNING_BASE.png",
            "tomoe/translation/batch/translated/0001.jsonl",
        ] {
            let file = root.join(rel);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, "").unwrap();
        }
        let mut chat = attached(&dir, true);
        wait_for(&mut chat, |chat| !chat.mention_busy());

        // Create `rinsen/disc/RINSEN.mdf` after initial indexing finished.
        let rinsen_file = root.join("rinsen/disc/RINSEN.mdf");
        std::fs::create_dir_all(rinsen_file.parent().unwrap()).unwrap();
        std::fs::write(rinsen_file, "").unwrap();

        chat.input(b"tolong install game @rinsen");
        assert!(chat.mention.is_open());
        assert!(chat.mention_busy(), "opening @ must schedule a refresh");
        wait_for(&mut chat, |chat| !chat.mention_busy());

        assert_eq!(
            chat.mention.rows.first().map(|row| row.path.as_str()),
            Some("rinsen")
        );
        assert_eq!(chat.mention.selected, 0);
        chat.input(b"\r");
        assert_eq!(chat.draft, "tolong install game @rinsen/");
        assert!(chat.mention.is_open());
    }

    #[test]
    fn background_refresh_preserves_manual_selection_after_navigation() {
        let dir = workspace();
        let mut chat = attached(&dir, true);
        wait_for(&mut chat, |chat| !chat.mention_busy());

        chat.input(b"@");
        wait_for(&mut chat, |chat| !chat.mention_busy());
        assert!(chat.mention.rows.len() >= 2);
        chat.input(b"\x1b[B");
        let chosen = chat.mention.rows[chat.mention.selected].path.clone();
        assert_ne!(chat.mention.selected, 0);

        std::fs::write(dir.path().join("000-new-top.txt"), "").unwrap();
        // Lose and regain focus to trigger a background refresh while open.
        chat.input(b"\x1b[O\x1b[I");
        assert!(chat.mention_busy());
        wait_for(&mut chat, |chat| !chat.mention_busy());

        assert_eq!(
            chat.mention.rows[chat.mention.selected].path, chosen,
            "manual selection must stay on the chosen row across refresh"
        );
    }

    #[test]
    fn focus_in_turn_finish_and_reset_editor_refresh_the_mention_index() {
        let dir = workspace();
        let mut chat = attached(&dir, true);
        wait_for(&mut chat, |chat| !chat.mention_busy());

        // Focus regain triggers a refresh.
        std::fs::write(dir.path().join("focus-added.txt"), "").unwrap();
        chat.input(b"\x1b[O\x1b[I");
        assert!(chat.mention_busy());
        wait_for(&mut chat, |chat| !chat.mention_busy());
        assert!(
            chat.mention
                .index
                .search("focus-added", &[])
                .iter()
                .any(|row| row.path == "focus-added.txt")
        );

        // Turn finish triggers a refresh.
        std::fs::write(dir.path().join("turn-added.txt"), "").unwrap();
        chat.finish(Err(anyhow::anyhow!("done")));
        assert!(chat.mention_busy());
        wait_for(&mut chat, |chat| !chat.mention_busy());
        assert!(
            chat.mention
                .index
                .search("turn-added", &[])
                .iter()
                .any(|row| row.path == "turn-added.txt")
        );

        // Editor reset (used by session switch) triggers a refresh.
        std::fs::write(dir.path().join("reset-added.txt"), "").unwrap();
        chat.mention.reset_editor();
        assert!(chat.mention_busy());
        wait_for(&mut chat, |chat| !chat.mention_busy());
        assert!(
            chat.mention
                .index
                .search("reset-added", &[])
                .iter()
                .any(|row| row.path == "reset-added.txt")
        );
    }

    #[test]
    fn stale_row_refusal_triggers_refresh_and_prunes_deleted_file() {
        let dir = workspace();
        let mut chat = attached(&dir, true);
        wait_for(&mut chat, |chat| !chat.mention_busy());

        chat.input(b"@main");
        wait_for(&mut chat, |chat| !chat.mention_busy());
        let target = chat
            .mention
            .rows
            .iter()
            .position(|row| row.path == "src/main.rs")
            .expect("indexed file");
        for _ in 0..target {
            chat.input(b"\x1b[B");
        }
        std::fs::remove_file(Path::new(&chat.mention.workspace_root).join("src/main.rs")).unwrap();
        chat.input(b"\r");
        assert!(chat.mention.is_open());
        assert!(chat.mention.error.contains("no longer available"));
        assert!(chat.mention_busy());
        wait_for(&mut chat, |chat| !chat.mention_busy());
        assert!(
            !chat
                .mention
                .rows
                .iter()
                .any(|row| row.path == "src/main.rs"),
            "deleted row should be pruned after refresh"
        );
    }
}
