#[path = "chat/agents.rs"]
pub mod agents;
#[path = "chat/history.rs"]
pub mod history;
#[path = "chat/mcp.rs"]
pub mod mcp;
#[path = "chat/mention.rs"]
pub mod mention;
#[path = "chat/picker.rs"]
pub mod picker;
#[path = "chat/resume.rs"]
pub mod resume;
#[path = "chat/shell.rs"]
mod shell;
#[path = "chat/slash.rs"]
mod slash;
pub(crate) use self::slash::skill_name;
#[path = "chat/workspace.rs"]
pub(crate) mod workspace;
use crate::config::Config;
use crate::storage::{Paste, SessionDir};
use crate::usage::{Estimate, Reply, RequestKind, SessionUsage, Usage};
use crate::wizard::{ComposerPanel, PanelOutcome, PanelSave};
use std::path::{Path, PathBuf};
use std::{
    collections::{BTreeMap, VecDeque},
    ops::Range,
};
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

pub fn prefix(text: &str, width: usize) -> &str {
    let mut used = 0;
    for (i, cluster) in text.grapheme_indices(true) {
        used += cluster.width();
        if used > width {
            return &text[..i];
        }
    }
    text
}

// Preserve byte offsets for Markdown spans while keeping words together in replies.
pub fn wrap_words(text: &str, width: usize, mut start: impl FnMut(usize)) {
    if text.len() <= width || width < 4 {
        return wrap(text, width, start);
    }
    let mut base = 0;
    for paragraph in text.split('\n') {
        start(base);
        let mut rest = paragraph;
        while rest.len() > width {
            let fit = prefix(rest, width);
            if fit.is_empty() || fit.len() == rest.len() {
                break;
            }
            // Keep the separator with a word that exactly fills the row.
            // Renderers omit trailing spaces at a wrap without shifting spans.
            let split = if rest[fit.len()..].starts_with(' ') && !fit.trim().is_empty() {
                fit.len() + 1
            } else {
                fit.rfind(' ')
                    .filter(|&i| !fit[..i].trim().is_empty())
                    .map_or(fit.len(), |i| i + 1)
            };
            rest = &rest[split..];
            if rest.is_empty() {
                break;
            }
            start(base + paragraph.len() - rest.len());
        }
        base += paragraph.len() + 1;
    }
}

pub fn draft_rows(text: &str, width: usize, rows: &mut Vec<usize>) {
    rows.clear();
    wrap_words(text, width, |i| rows.push(i));
    // A full row may also own the space separating it from the next word.
    // Reserve a fresh row for the cursor in either case.
    if text[*rows.last().unwrap()..].width() >= width {
        rows.push(text.len());
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SelectionEvent {
    Press { col: usize, row: usize },
    Drag { col: usize, row: usize },
    Release { col: usize, row: usize },
    Clear,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Scroll {
    Lines(isize),
    Wheel {
        col: usize,
        row: usize,
        delta: isize,
    },
    Page(isize),
    PanelPage(isize),
    Top,
    Bottom,
    Press {
        col: usize,
        row: usize,
        ctrl: bool,
    },
    Drag {
        col: usize,
        row: usize,
    },
    Release {
        col: usize,
        row: usize,
    },
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ExecKey {
    Toggle,
    Older,
    Newer,
    Output,
    Group,
    Earlier,
    PreviousGroup,
    NextGroup,
}

enum Command {
    Vertical(isize),
    Left,
    Right,
    WordLeft,
    WordRight,
    Delete,
    DeleteWord,
    Home,
    End,
    DraftStart,
    DraftEnd,
    Page(isize),
    HistoryPage(isize),
    RecallSteer,
}

fn command(sequence: &[u8]) -> Option<Command> {
    match sequence {
        b"\x1bb" => return Some(Command::WordLeft),
        b"\x1bf" => return Some(Command::WordRight),
        b"\x1b\x1b[A" | b"\x1b\x1bOA" | b"\x1bO3A" | b"\x1bO5A" => {
            return Some(Command::RecallSteer);
        }
        _ => {}
    }
    let data = sequence
        .strip_prefix(b"\x1b[")
        .or_else(|| sequence.strip_prefix(b"\x1bO"))?;
    let (&end, params) = data.split_last()?;
    if !matches!(end, b'A'..=b'D' | b'H' | b'F' | b'~' | b'u') {
        return None;
    }
    let mut fields = std::str::from_utf8(params).ok()?.split(';');
    let key = fields.next()?.split(':').next()?;
    let mut flags = fields.next().unwrap_or("1").split(':');
    let modifiers = flags.next()?.parse::<u16>().ok()?.checked_sub(1)? & !(64 | 128);
    if flags.next() == Some("3") {
        return None;
    }
    let key = match (end, key) {
        (b'~', "1" | "7") | (b'u', "57356") => b'H',
        (b'~', "4" | "8") | (b'u', "57357") => b'F',
        (b'~', "5") | (b'u', "57354") => b'5',
        (b'~', "6") | (b'u', "57355") => b'6',
        (b'~', "3") | (b'u', "57349") => b'3',
        (b'u', "57350") => b'D',
        (b'u', "57351") => b'C',
        (b'u', "57352") => b'A',
        (b'u', "57353") => b'B',
        (b'u', "98") if modifiers == 2 => b'D',
        (b'u', "102") if modifiers == 2 => b'C',
        (b'A'..=b'D' | b'H' | b'F', "" | "1") => end,
        _ => return None,
    };
    match (key, modifiers) {
        (b'H', 0) => Some(Command::Home),
        (b'F', 0) => Some(Command::End),
        (b'H', 4) => Some(Command::DraftStart),
        (b'F', 4) => Some(Command::DraftEnd),
        (b'5', 0) => Some(Command::Page(-1)),
        (b'6', 0) => Some(Command::Page(1)),
        (b'5', 4) => Some(Command::HistoryPage(-1)),
        (b'6', 4) => Some(Command::HistoryPage(1)),
        (b'3', 0) => Some(Command::Delete),
        (b'3', 2 | 4) => Some(Command::DeleteWord),
        (b'A', 2 | 4) => Some(Command::RecallSteer),
        (b'A', 0) => Some(Command::Vertical(-1)),
        (b'B', 0) => Some(Command::Vertical(1)),
        (b'C', 0) => Some(Command::Right),
        (b'D', 0) => Some(Command::Left),
        (b'C', 2 | 4) => Some(Command::WordRight),
        (b'D', 2 | 4) => Some(Command::WordLeft),
        _ => None,
    }
}

// Normalize Kitty CSI-u and xterm modifyOtherKeys to the same input
// bytes as legacy terminals. Lock state is independent of the shortcut.
fn modified_key(sequence: &[u8]) -> Option<(u8, u16)> {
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
    Some((key.parse().ok()?, modifiers))
}

fn activity_key(sequence: &[u8]) -> Option<ExecKey> {
    let key = match sequence {
        [27, key] => *key,
        _ => {
            let (key, modifiers) = modified_key(sequence)?;
            if modifiers != 2 {
                return None;
            }
            key
        }
    };
    match key {
        b'g' => Some(ExecKey::Group),
        b'i' => Some(ExecKey::Earlier),
        b'p' => Some(ExecKey::PreviousGroup),
        b'n' => Some(ExecKey::NextGroup),
        _ => None,
    }
}

fn control_byte(sequence: &[u8]) -> Option<u8> {
    let (key, modifiers) = modified_key(sequence)?;
    match (key, modifiers) {
        (9 | 27, 0) => Some(key),
        (b' ', 0 | 1) => Some(b' '),
        (13, 0) => Some(b'\r'),
        (13, 1) | (10, 0) => Some(b'\n'),
        (b'v' | b'V', 2) => Some(22),
        (8 | 127, 0) => Some(127),
        (8 | 127, 2 | 4) => Some(23), // Ctrl+W
        (b'a'..=b'z' | b'A'..=b'Z', 4) => Some(key & 0x1f),
        (b'z' | b'Z' | 26, 5) => Some(25), // Ctrl+Shift+Z maps to Ctrl+Y
        (2 | 3 | 4 | 7 | 10 | 11 | 14 | 15 | 16 | 18 | 20 | 21 | 22 | 23 | 24 | 25 | 26, 4) => {
            Some(key)
        }
        _ => None,
    }
}

struct Mouse {
    button: u8,
    end: u8,
    col: usize,
    row: usize,
}

impl Mouse {
    fn parse(sequence: &[u8]) -> Option<Self> {
        let params = sequence.strip_prefix(b"\x1b[<")?;
        let (&end, params) = params.split_last()?;
        let mut fields = std::str::from_utf8(params).ok()?.split(';');
        let button = fields.next()?.parse().ok()?;
        let col = fields.next()?.parse::<u16>().ok()? as usize;
        let row = (fields.next()?.parse::<u16>().ok()? as usize).checked_sub(1)?;
        if fields.next().is_some() || col == 0 {
            return None;
        }
        Some(Self {
            end,
            button,
            col,
            row,
        })
    }

    fn is_motion(&self) -> bool {
        // Motion without a pressed button, ignoring Shift, Alt and Ctrl.
        self.end == b'M' && self.button & !(4 | 8 | 16) == 35
    }

    fn action(&self, wheel_lines: isize) -> Option<Scroll> {
        let Self {
            end,
            button,
            col,
            row,
        } = *self;
        match (end, button) {
            (b'm', _) => Some(Scroll::Release { col, row }),
            (b'M', 0 | 16) => Some(Scroll::Press {
                col,
                row,
                ctrl: button == 16,
            }),
            (b'M', 32) => Some(Scroll::Drag { col, row }),
            (b'M', 64) => Some(Scroll::Wheel {
                col,
                row,
                delta: -wheel_lines,
            }),
            (b'M', 65) => Some(Scroll::Wheel {
                col,
                row,
                delta: wheel_lines,
            }),
            _ => None,
        }
    }
}

pub fn clean(text: &str) -> String {
    text.replace('\t', "    ")
        .chars()
        .filter(|c| *c == '\n' || !c.is_control())
        .collect()
}

fn first_line_clean(raw: &str) -> String {
    let stripped = crate::team::strip_ansi(raw);
    let mut lines = stripped.trim().lines();
    let mut label = clean(lines.next().unwrap_or_default());
    if lines.next().is_some() {
        label.push_str(" …");
    }
    label
}

fn sanitize_action_target(raw: &str) -> String {
    let stripped = crate::team::strip_ansi(raw);
    let cleaned = clean(&stripped).replace('\n', " ");
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        "team".to_owned()
    } else {
        trimmed.to_owned()
    }
}
#[derive(Default)]
pub struct Composer {
    pub width: usize,
    pub inset: usize,
    pub area: std::ops::Range<usize>,
    pub footer_area: std::ops::Range<usize>,
    pub padding: usize,
    pub top: usize,
    pub max_top: usize,
    pub manual: bool,
    preferred_column: Option<usize>,
}

/// Composer state while it shows a stored prompt: the position in the global
/// history and the live draft, attachments included, to put back afterwards.
struct Browse {
    /// Index into [`history::PromptHistory`], counted from the newest prompt.
    index: usize,
    draft: String,
    cursor: usize,
    attachments: Vec<Attachment>,
}

const PASTE_END: &[u8] = b"\x1b[201~";

// Only these ranges represent attachments. Typed text that looks like a
// label stays literal, even when several attachments have identical labels.
#[derive(Clone, serde::Serialize, serde::Deserialize)]
struct Attachment {
    range: Range<usize>,
    body: Body,
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
enum Body {
    Text(String),
    Image(PathBuf),
}

#[derive(Clone, Debug, Default)]
pub struct Prompt {
    pub text: String,
    pub images: Vec<PathBuf>,
}

impl Prompt {
    pub fn combine(prompts: impl IntoIterator<Item = Self>) -> Self {
        let mut combined = Self::default();
        for prompt in prompts {
            if !prompt.text.is_empty() {
                if !combined.text.is_empty() {
                    combined.text.push_str("\n\n");
                }
                combined.text.push_str(&prompt.text);
            }
            combined.images.extend(prompt.images);
        }
        combined
    }
}

/// A steering message waiting for the next tool or response boundary.
pub struct PendingSteer {
    pub id: u64,
    pub draft: String,
    attachments: Vec<Attachment>,
    dispatched: bool,
}

fn build_prompt(draft: &str, attachments: &[Attachment]) -> Prompt {
    let mut prompt = Prompt::default();
    let mut offset = 0;
    for attachment in attachments {
        prompt.text.push_str(&draft[offset..attachment.range.start]);
        match &attachment.body {
            Body::Text(text) => prompt.text.push_str(text),
            Body::Image(path) => prompt.images.push(path.clone()),
        }
        offset = attachment.range.end;
    }
    prompt.text.push_str(&draft[offset..]);
    prompt
}

// A reversible replacement owns only the removed text and attachments.
struct Edit {
    range: Range<usize>,
    text: String,
    attachments: Vec<Attachment>,
    cursor: usize,
}

impl Edit {
    fn bytes(&self) -> usize {
        self.text.len()
            + self
                .attachments
                .iter()
                .map(|a| match &a.body {
                    Body::Text(text) => text.len(),
                    Body::Image(path) => path.as_os_str().len(),
                })
                .sum::<usize>()
    }
}

#[derive(Default)]
struct History {
    edits: VecDeque<Edit>,
    bytes: usize,
}

impl History {
    fn push(&mut self, edit: Edit) {
        self.bytes += edit.bytes();
        self.edits.push_back(edit);
        // Always allow the latest operation to be reversed, even for a huge paste.
        while self.edits.len() > 128 || (self.bytes > 16 * 1024 * 1024 && self.edits.len() > 1) {
            self.bytes -= self.edits.pop_front().unwrap().bytes();
        }
    }

    fn pop(&mut self) -> Option<Edit> {
        let edit = self.edits.pop_back()?;
        self.bytes -= edit.bytes();
        Some(edit)
    }
}

// OSC 11 and OSC 4;3 return one to four hex digits per component, terminated by BEL or ST.
fn parse_osc_rgb(reply: &[u8], prefix: &[u8]) -> Option<[u8; 3]> {
    let rgb = std::str::from_utf8(reply.strip_prefix(prefix)?).ok()?;
    let mut components = rgb.split('/');
    let mut color = [0; 3];
    for channel in &mut color {
        let value = components.next()?;
        if !(1..=4).contains(&value.len()) || !value.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        let max = (1 << (4 * value.len())) - 1;
        *channel = (u32::from_str_radix(value, 16).ok()? * 255 / max) as u8;
    }
    components.next().is_none().then_some(color)
}

#[derive(serde::Serialize, serde::Deserialize, Clone, PartialEq, Eq)]
pub enum ActionState {
    Running,
    Succeeded,
    Failed(String),
}

#[derive(serde::Serialize, serde::Deserialize, Clone, PartialEq, Eq)]
pub struct ExecDetail {
    pub command: String,
    pub output: String,
}

const MAX_RETAINED_MCP_DETAILS: usize = 64;
const MAX_RETAINED_EDIT_DIFFS: usize = 64;

pub(crate) fn is_mcp_tool(name: &str) -> bool {
    name == "toolbox" || name.starts_with("mcp__")
}

#[derive(serde::Serialize, serde::Deserialize, Clone, PartialEq, Eq)]
pub struct Action {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub edit_ops: Option<String>,
    /// Unified diff of one edit, or the notice shown when it is too large.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diff: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exec: Option<ExecDetail>,
    #[serde(skip)]
    pub(crate) mcp: Option<crate::llm::McpDetail>,
    /// Wall-clock time of the most recent action state change.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub at_ms: Option<i64>,
    pub name: String,
    pub target: String,
    pub state: ActionState,
}

impl Action {
    pub(crate) fn started(name: String, target: String, edit_ops: Option<String>) -> Self {
        Self {
            edit_ops,
            at_ms: Some(chrono::Utc::now().timestamp_millis()),
            name: clean(&crate::team::strip_ansi(&name)).replace('\n', " "),
            target: first_line_clean(&target),
            exec: (name == "exec").then_some(ExecDetail {
                command: target,
                output: String::new(),
            }),
            mcp: None,
            diff: None,
            state: ActionState::Running,
        }
    }

    pub(crate) fn finish(&mut self, error: Option<&str>, name: Option<&str>, target: Option<&str>) {
        if let Some(name) = name {
            self.name = name.to_owned();
        }
        if let Some(target) = target {
            self.target = sanitize_action_target(target);
        }
        self.state = error.map_or(ActionState::Succeeded, |error| {
            ActionState::Failed(error.into())
        });
        self.at_ms = Some(chrono::Utc::now().timestamp_millis());
    }
}
#[derive(Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct Activity {
    pub actions: Vec<Action>,
    pub failures: usize,
}

impl Activity {
    pub fn running(&self) -> bool {
        self.actions
            .last()
            .is_some_and(|a| a.state == ActionState::Running)
    }

    pub fn has_running(&self) -> bool {
        self.actions.iter().any(|a| a.state == ActionState::Running)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ForkTarget {
    BeforePrompt {
        prompt_index: usize,
        message_index: usize,
    },
    Latest,
}

pub enum SessionAction {
    Compact,
    New,
    Resume(PathBuf),
    Fork(ForkTarget),
    Exit,
}

/// Strip userinfo, query parameters, fragments, and trailing slashes from a
/// base URL so endpoint identity never persists credentials in `chat.jsonl`.
pub fn sanitize_base_url(url: &str) -> String {
    let trimmed = url.trim();
    if let Ok(mut parsed) = reqwest::Url::parse(trimmed)
        && !parsed.cannot_be_a_base()
        && parsed.set_username("").is_ok()
        && parsed.set_password(None).is_ok()
    {
        parsed.set_query(None);
        parsed.set_fragment(None);
        return parsed.as_str().trim_end_matches('/').to_owned();
    }
    let without_fragment = trimmed.split('#').next().unwrap_or("");
    let without_query = without_fragment.split('?').next().unwrap_or("");
    if let Some((scheme, rest)) = without_query.split_once("://") {
        let authority_end = rest.find('/').unwrap_or(rest.len());
        let (authority, path) = rest.split_at(authority_end);
        let host = authority
            .rsplit_once('@')
            .map_or(authority, |(_, host)| host);
        format!("{scheme}://{host}{path}")
            .trim_end_matches('/')
            .to_owned()
    } else {
        without_query.trim_end_matches('/').to_owned()
    }
}

/// Identity of the provider, model, protocol, and sanitized endpoint that
/// cumulative cache counters belong to. Never stores API keys, headers, or URL
/// credentials.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct CacheTarget {
    pub provider_key: String,
    pub model_id: String,
    pub api: crate::llm::Api,
    pub base_url: String,
}

impl CacheTarget {
    pub fn new(
        provider_key: impl Into<String>,
        model_id: impl Into<String>,
        api: crate::llm::Api,
        base_url: &str,
    ) -> Self {
        Self {
            provider_key: provider_key.into(),
            model_id: model_id.into(),
            api,
            base_url: sanitize_base_url(base_url),
        }
    }

    pub fn sanitized(&self) -> Self {
        Self {
            provider_key: self.provider_key.clone(),
            model_id: self.model_id.clone(),
            api: self.api,
            base_url: sanitize_base_url(&self.base_url),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OverlayTarget {
    Close,
    Open,
    Backdrop,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OverlayButtonState {
    Idle,
    Hovered,
    Pressed,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImageOverlay {
    pub path: PathBuf,
    pub open_requested: bool,
    pub status: Option<(String, bool)>,
    /// Modal frame rectangle in 0-based `(left, top, width, height)` cells.
    pub frame_rect: Option<(usize, usize, usize, usize)>,
    /// Clickable button regions as `(0-based row, 1-based col range)`.
    pub close_button: Option<(usize, Range<usize>)>,
    pub open_button: Option<(usize, Range<usize>)>,
    pub hovered: Option<OverlayTarget>,
    pub pressed: Option<OverlayTarget>,
}

impl ImageOverlay {
    pub fn new(path: PathBuf) -> Self {
        Self {
            path,
            open_requested: false,
            status: None,
            frame_rect: None,
            close_button: None,
            open_button: None,
            hovered: None,
            pressed: None,
        }
    }

    pub fn target_at(&self, col: usize, row: usize) -> Option<OverlayTarget> {
        if self
            .close_button
            .as_ref()
            .is_some_and(|(r, span)| *r == row && span.contains(&col))
        {
            return Some(OverlayTarget::Close);
        }
        if self
            .open_button
            .as_ref()
            .is_some_and(|(r, span)| *r == row && span.contains(&col))
        {
            return Some(OverlayTarget::Open);
        }
        if let Some((l, t, w, h)) = self.frame_rect {
            let x = col.saturating_sub(1);
            if !(l..l + w).contains(&x) || !(t..t + h).contains(&row) {
                return Some(OverlayTarget::Backdrop);
            }
        }
        None
    }

    pub fn button_state(&self, target: OverlayTarget) -> OverlayButtonState {
        if self.pressed == Some(target) && self.hovered == Some(target) {
            OverlayButtonState::Pressed
        } else if self.pressed.is_none() && self.hovered == Some(target) {
            OverlayButtonState::Hovered
        } else {
            OverlayButtonState::Idle
        }
    }

    pub fn update_hover(&mut self, col: usize, row: usize) -> bool {
        let next = self
            .target_at(col, row)
            .filter(|t| *t != OverlayTarget::Backdrop);
        let changed = next != self.hovered;
        self.hovered = next;
        changed
    }
}

#[derive(Default)]
pub struct Chat {
    pub(crate) workspace: Option<workspace::Workspace>,
    pub root: PathBuf,
    pub cell_size: Option<(u32, u32)>,
    pub inline_images_supported: bool,
    pub image_overlay: Option<ImageOverlay>,
    journal: resume::Transcript,
    pub picker: Option<picker::Picker>,
    pub mention: mention::Mention,
    pub model_override: Option<String>,
    pub selection: Option<picker::Selection>,
    pub session_action: Option<SessionAction>,
    pub panel: Option<agents::Panel>,
    pub team: Option<crate::team::Team>,
    pub running_agents: usize,
    pub activities: BTreeMap<usize, Activity>,
    mcp_details: VecDeque<(usize, usize)>,
    pub(crate) edit_diffs: VecDeque<(usize, usize)>,
    pub pending_calls: Vec<crate::llm::StreamingCall>,
    pub pending_epoch: u64,
    pub messages: Vec<(char, String)>,
    message_attachments: BTreeMap<usize, Vec<Attachment>>,
    pub copy_latest: bool,
    pub pointer: Option<(usize, usize)>,
    pub exec_key: Option<ExecKey>,
    pub link_click: Option<(usize, usize)>,
    pub scroll: Vec<Scroll>,
    pub selection_events: Vec<SelectionEvent>,
    pub status: Option<String>,
    pub effort: Option<String>,
    pub context_window: Option<u64>,
    /// An automatic compaction is in progress.
    pub compacting: bool,
    // Failed turns restore the original window, but keep billed tokens.
    context_before_turn: Option<(Option<u64>, bool)>,
    checkpoint_notices: Vec<usize>,
    /// Already counted and rendered before optional maintenance started.
    completed_answer: Option<(Usage, Estimate)>,
    pub workdir: String,
    pub usage: Usage,
    pub estimate: Estimate,
    pub totals: SessionUsage,
    in_flight: SessionUsage,
    cache_target: Option<CacheTarget>,
    pub waiting: bool,
    pub stop_requested: bool,
    stopping: bool,
    unfocused: bool,
    pub steers: Vec<PendingSteer>,
    next_steer_id: u64,
    pub cancel_steer_requested: usize,
    pub retry: Option<String>,
    pub transcript_epoch: usize,
    pub streaming: Option<usize>,
    pub submission: Option<Prompt>,
    pub directory: Option<SessionDir>,
    manual_title: Option<String>,
    pub forked: bool,
    pub draft: String,
    pub cursor: usize,
    pub composer: Composer,
    /// Prompts submitted in any session, newest first. The composer browses
    /// it with the arrow keys.
    pub history: history::PromptHistory,
    /// Position in [`Chat::history`] while the composer shows a stored prompt,
    /// plus the draft to restore when the browse leaves the history.
    browse: Option<Browse>,
    pub commands: slash::Registry,
    pub(crate) command_registry: crate::commands::Registry,
    menu: slash::Menu,
    /// Neutral background skill notices waiting for a safe transcript point.
    skill_chat_notices: VecDeque<String>,
    /// Model-facing skill catalog updates drained by `main` every tick.
    skill_model_notices: VecDeque<String>,
    /// Live configuration; replaced when the wizard saves a new one.
    pub config: Config,
    /// Configuration the wizard saved and the host has not picked up yet.
    /// `main` drains it with [`Chat::take_config_change`] and hands it to the
    /// live session, which is what makes a save apply without a restart.
    saved_config: Option<Config>,
    /// Per-session override for persistent project memory (`None` follows global config).
    pub memory_override: Option<bool>,
    /// Set when either the global or per-session memory setting changed.
    memory_change: bool,
    /// Where `config` is loaded from and saved to.
    pub config_path: PathBuf,
    /// MCP backend installed by the host. `None` in unit tests and when the
    /// runtime has no manager; the wizard then reports that management is
    /// unavailable instead of faking one.
    pub mcp: Option<mcp::McpHandle>,
    /// Last observed backend revision, for redraw detection.
    mcp_revision: u64,
    /// Committed MCP management change `main` must apply to the runtime.
    mcp_change: Option<mcp::McpChange>,
    /// Active section (such as `/provider` or `/config`) while it owns the composer block.
    pub composer_panel: Option<ComposerPanel>,
    /// Panel parked while its `/models`-style selector owns the screen.
    parked_panel: Option<ComposerPanel>,
    /// Draft line that opened a draft-restoring panel, restored when it closes.
    pub stash: Option<String>,
    pub backspace_is_bs: bool,
    pending: Vec<u8>,
    pub background: Option<[u8; 3]>,
    pub accent: Option<[u8; 3]>,
    paste: Option<Vec<u8>>,
    attachments: Vec<Attachment>,
    undo: History,
    redo: History,
    typing: bool,
    shell: shell::Runner,
    shell_dirty: Option<usize>,
    shell_save_needed: bool,
}

impl Chat {
    fn push_user(&mut self, text: String, attachments: Vec<Attachment>) {
        let id = self.messages.len();
        self.messages.push(('›', text));
        if !attachments.is_empty() {
            self.message_attachments.insert(id, attachments);
        }
    }

    fn replace(&mut self, range: Range<usize>, text: &str, restored: Vec<Attachment>) -> Edit {
        let end = range.start + text.len();
        let first = self
            .attachments
            .partition_point(|a| a.range.end <= range.start);
        let last = self
            .attachments
            .partition_point(|a| a.range.start < range.end);
        for a in &mut self.attachments[last..] {
            a.range.start = a.range.start - range.len() + text.len();
            a.range.end = a.range.end - range.len() + text.len();
        }
        let removed = self.attachments.splice(first..last, restored).collect();
        let inverse = Edit {
            range: range.start..end,
            text: self.draft[range.clone()].to_owned(),
            attachments: removed,
            cursor: self.cursor,
        };
        self.menu = slash::Menu::default();
        // Editing a recalled prompt turns it into the live draft: the stashed
        // draft is gone and the arrows no longer browse the history.
        self.browse = None;
        self.draft.replace_range(range, text);
        self.cursor = end;
        inverse
    }

    fn edit(&mut self, range: Range<usize>, text: &str) {
        self.typing = false;
        if range.is_empty() && text.is_empty() {
            return;
        }
        let inverse = self.replace(range, text, Vec::new());
        self.undo.push(inverse);
        self.redo = History::default();
    }

    fn type_char(&mut self, ch: char) {
        let mut buf = [0; 4];
        let text = ch.encode_utf8(&mut buf);
        if self.typing
            && let Some(previous) = self.undo.edits.back_mut()
            && previous.range.end == self.cursor
            && (ch.is_whitespace() || !self.draft[..self.cursor].ends_with(char::is_whitespace))
        {
            previous.range.end += text.len();
            self.replace(self.cursor..self.cursor, text, Vec::new());
        } else {
            self.edit(self.cursor..self.cursor, text);
        }
        self.typing = true;
    }

    fn restore(&mut self, undoing: bool) {
        self.typing = false;
        let entry = if undoing {
            self.undo.pop()
        } else {
            self.redo.pop()
        };
        if let Some(edit) = entry {
            let mut inverse = self.replace(edit.range, &edit.text, edit.attachments);
            // Preserve the pre-edit cursor across repeated undo/redo cycles.
            inverse.cursor = edit.cursor;
            if undoing {
                self.cursor = edit.cursor;
                self.redo.push(inverse);
            } else {
                self.undo.push(inverse);
            }
        }
        self.sync_mention();
    }

    pub fn idle_input(&self) -> bool {
        self.paste.is_none() && self.pending.is_empty()
    }

    // A complete motion report can skip the main loop's expensive redraw when
    // the pointer stays on the same target. Split reports use the normal parser.
    pub fn motion(&mut self, bytes: &[u8]) -> Option<bool> {
        let mouse = Mouse::parse(bytes).filter(Mouse::is_motion)?;
        self.pointer = Some((mouse.col, mouse.row));
        if let Some(overlay) = &mut self.image_overlay {
            return Some(overlay.update_hover(mouse.col, mouse.row));
        }
        Some(
            self.workspace
                .as_mut()
                .is_some_and(|pane| pane.hover(mouse.col, mouse.row)),
        )
    }

    pub fn open_image_overlay(&mut self, path: PathBuf) {
        self.selection_events.push(SelectionEvent::Clear);
        self.image_overlay = Some(ImageOverlay::new(path));
    }

    pub fn close_image_overlay(&mut self) {
        self.image_overlay = None;
    }

    pub fn take_open_external_image(&mut self) -> Option<PathBuf> {
        let overlay = self.image_overlay.as_mut()?;
        if std::mem::take(&mut overlay.open_requested) {
            Some(overlay.path.clone())
        } else {
            None
        }
    }

    pub fn set_image_overlay_status(&mut self, message: String, ok: bool) {
        if let Some(overlay) = &mut self.image_overlay {
            overlay.status = Some((message, ok));
        }
    }

    pub fn insert_paste(&mut self, bytes: Vec<u8>) {
        self.selection_events.push(SelectionEvent::Clear);
        self.composer.manual = false;
        self.composer.preferred_column = None;
        let mut text = String::from_utf8(bytes)
            .unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned());
        if text.contains('\r') {
            text = text.replace("\r\n", "\n").replace('\r', "\n");
        }
        text.retain(|c| matches!(c, '\n' | '\t') || !c.is_control());
        if let Some(p) = &mut self.picker {
            p.insert(&clean(&text));
            return;
        }
        if let Some(panel) = &mut self.panel {
            panel.insert(&clean(&text));
            return;
        }
        if self.workspace_focused() {
            return;
        }
        let lines = text.lines().count();
        let start = self.cursor;
        let limit = self.config.paste_collapse_lines as usize;
        if (limit > 0 && lines > limit) || text.chars().count() > 4000 {
            let unit = if lines == 1 { "line" } else { "lines" };
            self.attach(&format!("[#{lines} {unit}]"), Body::Text(text));
        } else {
            self.edit(start..start, &text.replace('\t', "    "));
        }
        self.sync_mention();
    }

    pub fn images(&self, message: Option<usize>) -> impl Iterator<Item = (&Range<usize>, &Path)> {
        let attachments = match message {
            Some(id) => self
                .message_attachments
                .get(&id)
                .map(Vec::as_slice)
                .unwrap_or_default(),
            None => &self.attachments,
        };
        attachments.iter().filter_map(|a| match &a.body {
            Body::Image(path) => Some((&a.range, path.as_path())),
            Body::Text(_) => None,
        })
    }

    fn attach(&mut self, label: &str, body: Body) {
        let start = self.cursor;
        self.edit(start..start, label);
        let index = self.attachments.partition_point(|a| a.range.start < start);
        self.attachments.insert(
            index,
            Attachment {
                range: start..self.cursor,
                body,
            },
        );
    }

    pub(crate) fn attach_image(&mut self, number: usize, path: PathBuf) {
        self.attach(&format!("[#image {number}]"), Body::Image(path));
    }

    fn paste_clipboard(&mut self) {
        let Some(directory) = &mut self.directory else {
            return;
        };
        match directory.paste() {
            Ok(Paste::Text(text)) => self.insert_paste(text.into_bytes()),
            Ok(Paste::Image { number, path }) => {
                self.attach_image(number, path);
            }
            Err(error) => {
                self.messages.push(('!', clean(&error.to_string())));
                self.scroll.push(Scroll::Bottom);
            }
        }
    }

    pub fn copy_text(&self, id: usize) -> String {
        let source = &self.messages[id].1;
        let mut text = String::with_capacity(source.len());
        let mut offset = 0;
        for attachment in self.message_attachments.get(&id).into_iter().flatten() {
            if let Body::Text(body) = &attachment.body {
                text.push_str(&source[offset..attachment.range.start]);
                text.push_str(body);
                offset = attachment.range.end;
            }
        }
        text.push_str(&source[offset..]);
        text
    }

    pub fn copy_draft_range(&self, range: Range<usize>) -> String {
        let clamp = |mut pos: usize| {
            pos = pos.min(self.draft.len());
            while pos > 0 && !self.draft.is_char_boundary(pos) {
                pos -= 1;
            }
            pos
        };
        let start = clamp(range.start);
        let end = clamp(range.end);
        if start >= end {
            return String::new();
        }
        let mut text = String::with_capacity(end - start);
        let mut offset = start;
        for attachment in &self.attachments {
            if let Body::Text(body) = &attachment.body
                && attachment.range.start >= start
                && attachment.range.end <= end
            {
                text.push_str(&self.draft[offset..attachment.range.start]);
                text.push_str(body);
                offset = attachment.range.end;
            }
        }
        text.push_str(&self.draft[offset..end]);
        text
    }

    fn prompt(&self) -> Prompt {
        build_prompt(&self.draft, &self.attachments)
    }

    // Mouse and vertical navigation can land in the middle of a label.
    fn snap(&self, pos: usize, right: bool) -> usize {
        for a in &self.attachments {
            if a.range.start < pos && pos < a.range.end {
                return if right { a.range.end } else { a.range.start };
            }
        }
        pos
    }

    /// Whether the composer shows a prompt from the global history instead of
    /// the live draft.
    pub fn browsing(&self) -> bool {
        self.browse.is_some()
    }

    /// Position of the prompt on screen inside the global history, counted
    /// from one, with the number of prompts kept. `None` while the composer
    /// shows the live draft.
    pub fn history_position(&self) -> Option<(usize, usize)> {
        Some((self.browse.as_ref()?.index + 1, self.history.len()))
    }

    /// Arrow keys move the cursor inside the draft. On the first visual row ↑
    /// and on the last one ↓ browse the global prompt history instead, so a
    /// multiline draft keeps cursor movement until the cursor reaches an edge.
    fn arrow(&mut self, step: isize) {
        let width = if self.composer.width == 0 {
            usize::MAX
        } else {
            self.composer.width
        };
        let mut rows = Vec::new();
        draft_rows(&self.draft, width, &mut rows);
        let current = rows.partition_point(|&i| i <= self.cursor) - 1;
        let edge = if step < 0 {
            current == 0
        } else {
            current + 1 == rows.len()
        };
        if edge && self.history_step(step) {
            return;
        }
        self.vertical(step);
    }

    /// Move through the global prompt history. `false` leaves the key its
    /// other meaning: scrolling the chat, or nothing on a multiline draft.
    fn history_step(&mut self, step: isize) -> bool {
        if self.history.is_empty() {
            return false;
        }
        let index = match &self.browse {
            // Down from the newest prompt returns to the draft being typed.
            Some(browse) if step > 0 && browse.index == 0 => {
                self.restore_browse();
                return true;
            }
            // Up is a negative step and walks towards older prompts.
            Some(browse) => match browse.index.checked_add_signed(-step) {
                Some(index) => index,
                None => return false,
            },
            None if step > 0 => return false,
            None => 0,
        };
        let Some(text) = self.history.entry(index).map(str::to_owned) else {
            return false;
        };
        // The draft the user was typing waits in the browse state.
        let mut browse = self.browse.take().unwrap_or_else(|| Browse {
            index,
            draft: std::mem::take(&mut self.draft),
            cursor: self.cursor,
            attachments: std::mem::take(&mut self.attachments),
        });
        browse.index = index;
        // A recalled prompt is an ordinary edit, so Ctrl+Z still undoes it.
        let inverse = self.replace(0..self.draft.len(), &text, Vec::new());
        self.undo.push(inverse);
        self.redo = History::default();
        self.typing = false;
        self.composer.manual = false;
        self.composer.preferred_column = None;
        self.browse = Some(browse);
        true
    }

    /// Put the draft that was in the composer before the browse back.
    fn restore_browse(&mut self) {
        let Some(browse) = self.browse.take() else {
            return;
        };
        self.draft = browse.draft;
        self.cursor = browse.cursor;
        self.attachments = browse.attachments;
        self.menu = slash::Menu::default();
        self.composer.manual = false;
        self.composer.preferred_column = None;
        self.sync_mention();
    }

    fn vertical(&mut self, step: isize) {
        self.composer.manual = false;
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
        self.cursor = self.snap(self.cursor, false);
    }

    fn click(&mut self, col: usize, row: usize) {
        let mut rows = Vec::new();
        draft_rows(&self.draft, self.composer.width, &mut rows);
        let row = row.clamp(self.composer.area.start, self.composer.area.end - 1);
        let target = (self.composer.top + row - self.composer.area.start).min(rows.len() - 1);
        self.move_to_cell(&rows, target, col.saturating_sub(4 + self.composer.inset));
        self.composer.manual = false;
        self.composer.preferred_column = None;
    }

    pub fn last_activity(&self) -> Option<(usize, &Activity)> {
        let id = self.messages.len().checked_sub(1)?;
        self.activities.get(&id).map(|group| (id, group))
    }

    pub fn has_running_tool(&self) -> bool {
        self.activities.values().rev().any(Activity::has_running)
    }

    /// Assistant text is actively streaming into the transcript. Retries,
    /// compactions, pending tool calls, and running activity all take over the
    /// status row, so the streaming indicator only owns the row on its own.
    pub fn is_streaming_text(&self) -> bool {
        self.waiting
            && self.streaming.is_some()
            && self.retry.is_none()
            && !self.compacting
            && self.pending_calls.is_empty()
            && !self.has_running_tool()
    }

    pub fn is_waiting_row(&self) -> bool {
        self.waiting
            && self.streaming.is_none()
            && self.pending_calls.is_empty()
            && !self.last_activity().is_some_and(|(_, g)| g.running())
    }

    pub fn is_thinking(&self) -> bool {
        self.is_waiting_row() && self.retry.is_none()
    }

    pub fn has_animated_indicator(&self) -> bool {
        self.has_running_tool()
            || self.is_thinking()
            || self.is_streaming_text()
            || self.compacting
            || !self.pending_calls.is_empty()
            || self.has_running_shell()
    }

    fn clear_pending_calls(&mut self) {
        if !self.pending_calls.is_empty() {
            self.pending_calls.clear();
            self.pending_epoch = self.pending_epoch.wrapping_add(1);
        }
    }

    pub fn displayed_totals(&self) -> SessionUsage {
        self.totals.plus(self.in_flight)
    }

    pub fn update_usage(&mut self, usage: Usage, estimate: Estimate) {
        self.usage = usage;
        self.estimate = estimate;
        self.in_flight = SessionUsage::from_request(usage, estimate);
        if self.compacting {
            self.in_flight.last_input = None;
        }
    }

    pub fn commit_usage(&mut self, usage: Usage, estimate: Estimate) {
        self.commit_request_usage(RequestKind::Conversation, usage, estimate);
    }

    pub fn commit_request_usage(&mut self, kind: RequestKind, usage: Usage, estimate: Estimate) {
        self.usage = usage;
        self.estimate = estimate;
        self.in_flight = SessionUsage::default();
        let mut request = SessionUsage::from_request(usage, estimate);
        if kind == RequestKind::Compaction {
            // Only a successful checkpoint replaces the active context.
            request.last_input = None;
        }
        self.remember_context();
        self.totals.add(request);
    }

    fn remember_context(&mut self) {
        self.context_before_turn
            .get_or_insert((self.totals.last_input, self.totals.last_input_estimated));
    }

    pub fn reset_cache(&mut self) {
        self.totals.reset_cache();
        self.in_flight.reset_cache();
    }

    /// Update the active cache target. Resets cache counters and returns `true`
    /// only when switching from one resolved target to a different one; `None`
    /// (local mode) preserves the last known target so reconnecting elsewhere
    /// still resets.
    pub fn sync_cache_target(&mut self, target: Option<CacheTarget>) -> bool {
        let Some(next) = target.map(|target| target.sanitized()) else {
            return false;
        };
        let changed = self.cache_target.as_ref().is_some_and(|old| *old != next);
        if changed {
            self.totals.last_input = None;
            self.totals.last_input_estimated = false;
            self.in_flight.last_input = None;
            self.reset_cache();
        }
        self.cache_target = Some(next);
        changed
    }

    pub(crate) fn cache_target(&self) -> Option<&CacheTarget> {
        self.cache_target.as_ref()
    }

    fn commit_answer(
        &mut self,
        partial: Option<usize>,
        text: &str,
        usage: Usage,
        estimate: Estimate,
    ) {
        self.commit_usage(usage, estimate);
        if let Some(id) = partial {
            self.journal.changed(id);
            self.messages[id].1 = clean(text);
        } else {
            self.messages.push(('●', clean(text)));
        }
    }

    pub fn progress(&mut self, event: crate::llm::Progress) {
        use crate::llm::Progress;
        self.retry = None;
        if let Some(id) = self.streaming {
            self.journal.changed(id);
        }
        match event {
            Progress::AnswerReady {
                text,
                usage,
                estimate,
            } => {
                let partial = self.streaming.take();
                self.commit_answer(partial, &text, usage, estimate);
                self.completed_answer = Some((usage, estimate));
            }
            Progress::Compacting => {
                self.compacting = true;
                self.estimate.elapsed = std::time::Duration::ZERO;
            }
            Progress::CompactionRolledBack => {
                self.transcript_epoch += 1;
                if let Some((input, estimated)) = self.context_before_turn.take() {
                    self.totals.last_input = input;
                    self.totals.last_input_estimated = estimated;
                }
                for id in self.checkpoint_notices.drain(..) {
                    self.journal.changed(id);
                    self.messages[id] = ('·', "Context compaction rolled back".into());
                }
            }
            Progress::Compacted {
                before,
                after,
                post_turn,
                manual,
            } => {
                if !post_turn && !manual {
                    self.remember_context();
                    self.checkpoint_notices.push(self.messages.len());
                }
                self.compacting = false;
                self.totals.last_input = Some(after);
                self.totals.last_input_estimated = true;
                let label = if manual {
                    format!(
                        "Context compacted · {} → ~{} tokens",
                        crate::config::format_context(before),
                        crate::config::format_context(after)
                    )
                } else {
                    format!(
                        "Context compacted automatically · {} → ~{} tokens",
                        crate::config::format_context(before),
                        crate::config::format_context(after)
                    )
                };
                self.messages.push(('·', label));
                if manual {
                    self.scroll.push(Scroll::Bottom);
                }
            }
            Progress::CompactionFailed(error) => {
                self.in_flight = SessionUsage::default();
                self.compacting = false;
                self.messages.push((
                    '!',
                    clean(&format!("Automatic context compaction failed: {error}")),
                ));
                self.scroll.push(Scroll::Bottom);
            }
            Progress::Calling(calls) => {
                // Trim trailing blank lines emitted before tool_calls (e.g.
                // "I'll inspect...\n\n") so the streaming text keeps the same
                // single-row gap as Commentary, and drop a whitespace-only tail.
                if let Some(id) = self.streaming
                    && !calls.is_empty()
                {
                    let trimmed = self.messages[id].1.trim_end().len();
                    if trimmed == 0 && id + 1 == self.messages.len() {
                        self.messages.pop();
                        self.streaming = None;
                    } else {
                        self.messages[id].1.truncate(trimmed);
                    }
                }
                let sanitized: Vec<_> = calls
                    .into_iter()
                    .map(|mut call| {
                        call.name = clean(&crate::team::strip_ansi(&call.name)).replace('\n', " ");
                        call.target = first_line_clean(&call.target);
                        call
                    })
                    .collect();
                if self.pending_calls != sanitized {
                    self.pending_calls = sanitized;
                    self.pending_epoch = self.pending_epoch.wrapping_add(1);
                }
            }
            Progress::Retrying(message) => {
                self.clear_pending_calls();
                self.finish_action(Some("Interrupted"), None, None);
                // Only the live tail can be discarded: attachments and activities
                // refer to earlier messages by index.
                if let Some(id) = self.streaming.take()
                    && id + 1 == self.messages.len()
                {
                    self.messages.pop();
                }
                self.in_flight = SessionUsage::default();
                self.transcript_epoch += 1;
                self.retry = Some(clean(&message).replace('\n', " "));
            }
            Progress::Commentary(text) => {
                // Keep pending_calls across Commentary so Thinking… does not flash before Started.
                // The completed round is authoritative even for buffered responses.
                let text = clean(text.trim());
                if let Some(id) = self.streaming.take() {
                    self.messages[id].1 = text;
                } else {
                    self.messages.push(('●', text));
                }
            }
            Progress::Steered { reply, ids } => {
                self.clear_pending_calls();
                if let Some(text) = reply {
                    let text = clean(&text);
                    if let Some(id) = self.streaming.take() {
                        self.messages[id].1 = text;
                    } else {
                        self.messages.push(('●', text));
                    }
                } else {
                    self.streaming = None;
                }
                for id in ids {
                    let Some(pos) = self.steers.iter().position(|steer| steer.id == id) else {
                        continue;
                    };
                    let steer = self.steers.remove(pos);
                    self.push_user(steer.draft, steer.attachments);
                }
            }
            Progress::Started {
                name,
                target,
                edit_ops,
            } => {
                if !self.pending_calls.is_empty() {
                    self.pending_calls.remove(0);
                    self.pending_epoch = self.pending_epoch.wrapping_add(1);
                }
                let group = self.activity_in_progress();
                group.actions.push(Action::started(name, target, edit_ops));
            }
            Progress::ExecOutput(output) => {
                if let Some(&id) = self.activities.keys().next_back() {
                    self.journal.changed(id);
                }
                if let Some(exec) = self
                    .activities
                    .values_mut()
                    .next_back()
                    .and_then(|group| group.actions.last_mut())
                    .and_then(|action| action.exec.as_mut())
                {
                    exec.output = output;
                }
            }
            Progress::EditDiff(diff) => {
                let target = self
                    .activities
                    .iter_mut()
                    .next_back()
                    .and_then(|(&id, group)| {
                        let index = group.actions.len().checked_sub(1)?;
                        let action = &group.actions[index];
                        (matches!(action.name.as_str(), "edit" | "edit_memory")
                            && matches!(action.state, ActionState::Running))
                        .then_some((id, index))
                    });
                if let Some((id, index)) = target {
                    self.journal.changed(id);
                    self.attach_edit_diff(id, index, diff);
                }
            }
            Progress::McpDetail(detail) => {
                if let Some((&id, group)) = self.activities.iter_mut().next_back()
                    && let Some(index) = group.actions.len().checked_sub(1)
                    && is_mcp_tool(&group.actions[index].name)
                {
                    let had = group.actions[index].mcp.replace(detail).is_some();
                    if !had {
                        self.mcp_details.push_back((id, index));
                        while self.mcp_details.len() > MAX_RETAINED_MCP_DETAILS {
                            if let Some((old_id, old_index)) = self.mcp_details.pop_front()
                                && let Some(old_action) = self
                                    .activities
                                    .get_mut(&old_id)
                                    .and_then(|g| g.actions.get_mut(old_index))
                            {
                                old_action.mcp = None;
                            }
                        }
                    }
                }
            }
            Progress::Finished {
                error,
                name,
                target,
            } => {
                self.finish_action(error.as_deref(), name, target.as_deref());
            }
            Progress::Received(summary) => {
                self.clear_pending_calls();
                self.push_activity_action("receive_mail", &summary);
            }
            Progress::Completed(summary) => {
                self.clear_pending_calls();
                self.push_activity_action("complete_agent", &summary);
            }
        }
    }

    fn push_activity_action(&mut self, name: &str, target: &str) {
        let group = self.activity_in_progress();
        group.actions.push(Action {
            edit_ops: None,
            exec: None,
            mcp: None,
            diff: None,
            at_ms: Some(chrono::Utc::now().timestamp_millis()),
            name: name.to_owned(),
            target: sanitize_action_target(target),
            state: ActionState::Succeeded,
        });
    }

    fn activity_in_progress(&mut self) -> &mut Activity {
        if let Some(id) = self.streaming.take()
            && id + 1 == self.messages.len()
            && self.messages[id].1.trim().is_empty()
        {
            self.messages.pop();
        }
        if self.last_activity().is_none() {
            self.messages.push(('◆', String::new()));
        }
        let id = self.messages.len() - 1;
        self.journal.changed(id);
        self.activities.entry(id).or_default()
    }

    fn finish_action(&mut self, error: Option<&str>, name: Option<&str>, target: Option<&str>) {
        if let Some((&id, group)) = self.activities.iter_mut().next_back()
            && let Some(action) = group.actions.last_mut()
            && action.state == ActionState::Running
        {
            self.journal.changed(id);
            action.finish(error, name, target);
            group.failures += usize::from(error.is_some());
        }
    }

    /// Stores one edit diff and keeps the in-memory index in attach order.
    fn attach_edit_diff(&mut self, id: usize, index: usize, diff: String) {
        let Some(action) = self
            .activities
            .get_mut(&id)
            .and_then(|group| group.actions.get_mut(index))
        else {
            return;
        };
        if action.diff.replace(diff).is_none() {
            self.edit_diffs.push_back((id, index));
            self.trim_edit_diffs();
        }
    }

    /// Reloads the diff index from a restored transcript.
    fn restore_edit_diffs(&mut self) {
        self.edit_diffs.clear();
        for (&id, group) in &self.activities {
            for (index, action) in group.actions.iter().enumerate() {
                if action.diff.is_some() {
                    self.edit_diffs.push_back((id, index));
                }
            }
        }
        self.trim_edit_diffs();
    }

    /// Keeps the newest diffs in memory. Rows before the last one are never
    /// rewritten, so their diffs stay in the journal and survive a reload.
    fn trim_edit_diffs(&mut self) {
        let last = self.messages.len().saturating_sub(1);
        while self.edit_diffs.len() > MAX_RETAINED_EDIT_DIFFS {
            let Some(&(id, index)) = self.edit_diffs.front() else {
                break;
            };
            if id >= last {
                break;
            }
            self.edit_diffs.pop_front();
            if let Some(action) = self
                .activities
                .get_mut(&id)
                .and_then(|group| group.actions.get_mut(index))
            {
                action.diff = None;
            }
        }
    }

    pub fn append_delta(&mut self, text: &str) {
        self.retry = None;
        let id = *self.streaming.get_or_insert_with(|| {
            self.messages.push(('●', String::new()));
            self.messages.len() - 1
        });
        self.journal.changed(id);
        self.messages[id].1.push_str(&clean(text));
    }

    fn detach_turn(&mut self) -> Option<usize> {
        self.clear_pending_calls();
        // Cancellation can skip a tool's Finished event.
        self.finish_action(Some("Interrupted"), None, None);
        self.retry = None;
        self.compacting = false;
        self.streaming.take()
    }

    pub(crate) fn should_notify(&self) -> bool {
        use crate::config::Notifications;
        self.waiting
            && !self.stopping
            && match self.config.notifications {
                Notifications::Off => false,
                Notifications::Unfocused => self.unfocused,
                Notifications::Always => true,
            }
    }

    pub fn start_compaction(&mut self) {
        self.compacting = true;
        self.stopping = false;
        self.in_flight = SessionUsage::default();
        self.estimate.elapsed = std::time::Duration::ZERO;
        self.scroll.push(Scroll::Bottom);
    }

    pub fn cancel_compaction(&mut self) {
        self.compacting = false;
        self.in_flight = SessionUsage::default();
    }

    pub fn finish_compaction(&mut self, manual: bool, result: anyhow::Result<bool>) {
        self.compacting = false;
        self.stopping = false;
        self.in_flight = SessionUsage::default();
        self.context_before_turn = None;
        self.checkpoint_notices.clear();
        let stopped = matches!(&result, Err(e) if e.to_string() == "Stopped by user");
        match result {
            Ok(true) => {}
            Ok(false) => {
                if manual {
                    self.messages.push(('·', "Nothing to compact.".into()));
                    self.scroll.push(Scroll::Bottom);
                }
            }
            Err(error) => {
                if error.to_string() == "Stopped by user" {
                    self.messages.push(('!', "Stopped by user".into()));
                } else if manual {
                    self.messages
                        .push(('!', clean(&format!("Could not compact context: {error}"))));
                    self.scroll.push(Scroll::Bottom);
                } else {
                    self.messages.push((
                        '!',
                        clean(&format!("Automatic context compaction failed: {error}")),
                    ));
                    self.scroll.push(Scroll::Bottom);
                }
            }
        }
        if stopped {
            while let Some(steer) = self.steers.pop() {
                self.prepend_steer(steer);
            }
        } else if !self.steers.is_empty() && self.status.is_some() {
            // Messages sent during compaction wait for it, then go out together.
            self.promote_steers();
            self.waiting = true;
        }
    }

    pub(super) fn reload_config_from_disk(&mut self) {
        if !self.config_path.as_os_str().is_empty()
            && let Ok(Some(disk)) = Config::load(&self.config_path)
        {
            self.config = disk;
        }
    }

    /// Combines queued steers into one submission for the host to send.
    fn promote_steers(&mut self) {
        let mut pending = std::mem::take(&mut self.steers);
        // A combined prompt exposes only its first slash token to
        // the backend. Keep any later skill invocation, and every
        // steer after it, queued for the next delivery so the
        // skill stays at the start of its own prompt.
        let split = pending
            .iter()
            .enumerate()
            .skip(1)
            .find(|(_, steer)| self.is_skill_invocation(&steer.draft))
            .map_or(pending.len(), |(index, _)| index);
        let mut delayed = pending.split_off(split);
        for steer in &mut delayed {
            steer.dispatched = false;
        }
        self.steers = delayed;
        let mut prompts = Vec::with_capacity(pending.len());
        for steer in pending {
            prompts.push(build_prompt(&steer.draft, &steer.attachments));
            self.push_user(steer.draft, steer.attachments);
        }
        self.scroll.push(Scroll::Bottom);
        self.submission = Some(Prompt::combine(prompts));
    }

    pub fn finish(&mut self, result: anyhow::Result<Reply>) {
        self.waiting = false;
        self.stopping = false;
        self.cancel_steer_requested = 0;
        let partial = self.detach_turn();
        self.mention.refresh_workspace();
        let completed = self.completed_answer.take();
        if let Some((usage, estimate)) = completed {
            self.in_flight = SessionUsage::default();
            self.usage = usage;
            self.estimate = estimate;
        }
        match result {
            Ok(reply) => {
                if completed.is_none() {
                    self.commit_answer(partial, &reply.text, reply.usage, reply.estimate);
                }
                self.effort = self
                    .active_effort_override()
                    .map(|level| level.as_str().to_owned())
                    .or(reply.effort);
                if !self.steers.is_empty() && self.status.is_some() {
                    self.promote_steers();
                    self.waiting = true;
                }
            }
            Err(error) => {
                self.in_flight = SessionUsage::default();
                self.messages.push(('!', clean(&error.to_string())));
                // Return any undelivered steering messages to the composer in order.
                while let Some(steer) = self.steers.pop() {
                    self.prepend_steer(steer);
                }
            }
        }
        self.context_before_turn = None;
        self.checkpoint_notices.clear();
    }
    fn left(&self) -> usize {
        let pos = self.draft[..self.cursor]
            .grapheme_indices(true)
            .next_back()
            .map_or(0, |(i, _)| i);
        self.snap(pos, false)
    }

    fn right(&self) -> usize {
        let pos = self.cursor
            + self.draft[self.cursor..]
                .graphemes(true)
                .next()
                .map_or(0, str::len);
        self.snap(pos, true)
    }

    fn word_left(&self) -> usize {
        let pos = self.draft[..self.cursor]
            .unicode_word_indices()
            .next_back()
            .map_or(0, |(start, _)| start);
        self.snap(pos, false)
    }

    fn word_right(&self) -> usize {
        let pos = self.draft[self.cursor..]
            .unicode_word_indices()
            .next()
            .map_or(self.draft.len(), |(start, word)| {
                self.cursor + start + word.len()
            });
        self.snap(pos, true)
    }

    fn line_start(&self) -> usize {
        self.draft[..self.cursor].rfind('\n').map_or(0, |i| i + 1)
    }

    fn line_end(&self) -> usize {
        self.draft[self.cursor..]
            .find('\n')
            .map_or(self.draft.len(), |i| self.cursor + i)
    }

    fn run_command(&mut self, command: Command) {
        match command {
            Command::RecallSteer => {
                self.recall_steer();
                return;
            }
            Command::HistoryPage(step) => return self.scroll.push(Scroll::Page(step)),
            Command::Page(step) if self.composer.max_top == 0 => {
                return self.scroll.push(Scroll::PanelPage(step));
            }
            Command::DraftStart if self.draft.is_empty() => return self.scroll.push(Scroll::Top),
            Command::DraftEnd if self.draft.is_empty() => return self.scroll.push(Scroll::Bottom),
            Command::Left => self.cursor = self.left(),
            Command::Right => self.cursor = self.right(),
            Command::WordLeft => self.cursor = self.word_left(),
            Command::WordRight => self.cursor = self.word_right(),
            Command::Home => self.cursor = self.line_start(),
            Command::End => self.cursor = self.line_end(),
            Command::DraftStart => self.cursor = 0,
            Command::DraftEnd => self.cursor = self.draft.len(),
            Command::Delete => self.edit(self.cursor..self.right(), ""),
            Command::DeleteWord => self.edit(self.cursor..self.word_right(), ""),
            Command::Vertical(step) if self.move_suggestion(step) => return,
            Command::Vertical(step) => return self.arrow(step),
            Command::Page(step) => {
                let page = self.composer.area.len().saturating_sub(1).max(1);
                return self.vertical(step * page as isize);
            }
        }
        self.composer.manual = false;
        self.composer.preferred_column = None;
    }

    fn delete_line(&mut self) {
        let start = self.line_start();
        let end = self.line_end();
        if end < self.draft.len() {
            self.edit(start..end + 1, "");
        } else {
            // The last line owns the separator before it.
            self.edit(start.saturating_sub(1)..self.draft.len(), "");
        }
    }
    fn prepend_steer(&mut self, steer: PendingSteer) {
        self.typing = false;
        self.composer.manual = false;
        self.composer.preferred_column = None;
        let mut text = steer.draft;
        if !self.draft.is_empty() {
            text.push_str("\n\n");
        }
        let inverse = self.replace(0..0, &text, steer.attachments);
        self.undo.push(inverse);
        self.redo = History::default();
        self.cursor = self.draft.len();
    }

    /// Withdraw the latest pending steering message back into the composer.
    /// Steers already handed to the worker are flagged so the host only pops
    /// them after confirming the worker has not drained them yet.
    pub fn recall_steer(&mut self) -> bool {
        if let Some(steer) = self.steers.pop_if(|steer| !steer.dispatched) {
            self.prepend_steer(steer);
            return true;
        }
        if self.steers.iter().any(|steer| steer.dispatched) {
            self.cancel_steer_requested += 1;
            return true;
        }
        false
    }

    pub fn last_dispatched_steer_id(&self) -> Option<u64> {
        self.steers
            .iter()
            .rev()
            .find(|steer| steer.dispatched)
            .map(|steer| steer.id)
    }

    pub fn restore_steer(&mut self, id: u64) -> bool {
        let Some(pos) = self.steers.iter().position(|steer| steer.id == id) else {
            return false;
        };
        let steer = self.steers.remove(pos);
        self.prepend_steer(steer);
        true
    }

    pub fn pending_steer_dispatches(&self) -> Vec<(u64, Prompt)> {
        if self.compacting {
            return Vec::new();
        }
        self.steers
            .iter()
            .filter(|steer| !steer.dispatched)
            .map(|steer| (steer.id, build_prompt(&steer.draft, &steer.attachments)))
            .collect()
    }

    pub fn mark_steer_dispatched(&mut self, id: u64) {
        if let Some(steer) = self.steers.iter_mut().find(|steer| steer.id == id) {
            steer.dispatched = true;
        }
    }

    fn submit(&mut self) {
        if self.draft.trim_start().starts_with('!') {
            self.run_shell();
            return;
        }
        if self.draft.trim_start().starts_with('/') {
            if self.waiting {
                let suggestion = self
                    .suggestions()
                    .nth(self.selected_suggestion())
                    .map(|(name, _)| name);
                let command = suggestion.unwrap_or(self.draft.trim());
                let skill = self.is_skill_invocation(command);
                // `/mcp` and its deep links stay available while a turn
                // runs; everything else about the draft is validated locally
                // by the command, so it never becomes a steer. Skill
                // invocations are ordinary prompts and may steer.
                let mcp = command == "/mcp" || self.slash_token() == Some("/mcp");
                if !skill
                    && !matches!(
                        command,
                        "/agents"
                            | "/config"
                            | "/effort"
                            | "/exit"
                            | "/new"
                            | "/clear"
                            | "/models"
                            | "/provider"
                    )
                    && !matches!(
                        self.slash_token(),
                        Some("/config" | "/effort" | "/mcp" | "/models" | "/provider")
                    )
                    && !mcp
                {
                    return;
                }
            }
            // Built-in commands are not prompts: they end the browse without
            // entering the history. Skill invocations fall through and submit
            // the draft unchanged like any other prompt.
            self.browse = None;
            if self.slash() {
                return;
            }
        }
        if self.waiting || self.compacting {
            if self.stopping {
                return;
            }
            if !self.draft.trim().is_empty() && self.status.is_some() {
                let prompt = self.prompt();
                self.history.record(&prompt.text);
                self.next_steer_id += 1;
                self.steers.push(PendingSteer {
                    id: self.next_steer_id,
                    draft: std::mem::take(&mut self.draft),
                    attachments: std::mem::take(&mut self.attachments),
                    dispatched: false,
                });
            }
            self.undo = History::default();
            self.redo = History::default();
            self.typing = false;
            self.browse = None;
            self.attachments.clear();
            self.draft.clear();
            self.cursor = 0;
            return;
        }
        self.submit_message();
    }

    /// Submit literal startup text without interpreting shell or slash commands.
    pub(crate) fn submit_prompt(&mut self, text: String) {
        self.draft = clean(&text);
        self.attachments.clear();
        self.submit_message();
    }

    fn submit_message(&mut self) {
        let message = self.draft.as_str();
        if !message.trim().is_empty() {
            self.scroll.push(Scroll::Bottom);
            if self.status.is_some() {
                self.submission = Some(self.prompt());
                // Keep the last snapshot visible until the next delta or reply.
                self.waiting = true;
            }
            let prompt = self.prompt();
            self.history.record(&prompt.text);
            let attachments = std::mem::take(&mut self.attachments);
            self.push_user(message.to_owned(), attachments);
        }
        self.undo = History::default();
        self.redo = History::default();
        self.typing = false;
        self.browse = None;
        self.attachments.clear();
        self.draft.clear();
        self.cursor = 0;
    }

    fn apply_panel_save(&mut self, save: PanelSave) {
        if let Some(override_value) = save.session_memory {
            self.memory_override = override_value;
            self.memory_change = true;
        }
        if self.config.memory_enabled != save.config.memory_enabled {
            self.memory_change = true;
        }
        self.config = save.config.clone();
        if save.affects_client {
            self.saved_config = Some(save.config);
        }
    }

    fn close_composer_panel(&mut self, mut panel: ComposerPanel) {
        if let Some(save) = panel.take_saved() {
            self.apply_panel_save(save);
        }
        if panel.take_mcp_change() {
            self.mcp_change = Some(mcp::McpChange::Reload);
        }
        if panel.preserves_draft() {
            // An open management panel interrupts without touching the draft or
            // attachments the user was composing.
        } else if panel.restores_draft() {
            self.draft = self.stash.take().unwrap_or_default();
            self.cursor = self.draft.len();
        } else {
            self.stash = None;
            self.draft.clear();
            self.cursor = 0;
            self.attachments.clear();
        }
        self.browse = None;
        self.composer.manual = false;
        self.sync_mention();
    }

    /// Poll the active composer panel, MCP management and background skill
    /// discovery. Returns `true` when the frame must be redrawn.
    pub fn tick(&mut self) -> bool {
        let mut redraw = false;
        let mut save = None;
        let mut change = false;
        if let Some(panel) = &mut self.composer_panel {
            redraw |= panel.poll();
            save = panel.take_saved();
            change = panel.take_mcp_change();
        }
        if let Some(save) = save {
            self.apply_panel_save(save);
            redraw = true;
        }
        if change {
            self.mcp_change = Some(mcp::McpChange::Reload);
            redraw = true;
        }
        if let Some(backend) = &self.mcp {
            let revision = backend.revision();
            if revision != self.mcp_revision {
                self.mcp_revision = revision;
                redraw = true;
            }
        }
        redraw |= self.tick_mention();
        redraw |= self.tick_skills();
        redraw |= self.tick_shell();
        redraw
    }

    /// Install the MCP backend this chat drives. `main` calls this once per
    /// chat lifetime and again when a replacement session gets a fresh one.
    pub fn attach_mcp(&mut self, handle: crate::mcp::manager::Handle) {
        self.attach_mcp_backend(std::sync::Arc::new(mcp::Backend::new(handle)));
    }

    /// Install an already-built UI backend (tests and custom hosts).
    pub fn attach_mcp_backend(&mut self, backend: mcp::McpHandle) {
        self.mcp = Some(backend);
        self.mcp_revision = 0;
    }

    /// Take the committed MCP management change exactly once. Separate from
    /// [`Chat::take_config_change`]: provider configuration is never touched.
    pub fn take_mcp_change(&mut self) -> Option<mcp::McpChange> {
        self.mcp_change.take()
    }

    /// Whether MCP background work needs the host loop to keep polling instead
    /// of blocking on stdin.
    pub fn mcp_busy(&self) -> bool {
        self.composer_panel
            .as_ref()
            .is_some_and(ComposerPanel::busy)
            || self.mcp.as_ref().is_some_and(|backend| backend.busy())
    }

    /// Take the configuration the panel saved when it affects the LLM client,
    /// exactly once. `main` uses it to reconfigure the running session instead
    /// of requiring a restart.
    pub fn take_config_change(&mut self) -> Option<Config> {
        self.saved_config.take()
    }

    /// Effective persistent memory setting for this session.
    pub fn effective_memory_enabled(&self) -> bool {
        self.memory_override.unwrap_or(self.config.memory_enabled)
    }

    /// Returns `true` once after the global or per-session memory toggle changes.
    pub fn take_memory_change(&mut self) -> bool {
        std::mem::take(&mut self.memory_change)
    }

    /// Live `/config` metadata including the active model window and session memory override.
    pub(crate) fn setting_context(&self) -> crate::config::SettingContext {
        let mut ctx = self.config.setting_context(self.model_override.as_deref());
        ctx.session_memory = self.memory_override;
        ctx
    }

    pub fn has_composer_panel(&self) -> bool {
        self.composer_panel.is_some()
    }

    pub(crate) fn workspace_focused(&self) -> bool {
        self.workspace.as_ref().is_some_and(|pane| pane.focused)
    }

    pub fn is_unfocused(&self) -> bool {
        self.unfocused
    }

    fn set_unfocused(&mut self, unfocused: bool) {
        let regained = self.unfocused && !unfocused;
        self.unfocused = unfocused;
        if let Some(pane) = &mut self.workspace {
            pane.set_unfocused(unfocused);
        }
        if regained {
            self.schedule_immediate_skill_scan();
            self.mention.refresh_workspace_on_focus();
        }
    }

    pub fn composer_panel_busy(&self) -> bool {
        self.composer_panel
            .as_ref()
            .is_some_and(ComposerPanel::busy)
    }

    pub fn picker_escape_pending(&self) -> bool {
        self.picker.is_some() && matches!(self.pending.as_slice(), [27] | [27, 27])
    }
    /// Closes the picker, returning to the `/config` panel that opened it.
    pub fn close_picker(&mut self) {
        self.picker = None;
        self.restore_parked_panel();
    }

    /// Whether a buffered standalone `ESC` is waiting on a short timeout in a
    /// picker or composer-swapping panel.
    pub fn escape_pending(&self) -> bool {
        self.image_overlay.is_some() && matches!(self.pending.as_slice(), [27] | [27, 27])
            || self.picker_escape_pending()
            || self.mention.is_open() && matches!(self.pending.as_slice(), [27] | [27, 27])
            || self.workspace_focused() && matches!(self.pending.as_slice(), [27] | [27, 27])
            || self
                .composer_panel
                .as_ref()
                .is_some_and(ComposerPanel::escape_pending)
    }

    fn escape(&mut self) -> bool {
        self.selection_events.push(SelectionEvent::Clear);
        if self.image_overlay.is_some() {
            self.close_image_overlay();
            return true;
        }
        if self.picker.take().is_some() {
            self.restore_parked_panel();
            return true;
        }
        if self.panel.is_some() {
            self.panel_escape();
        } else if self
            .workspace
            .as_mut()
            .is_some_and(workspace::Workspace::escape)
        {
            return true;
        } else if self.mention.is_open() {
            self.dismiss_mention();
        } else if self.suggestions().next().is_some() {
            self.menu.dismissed = true;
        } else if self.browsing() {
            // Esc drops the recalled prompt and the draft comes back.
            self.restore_browse();
        } else if self.stop_running_shells() {
        } else if self.waiting || self.compacting {
            self.stop_requested = true;
            self.stopping = true;
        } else {
            return false;
        }
        true
    }

    pub fn expire_escape(&mut self) -> bool {
        if let Some(mut panel) = self.composer_panel.take() {
            let (outcome, handled) = panel.expire_escape();
            match outcome {
                PanelOutcome::Open => self.composer_panel = Some(panel),
                PanelOutcome::Close | PanelOutcome::Exit => self.close_composer_panel(panel),
            }
            return handled;
        }
        let standalone = matches!(self.pending.as_slice(), [27] | [27, 27]);
        if self.pending.first() == Some(&27) {
            self.pending.clear();
        }
        standalone && self.escape()
    }

    // Reads can split both UTF-8 characters and terminal escape sequences.
    pub fn input(&mut self, mut bytes: &[u8]) -> bool {
        // Direction of the wheel run already applied from this read, if any.
        let mut wheel: Option<isize> = None;
        // A single read can cross both sides of a `/config` picker handoff.
        while let Some((&byte, rest)) = bytes.split_first() {
            if let Some(mut panel) = self.composer_panel.take() {
                panel.set_backspace_is_bs(self.backspace_is_bs);
                let (outcome, consumed) = panel.input_bytes(bytes);
                if let Some(unfocused) = panel.take_unfocused() {
                    self.set_unfocused(unfocused);
                }
                if panel.take_mcp_change() {
                    self.mcp_change = Some(mcp::McpChange::Reload);
                }
                match outcome {
                    PanelOutcome::Open => {
                        if panel.drains_immediately()
                            && let Some(save) = panel.take_saved()
                        {
                            self.apply_panel_save(save);
                            panel.set_context(self.setting_context());
                        }
                        if let Some(id) = panel.take_pick_request() {
                            // Hand the screen to the same selector `/models` uses.
                            self.parked_panel = Some(panel);
                            self.open_setting(id);
                            bytes = &bytes[consumed..];
                            continue;
                        }
                        self.composer_panel = Some(panel);
                        return true;
                    }
                    PanelOutcome::Close => {
                        // `Save provider` closes the wizard while it writes the
                        // config, so drain the saved config inside
                        // `close_composer_panel`: `tick` runs before the read and
                        // would never see it.
                        self.close_composer_panel(panel);
                        return true;
                    }
                    PanelOutcome::Exit => {
                        self.close_composer_panel(panel);
                        return false;
                    }
                }
            }
            // A slash after a standalone Esc belongs to the restored panel
            // (or starts a command if this was a standalone picker).
            if self.paste.is_none() && self.picker_escape_pending() && byte == b'/' {
                self.expire_escape();
                continue;
            }
            bytes = rest;
            if let Some(data) = &mut self.paste {
                data.push(byte);
                if data.ends_with(PASTE_END) {
                    let mut data = self.paste.take().unwrap();
                    data.truncate(data.len() - PASTE_END.len());
                    self.insert_paste(data);
                }
                continue;
            }
            let mut byte = byte;
            // Keep terminal replies out of the draft, even across reads. A control
            // key interrupts an incomplete reply and is handled normally below.
            if self.pending == [27] && byte == b']' {
                self.pending.push(byte);
                continue;
            }
            if self.pending.starts_with(b"\x1b]") {
                if byte == 7 || (byte == b'\\' && self.pending.ends_with(&[27])) {
                    if byte != 7 {
                        self.pending.pop();
                    }
                    self.background =
                        parse_osc_rgb(&self.pending, b"\x1b]11;rgb:").or(self.background);
                    self.accent = parse_osc_rgb(&self.pending, b"\x1b]4;3;rgb:").or(self.accent);
                    self.pending.clear();
                    continue;
                }
                if (byte >= 32 || byte == 27) && self.pending.len() < 64 {
                    self.pending.push(byte);
                    continue;
                }
                self.pending.clear();
            }
            // Legacy terminals send Alt+Backspace as ESC followed by BS or DEL.
            if byte == b'v' && self.pending == [27] {
                self.pending.clear();
                byte = 22;
            } else if matches!(byte, 8 | 127) && self.pending == [27] {
                self.pending.clear();
                byte = 23;
            } else if byte == 8 && !self.backspace_is_bs {
                byte = 23;
            }
            // Some terminals send ESC-prefixed arrows for Alt+Up (ESC ESC [ A).
            if byte == 27 && self.pending == [27] {
                self.pending.push(27);
                continue;
            }
            if byte >= 0x20 && self.pending.first() == Some(&27) {
                self.pending.push(byte);
                if matches!(byte, b'u' | b'~')
                    && let Some(control) = control_byte(&self.pending)
                {
                    self.pending.clear();
                    if control == 27 {
                        self.escape();
                        continue;
                    }
                    byte = control;
                } else {
                    // A mouse report immediately following Escape is not an Alt key.
                    if self.pending == b"\x1b\x1b[<" {
                        self.pending.remove(0);
                        self.escape();
                        if let Some(panel) = &mut self.composer_panel {
                            // The panel needs the mouse prefix as well as the remaining bytes.
                            panel.input_bytes(&self.pending);
                            self.pending.clear();
                            continue;
                        }
                    }
                    let seq = self.pending.as_slice();
                    if byte == b't'
                        && seq.starts_with(b"\x1b[6;")
                        && let Some(cell) = crate::view::images::protocol::parse_csi_cell_size(seq)
                    {
                        self.cell_size = Some(cell);
                        self.pending.clear();
                        continue;
                    }
                    if matches!(seq, b"\x1b[I" | b"\x1b[O") {
                        self.set_unfocused(byte == b'O');
                        self.pending.clear();
                        continue;
                    }
                    if self.image_overlay.is_some() {
                        match seq {
                            b"\x1b[" | b"\x1bO" | b"\x1b\x1b[" | b"\x1b\x1bO" => continue,
                            b"\x1b[200~" => {
                                self.paste = Some(Vec::new());
                                self.pending.clear();
                                continue;
                            }
                            seq if seq.starts_with(b"\x1b[<") && matches!(byte, b'M' | b'm') => {
                                if let Some(mouse) = Mouse::parse(seq) {
                                    if mouse.is_motion() {
                                        self.pointer = Some((mouse.col, mouse.row));
                                        if let Some(overlay) = &mut self.image_overlay {
                                            overlay.update_hover(mouse.col, mouse.row);
                                        }
                                    } else {
                                        match mouse
                                            .action(isize::from(self.config.scroll_lines.max(1)))
                                        {
                                            Some(Scroll::Press { col, row, .. }) => {
                                                self.pointer = Some((col, row));
                                                if let Some(overlay) = &mut self.image_overlay {
                                                    let target = overlay.target_at(col, row);
                                                    overlay.pressed = target;
                                                    overlay.hovered = target
                                                        .filter(|t| *t != OverlayTarget::Backdrop);
                                                }
                                            }
                                            Some(Scroll::Drag { col, row }) => {
                                                self.pointer = Some((col, row));
                                                if let Some(overlay) = &mut self.image_overlay {
                                                    overlay.update_hover(col, row);
                                                }
                                            }
                                            Some(Scroll::Release { col, row }) => {
                                                self.pointer = Some((col, row));
                                                let action = self.image_overlay.as_mut().and_then(
                                                    |overlay| {
                                                        let target = overlay.target_at(col, row);
                                                        let pressed = overlay.pressed.take();
                                                        overlay.hovered = target.filter(|t| {
                                                            *t != OverlayTarget::Backdrop
                                                        });
                                                        (pressed.is_some() && pressed == target)
                                                            .then_some(target)
                                                            .flatten()
                                                    },
                                                );
                                                match action {
                                                    Some(
                                                        OverlayTarget::Close
                                                        | OverlayTarget::Backdrop,
                                                    ) => {
                                                        self.close_image_overlay();
                                                    }
                                                    Some(OverlayTarget::Open) => {
                                                        if let Some(overlay) =
                                                            &mut self.image_overlay
                                                        {
                                                            overlay.open_requested = true;
                                                        }
                                                    }
                                                    None => {}
                                                }
                                            }
                                            _ => {}
                                        }
                                    }
                                }
                                self.pending.clear();
                                continue;
                            }
                            _ if self.pending.len() < 32 && (0x20..=0x3f).contains(&byte) => {
                                continue;
                            }
                            _ => {
                                self.pending.clear();
                                continue;
                            }
                        }
                    }
                    // Alt+B doubles as word-left when there is no command to move.
                    if (seq == b"\x1bb" || matches!(modified_key(seq), Some((b'b' | b'B', 2))))
                        && self.picker.is_none()
                        && self.panel.is_none()
                        && self.command_registry.background(crate::team::ROOT_NAME)
                    {
                        self.pending.clear();
                        continue;
                    }
                    if self.picker.is_none()
                        && (self.panel.is_some() || !self.workspace_focused())
                        && let Some(key) = activity_key(seq)
                    {
                        if let Some(panel) = &mut self.panel {
                            if panel.mode == agents::Mode::Browse {
                                panel.transcript_key = Some(key);
                            }
                        } else {
                            self.exec_key = Some(key);
                        }
                        self.pending.clear();
                        continue;
                    }
                    if matches!(
                        seq,
                        b"\x1b[Z" | b"\x1b[1;2Z" | b"\x1b[9;2u" | b"\x1b[27;2;9~"
                    ) && self.picker.is_none()
                        && self.panel.is_none()
                        && self
                            .workspace
                            .as_mut()
                            .is_some_and(workspace::Workspace::previous_tab)
                    {
                        self.pending.clear();
                        continue;
                    }
                    if let Some(action) = command(seq) {
                        self.selection_events.push(SelectionEvent::Clear);
                        if let Some(p) = &mut self.picker {
                            p.navigate(action);
                        } else if let Some(panel) = &mut self.panel {
                            panel.sync_team(self.team.as_ref());
                            panel
                                .navigate(action, self.team.as_ref().map_or(0, |team| team.count()))
                        } else if !self
                            .workspace
                            .as_mut()
                            .is_some_and(|pane| pane.navigate(&action))
                        {
                            self.sync_mention();
                            match action {
                                Command::Vertical(step) if self.mention_navigate(step) => {}
                                _ => self.run_command(action),
                            }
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
                        b"\x1b[" | b"\x1bO" | b"\x1b\x1b[" | b"\x1b\x1bO" => continue,
                        b"\x1b[200~" => self.paste = Some(Vec::new()),
                        seq if seq.starts_with(b"\x1b[<") && matches!(byte, b'M' | b'm') => {
                            let Some(mouse) = Mouse::parse(seq) else {
                                self.pending.clear();
                                continue;
                            };
                            if mouse.is_motion() {
                                self.pointer = Some((mouse.col, mouse.row));
                            }
                            let event = mouse.action(isize::from(self.config.scroll_lines.max(1)));
                            // Ghostty and other emulators report one physical notch as
                            // several wheel events in the same read. Only the first one
                            // of a same-direction run counts, so a notch moves a list by
                            // one row instead of jumping the whole run.
                            match event {
                                Some(Scroll::Wheel { delta, .. }) => {
                                    let direction = delta.signum();
                                    if wheel == Some(direction) {
                                        self.pending.clear();
                                        continue;
                                    }
                                    wheel = Some(direction);
                                }
                                _ => wheel = None,
                            }
                            if let Some(p) = &mut self.picker {
                                match event {
                                    Some(Scroll::Wheel { delta, .. }) => {
                                        p.navigate(Command::Vertical(delta));
                                    }
                                    Some(Scroll::Press { .. }) => {
                                        self.selection_events.push(SelectionEvent::Clear);
                                    }
                                    _ => {}
                                }
                                self.pending.clear();
                                continue;
                            }
                            if self.panel.is_some() {
                                self.panel_pointer(event);
                                self.pending.clear();
                                continue;
                            }
                            let event = match &mut self.workspace {
                                Some(pane) => {
                                    let ev = pane.pointer(&mouse, event);
                                    self.selection_events.extend(pane.take_selection_events());
                                    ev
                                }
                                None => event,
                            };
                            // The workspace reports chat-area rows without its header;
                            // a release carries no row, so translate it the same way.
                            let header =
                                self.workspace.as_ref().map_or(0, |pane| pane.layout.header);
                            let event = self.mention_pointer(&mouse, event, header);
                            match event {
                                Some(Scroll::Press {
                                    col,
                                    row,
                                    ctrl: true,
                                }) => {
                                    self.link_click = Some((col, row));
                                    self.selection_events.push(SelectionEvent::Clear);
                                }
                                Some(Scroll::Press {
                                    col,
                                    row,
                                    ctrl: false,
                                }) if !self.composer.footer_area.contains(&row)
                                    && row + self.composer.padding >= self.composer.area.start
                                    && row < self.composer.area.end + self.composer.padding
                                    && col < self.composer.width + 4 + self.composer.inset =>
                                {
                                    self.click(col, row);
                                    self.selection_events
                                        .push(SelectionEvent::Press { col, row });
                                }
                                Some(
                                    action @ Scroll::Press {
                                        col,
                                        row,
                                        ctrl: false,
                                    },
                                ) => {
                                    // A plain click can open a link; hit testing
                                    // happens in the renderer against the drawn frame.
                                    self.link_click = Some((col, row));
                                    self.scroll.push(action);
                                    self.selection_events
                                        .push(SelectionEvent::Press { col, row });
                                }
                                Some(action @ Scroll::Drag { col, row }) => {
                                    self.scroll.push(action);
                                    self.selection_events
                                        .push(SelectionEvent::Drag { col, row });
                                }
                                Some(action @ Scroll::Release { col, row }) => {
                                    self.scroll.push(action);
                                    self.selection_events
                                        .push(SelectionEvent::Release { col, row });
                                }
                                Some(action) => self.scroll.push(action),
                                None => {}
                            }
                            if let Some(id) = self.sidebar_agent_click() {
                                self.open_agents_at(id);
                            }
                        }
                        _ if self.pending.len() < 32 && (0x20..=0x3f).contains(&byte) => continue,
                        _ => {}
                    }
                    self.pending.clear();
                    continue;
                }
            }
            if byte != 27 && self.image_overlay.is_some() {
                self.selection_events.push(SelectionEvent::Clear);
                match byte {
                    4 => return false,
                    3 | b'q' | b'Q' | b'\r' | b'\n' | b' ' => self.image_overlay = None,
                    b'o' | b'O' => {
                        if let Some(overlay) = &mut self.image_overlay {
                            overlay.open_requested = true;
                        }
                    }
                    _ => {}
                }
                continue;
            }
            if byte != 27 && self.picker.is_some() {
                self.selection_events.push(SelectionEvent::Clear);
                if !self.picker_key(byte) {
                    return false;
                }
                continue;
            }
            if byte != 27 && self.panel.is_some() {
                self.selection_events.push(SelectionEvent::Clear);
                if !self.panel_key(byte) {
                    return false;
                }
                continue;
            }
            if byte == 4 || (byte == 3 && self.draft.is_empty()) {
                return false;
            }
            if byte == 2 {
                self.pending.clear();
                self.selection_events.push(SelectionEvent::Clear);
                self.command_registry.background(crate::team::ROOT_NAME);
                continue;
            }
            if let Some(pane) = &mut self.workspace {
                let (handled, agent) = pane.key(byte);
                self.selection_events.extend(pane.take_selection_events());
                if let Some(id) = agent {
                    self.open_agents_at(id);
                }
                if handled {
                    self.pending.clear();
                    continue;
                }
            }
            if !matches!(byte, 0x80..=0xbf) {
                self.pending.clear();
            }
            if byte != 27 {
                self.composer.manual = false;
                self.composer.preferred_column = None;
                self.selection_events.push(SelectionEvent::Clear);
            }
            match byte {
                27 => {
                    self.typing = false;
                    self.pending.push(byte);
                }
                20 => self.open_agents(),
                9 => {
                    if !self.mention_tab() {
                        self.complete_slash();
                    }
                }
                7 => self.copy_latest = true,
                15 => self.exec_key = Some(ExecKey::Toggle),
                21 => self.exec_key = Some(ExecKey::Older),
                14 => self.exec_key = Some(ExecKey::Newer),
                18 => self.exec_key = Some(ExecKey::Output),
                3 => self.edit(0..self.draft.len(), ""),
                26 => self.restore(true),
                25 => self.restore(false),
                13 => {
                    if !self.mention_enter() {
                        self.submit();
                        if let Some(action) = &self.session_action {
                            return !matches!(action, SessionAction::Exit);
                        }
                    }
                }
                10 => self.edit(self.cursor..self.cursor, "\n"),
                11 => self.delete_line(),
                16 => {
                    self.recall_steer();
                }
                22 => self.paste_clipboard(),
                23 => self.edit(self.word_left()..self.cursor, ""),
                8 | 127 => {
                    let start = self.left();
                    self.edit(start..self.cursor, "");
                }
                1 | 5 => {
                    self.typing = false;
                    self.cursor = if byte == 1 { 0 } else { self.draft.len() };
                }
                0..=31 => {}
                _ => {
                    self.pending.push(byte);
                    match std::str::from_utf8(&self.pending) {
                        Ok(s) => {
                            if !s.contains(char::is_control) {
                                self.type_char(s.chars().next().unwrap());
                            }
                        }
                        Err(e) if e.error_len().is_none() => continue,
                        Err(_) => {}
                    }
                    self.pending.clear();
                }
            }
        }
        self.sync_mention();
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn draft_wrap_preserves_words_and_explicit_newlines() {
        let mut rows = Vec::new();
        for (text, width, expected) in [
            ("run timeout now", 9, vec![0, 4, 12]),
            ("run timeout now", 11, vec![0, 12]),
            ("run timeout ", 11, vec![0, 12]),
            ("run timeout", 11, vec![0, 11]),
            ("run\n\n  next\n", 8, vec![0, 4, 5, 12]),
            ("界界 abcdef", 5, vec![0, 7, 12]),
        ] {
            draft_rows(text, width, &mut rows);
            assert_eq!(rows, expected, "{text:?} at width {width}");
        }
    }

    #[test]
    fn vertical_navigation_follows_wrapped_words() {
        let mut chat = Chat::default();
        chat.composer.width = 9;
        chat.input(b"run timeout now\x1b[A");
        assert_eq!(&chat.draft[..chat.cursor], "run tim");
        chat.input(b"\x1b[B");
        assert_eq!(chat.cursor, chat.draft.len());
        assert_eq!(chat.draft, "run timeout now");
    }

    #[test]
    fn arrow_keys_browse_the_global_prompt_history_at_the_draft_edges() {
        let mut chat = Chat::default();
        chat.composer.width = 40;
        for prompt in ["first", "second", "third"] {
            chat.input(prompt.as_bytes());
            chat.input(b"\r");
        }
        assert_eq!(
            (chat.history.len(), chat.history.entry(0)),
            (3, Some("third"))
        );

        // The draft being typed waits while the arrows walk back in time.
        chat.input(b"draft");
        chat.input(b"\x1b[A");
        assert_eq!((chat.draft.as_str(), chat.cursor), ("third", 5));
        assert_eq!(chat.history_position(), Some((1, 3)));
        chat.input(b"\x1b[A\x1b[A");
        assert_eq!(chat.draft, "first");
        assert_eq!(chat.history_position(), Some((3, 3)));
        // The oldest prompt is the end of the list: the chat scrolls instead.
        let scroll = chat.scroll.len();
        chat.input(b"\x1b[A");
        assert_eq!(chat.draft, "first");
        assert_eq!(chat.scroll.len(), scroll + 1);

        // Down walks forward again and puts the waiting draft back.
        chat.input(b"\x1b[B\x1b[B\x1b[B");
        assert_eq!((chat.draft.as_str(), chat.cursor), ("draft", 5));
        assert_eq!(chat.history_position(), None);
        assert!(!chat.browsing());
    }

    #[test]
    fn history_arrows_wait_until_the_cursor_reaches_a_draft_edge() {
        let mut chat = Chat::default();
        chat.composer.width = 40;
        chat.input(b"recalled\r");
        chat.input(b"one\ntwo\nthree");
        // Inside the draft the arrows still move the cursor between lines.
        chat.input(b"\x1b[A");
        assert_eq!(&chat.draft[..chat.cursor], "one\ntwo");
        chat.input(b"\x1b[A");
        assert_eq!(&chat.draft[..chat.cursor], "one");
        assert!(!chat.browsing());
        // Only the first row hands the arrow to the global history.
        chat.input(b"\x1b[A");
        assert_eq!(chat.draft, "recalled");
        chat.input(b"\x1b[B");
        assert_eq!(chat.draft, "one\ntwo\nthree");
        assert_eq!(chat.cursor, 3);
    }

    #[test]
    fn history_keeps_the_waiting_draft_attachments_and_records_prompt_text() {
        let mut chat = Chat::default();
        chat.composer.width = 40;
        chat.input(b"first prompt\r");
        chat.input(b"see ");
        chat.attach("[#image 1]", Body::Image("one.png".into()));
        chat.input(b" this");
        chat.input(b"\x1b[A");
        assert_eq!(chat.draft, "first prompt");
        assert!(chat.attachments.is_empty());
        chat.input(b"\x1b[B");
        assert_eq!(chat.draft, "see [#image 1] this");
        assert_eq!(chat.attachments.len(), 1);
        assert_eq!(chat.attachments[0].range, 4..14);
        // The image label stays out of the history.
        chat.input(b"\r");
        assert_eq!(chat.history.entry(0), Some("see  this"));
    }

    #[test]
    fn escape_and_editing_end_the_prompt_history_browse() {
        let mut chat = Chat::default();
        chat.composer.width = 40;
        chat.input(b"kept\r");
        chat.input(b"\x1b[A");
        assert_eq!((chat.draft.as_str(), chat.cursor), ("kept", 4));
        chat.input(b"\x1b");
        assert!(chat.expire_escape());
        assert_eq!(chat.draft, "");
        assert!(!chat.browsing());

        chat.input(b"typed");
        chat.input(b"\x1b[A");
        assert_eq!(chat.draft, "kept");
        // Editing turns the recalled prompt into the live draft, so the
        // stashed text is gone and Down no longer walks the history.
        chat.input(b"!");
        assert_eq!(chat.draft, "kept!");
        assert!(!chat.browsing());
        chat.input(b"\x1b[B");
        assert_eq!((chat.draft.as_str(), chat.cursor), ("kept!", 5));
    }

    #[test]
    fn slash_commands_and_blank_drafts_stay_out_of_the_prompt_history() {
        let mut chat = Chat::default();
        chat.composer.width = 40;
        chat.input(b"   \r");
        chat.input(b"/usage\r");
        assert!(chat.history.is_empty());

        // A slash command ends a browse instead of joining the list.
        chat.input(b"prompt\r");
        chat.input(b"\x1b[A");
        assert_eq!(chat.draft, "prompt");
        chat.input(b"\r");
        assert_eq!(chat.history.entries(), ["prompt".to_owned()]);
    }

    #[test]
    fn steer_prompts_join_the_history() {
        let mut chat = Chat {
            status: Some("test".into()),
            waiting: true,
            ..Default::default()
        };
        chat.composer.width = 40;
        chat.input(b"change course\r");
        assert_eq!(chat.steers.len(), 1);
        assert_eq!(chat.history.entry(0), Some("change course"));
    }

    #[test]
    fn prompt_history_is_shared_by_every_session() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("prompt-history.json");
        let mut first = Chat {
            history: history::PromptHistory::load(&path),
            ..Default::default()
        };
        first.composer.width = 40;
        first.input(b"shared prompt\r");

        let mut second = Chat {
            history: history::PromptHistory::load(&path),
            ..Default::default()
        };
        second.composer.width = 40;
        second.input(b"\x1b[A");
        assert_eq!(second.draft, "shared prompt");
    }

    #[test]
    fn steering_keeps_stream_and_running_tools_until_delivery() {
        use crate::llm::Progress;
        for enter in ["\r", "\x1b[13u", "\x1b[27;1;13~"] {
            let mut chat = Chat {
                status: Some("test".into()),
                ..Default::default()
            };
            chat.input(b"first\r");
            chat.submission.take();
            chat.append_delta("partial");
            chat.input(b"\r");
            assert_eq!(chat.streaming, Some(1));
            assert!(chat.steers.is_empty());

            chat.input(b"change\x1b[13;2ucourse");
            chat.attach("[#image 1]", Body::Image("image.png".into()));
            for byte in enter.bytes() {
                chat.input(&[byte]);
            }
            assert!(chat.submission.is_none());
            assert!(chat.waiting && chat.draft.is_empty() && !chat.stop_requested);
            assert_eq!(chat.streaming, Some(1));
            assert_eq!(chat.messages.len(), 2);
            assert_eq!(chat.steers.len(), 1);
            let dispatches = chat.pending_steer_dispatches();
            assert_eq!(dispatches.len(), 1);
            assert_eq!(dispatches[0].1.text, "change\ncourse");
            assert_eq!(dispatches[0].1.images.len(), 1);
            chat.mark_steer_dispatched(dispatches[0].0);

            // Second consecutive steer while still waiting stays pending beside the first.
            chat.input(b"second\r");
            assert_eq!(chat.steers.len(), 2);
            let next = chat.pending_steer_dispatches();
            assert_eq!(next.len(), 1);
            assert_eq!(next[0].1.text, "second");
            chat.mark_steer_dispatched(next[0].0);

            chat.progress(Progress::Steered {
                reply: Some("completed".into()),
                ids: vec![dispatches[0].0, next[0].0],
            });
            assert!(chat.steers.is_empty());
            assert!(chat.streaming.is_none());
            assert_eq!(chat.messages[1], ('●', "completed".into()));
            assert_eq!(chat.messages[2].0, '›');
            assert!(chat.message_attachments.contains_key(&2));
            assert_eq!(chat.messages[3], ('›', "second".into()));
        }
    }

    #[test]
    fn recall_steer_supports_cross_terminal_shortcuts_and_preserves_order_and_attachments() {
        for seq in [
            "\x1b[1;3A",
            "\x1b[1;3:1A",
            "\x1b[1;67A",
            "\x1b[1;131A",
            "\x1bO1;3A",
            "\x1bO3A",
            "\x1b[57352;3u",
            "\x1b\x1b[A",
            "\x1b\x1bOA",
            "\x1b[1;5A",
            "\x1bO1;5A",
            "\x1bO5A",
            "\x1b[57352;5u",
            "\x10",
            "\x1b[112;5u",
            "\x1b[27;5;112~",
        ] {
            let mut chat = Chat {
                status: Some("test".into()),
                waiting: true,
                ..Default::default()
            };
            chat.input(b"first ");
            chat.attach("[#image 1]", Body::Image("one.png".into()));
            chat.input(b"\rsecond\r");
            assert_eq!(chat.steers.len(), 2);

            // Key releases never withdraw a pending steer.
            chat.input(b"\x1b[1;3:3A\x1b[57352;3:3u");
            assert_eq!(chat.steers.len(), 2);

            for byte in seq.bytes() {
                chat.input(&[byte]);
            }
            assert!(!chat.expire_escape(), "{seq:?}");
            assert!(!chat.stop_requested && chat.waiting, "{seq:?}");
            assert_eq!(chat.steers.len(), 1, "{seq:?}");
            assert_eq!(chat.draft, "second", "{seq:?}");

            // Recalling the earlier steer prepends it and keeps image attachments aligned.
            chat.input(seq.as_bytes());
            assert!(chat.steers.is_empty(), "{seq:?}");
            assert_eq!(chat.draft, "first [#image 1]\n\nsecond", "{seq:?}");
            let images: Vec<_> = chat.images(None).collect();
            assert_eq!(images.len(), 1);
            assert_eq!(&chat.draft[images[0].0.clone()], "[#image 1]");
            assert_eq!(images[0].1, Path::new("one.png"));
        }
    }

    #[test]
    fn dispatched_steer_recall_waits_for_host_confirmation_and_ignores_overlays() {
        let mut chat = Chat {
            status: Some("test".into()),
            waiting: true,
            ..Default::default()
        };
        chat.input(b"one\rtwo\r");
        let ids: Vec<u64> = chat
            .pending_steer_dispatches()
            .into_iter()
            .map(|(id, _)| id)
            .collect();
        chat.mark_steer_dispatched(ids[0]);
        chat.mark_steer_dispatched(ids[1]);

        // Open overlays absorb Alt+Up without recalling steers.
        chat.input(b"\x14\x1b[1;3A");
        assert_eq!(chat.cancel_steer_requested, 0);
        chat.input(b"\x1b[27u");
        assert!(chat.panel.is_none());

        chat.input(b"\x1b[1;3A");
        assert_eq!(chat.cancel_steer_requested, 1);
        assert_eq!(chat.steers.len(), 2);
        assert_eq!(chat.last_dispatched_steer_id(), Some(ids[1]));
        assert!(chat.restore_steer(ids[1]));
        assert_eq!(chat.draft, "two");
        assert_eq!(chat.steers.len(), 1);

        // Undelivered dispatched steer is restored before the existing draft on stop/error.
        chat.finish(Err(anyhow::anyhow!("Stopped by user")));
        assert!(chat.steers.is_empty());
        assert_eq!(chat.draft, "one\n\ntwo");
    }

    #[test]
    fn finish_ok_promotes_undispatched_steers_into_one_combined_submission() {
        let mut chat = Chat {
            status: Some("test".into()),
            ..Default::default()
        };
        chat.input(b"start\r");
        chat.submission.take();
        chat.input(b"alpha\rbeta\r");
        assert_eq!(chat.steers.len(), 2);
        chat.finish(Ok(Reply {
            estimate: Default::default(),
            text: "done".into(),
            usage: Default::default(),
            effort: None,
        }));
        assert!(chat.waiting && chat.steers.is_empty());
        let prompt = chat.submission.take().unwrap();
        assert_eq!(prompt.text, "alpha\n\nbeta");
        assert_eq!(
            chat.messages,
            [
                ('›', "start".into()),
                ('●', "done".into()),
                ('›', "alpha".into()),
                ('›', "beta".into()),
            ]
        );
    }

    #[test]
    fn pending_steers_stay_out_of_saved_chat_until_delivered() {
        use crate::llm::Progress;
        let root = tempfile::tempdir().unwrap();
        let mut chat = Chat {
            status: Some("test".into()),
            directory: Some(SessionDir::pending(
                root.path(),
                chrono::Local::now().date_naive(),
            )),
            ..Default::default()
        };
        chat.input(b"hello\r");
        chat.save_chat().unwrap();
        chat.input(b"unsent steer\r");
        let id = chat.steers[0].id;
        chat.save_chat().unwrap();
        let path = chat
            .directory
            .as_ref()
            .unwrap()
            .writable_path()
            .unwrap()
            .join("chat.jsonl");
        assert!(
            !std::fs::read_to_string(&path)
                .unwrap()
                .contains("unsent steer")
        );
        chat.progress(Progress::Steered {
            reply: None,
            ids: vec![id],
        });
        chat.save_chat().unwrap();
        assert!(
            std::fs::read_to_string(&path)
                .unwrap()
                .contains("unsent steer")
        );
    }

    #[test]
    fn escape_dismisses_overlays_before_requesting_stop_and_keeps_the_draft() {
        for escape in ["\x1b", "\x1b[27u", "\x1b[27;1;27~"] {
            let mut chat = Chat::default();
            let press = |chat: &mut Chat| {
                for byte in escape.bytes() {
                    chat.input(&[byte]);
                }
                chat.expire_escape();
            };
            press(&mut chat);
            assert!(!chat.stop_requested);
            chat.waiting = true;
            chat.input(b"/ag\x14");
            assert!(chat.panel.is_some());
            press(&mut chat);
            assert!(chat.panel.is_none() && !chat.stop_requested);
            assert!(chat.suggestions().next().is_some());
            press(&mut chat);
            assert!(chat.suggestions().next().is_none() && !chat.stop_requested);
            chat.input(b"\x1b[D\x1b[27;1:3u\x1b[");
            chat.expire_escape();
            assert!(!chat.stop_requested);
            press(&mut chat);
            assert!(chat.stop_requested && chat.waiting);
            chat.finish(Err(anyhow::anyhow!("Stopped")));
            assert_eq!(chat.draft, "/ag");
            assert_eq!(chat.cursor, 2);
        }
    }

    #[test]
    fn steering_leaves_running_tools_active_while_stop_marks_them_interrupted() {
        use crate::llm::Progress;
        let mut chat = Chat {
            status: Some("test".into()),
            waiting: true,
            ..Default::default()
        };
        chat.progress(Progress::Started {
            edit_ops: None,
            name: "read".into(),
            target: "file".into(),
        });
        chat.input(b"instead\r");
        assert!(chat.activities[&0].running());
        assert_eq!(chat.activities[&0].failures, 0);
        chat.progress(Progress::Finished {
            error: None,
            name: None,
            target: None,
        });
        assert!(!chat.activities[&0].running());
        assert_eq!(chat.activities[&0].failures, 0);

        chat.progress(Progress::Started {
            edit_ops: None,
            name: "exec".into(),
            target: "sleep 5".into(),
        });
        chat.finish(Err(anyhow::anyhow!("Stopped")));
        assert!(!chat.activities[&0].running());
        assert_eq!(chat.activities[&0].failures, 1);
        assert_eq!(chat.draft, "instead");
    }

    #[test]
    fn retrying_and_failed_turns_discard_in_flight_usage_without_double_counting() {
        use crate::llm::Progress;
        let mut chat = Chat {
            status: Some("test".into()),
            waiting: true,
            ..Default::default()
        };
        let first = Usage {
            input: Some(1_000),
            output: Some(200),
            total: Some(1_200),
            cached: Some(600),
        };
        chat.update_usage(
            Usage {
                input: Some(1_000),
                output: Some(50),
                total: Some(1_050),
                cached: Some(600),
            },
            Estimate::default(),
        );
        assert_eq!(chat.displayed_totals().output, Some(50));
        assert_eq!(chat.displayed_totals().cached, Some(600));
        assert_eq!(chat.displayed_totals().actual_input, Some(1_000));
        // Intermediate commit locks in 200 and clears in-flight (no 50+200 or 200+200).
        chat.commit_usage(first, Estimate::default());
        assert_eq!(chat.totals.input, Some(1_000));
        assert_eq!(chat.totals.output, Some(200));
        assert_eq!(chat.totals.cached, Some(600));
        assert_eq!(chat.totals.actual_input, Some(1_000));
        assert_eq!(chat.displayed_totals(), chat.totals);

        // Second request streams partial data, then retries: in-flight clears without committing.
        chat.update_usage(
            Usage {
                input: Some(1_500),
                output: Some(80),
                total: Some(1_580),
                cached: Some(900),
            },
            Estimate::default(),
        );
        assert_eq!(chat.displayed_totals().input, Some(2_500));
        assert_eq!(chat.displayed_totals().output, Some(280));
        assert_eq!(chat.displayed_totals().cached, Some(1_500));
        assert_eq!(chat.displayed_totals().actual_input, Some(2_500));
        chat.progress(Progress::Retrying("Retry 1/3".into()));
        assert_eq!(chat.totals.input, Some(1_000));
        assert_eq!(chat.totals.output, Some(200));
        assert_eq!(chat.totals.cached, Some(600));
        assert_eq!(chat.totals.actual_input, Some(1_000));
        assert_eq!(chat.displayed_totals(), chat.totals);

        // Attempt 2 streams partial data, then fails: in-flight clears, latest usage/totals stay.
        let aborted = Usage {
            input: Some(1_600),
            output: Some(30),
            total: Some(1_630),
            cached: Some(1_200),
        };
        chat.update_usage(aborted, Estimate::default());
        assert_eq!(chat.displayed_totals().cached, Some(1_800));
        assert_eq!(chat.displayed_totals().actual_input, Some(2_600));
        chat.finish(Err(anyhow::anyhow!("Stopped by user")));
        assert_eq!(chat.totals.input, Some(1_000));
        assert_eq!(chat.totals.output, Some(200));
        assert_eq!(chat.totals.cached, Some(600));
        assert_eq!(chat.totals.actual_input, Some(1_000));
        assert_eq!(chat.displayed_totals(), chat.totals);
        assert_eq!(chat.usage, aborted);

        // Final reply streams then finishes Ok: committed once without double-counting in-flight.
        let final_usage = Usage {
            input: Some(1_000),
            output: Some(100),
            total: Some(1_100),
            cached: Some(400),
        };
        chat.update_usage(final_usage, Estimate::default());
        assert_eq!(chat.displayed_totals().cached, Some(1_000));
        assert_eq!(chat.displayed_totals().actual_input, Some(2_000));
        chat.finish(Ok(Reply {
            estimate: Estimate::default(),
            text: "done".into(),
            usage: final_usage,
            effort: None,
        }));
        assert_eq!(chat.totals.cached, Some(1_000));
        assert_eq!(chat.totals.actual_input, Some(2_000));
        assert_eq!(chat.displayed_totals(), chat.totals);
    }

    #[test]
    fn automatic_compaction_marks_the_context_estimate_until_the_next_request() {
        use crate::llm::Progress;
        let mut chat = Chat {
            status: Some("test".into()),
            context_window: Some(200_000),
            ..Default::default()
        };
        let usage = Usage {
            input: Some(120_000),
            output: Some(500),
            total: Some(120_500),
            cached: None,
        };
        chat.update_usage(
            usage,
            Estimate {
                elapsed: std::time::Duration::from_secs(2),
                ..Default::default()
            },
        );
        chat.append_delta("partial answer");
        chat.progress(Progress::AnswerReady {
            text: "answered".into(),
            usage,
            estimate: chat.estimate,
        });
        chat.progress(Progress::Compacting);
        assert!(chat.estimate.rate(500).is_none());
        assert_eq!(chat.displayed_totals().total(), Some(120_500));
        assert!(chat.compacting);
        assert!(chat.has_animated_indicator());

        let summary = Usage {
            input: Some(2_000),
            output: Some(100),
            ..Default::default()
        };
        chat.update_usage(summary, Estimate::default());
        assert_eq!(chat.displayed_totals().last_input, Some(120_000));
        assert_eq!(chat.displayed_totals().total(), Some(122_600));
        chat.commit_request_usage(RequestKind::Compaction, summary, Estimate::default());
        assert_eq!(chat.displayed_totals().total(), Some(122_600));

        chat.progress(Progress::Compacted {
            before: 120_000,
            after: 24_000,
            post_turn: true,
            manual: false,
        });
        assert!(!chat.compacting);
        assert_eq!(
            chat.messages.last().unwrap(),
            &(
                '·',
                "Context compacted automatically · 120K → ~24K tokens".to_owned()
            )
        );

        // The reply's usage describes the context that was dropped, so the turn
        // ends with the restored estimate instead.
        chat.finish(Ok(Reply {
            estimate: Estimate::default(),
            text: "answered".into(),
            usage,
            effort: None,
        }));
        assert_eq!(chat.totals.last_input, Some(24_000));
        assert_eq!(chat.totals.total(), Some(122_600));
        assert!(chat.displayed_totals().last_input_estimated);
        assert_eq!(chat.messages[0], ('●', "answered".into()));

        // The next request reports real usage, replacing the estimate.
        chat.update_usage(
            Usage {
                input: Some(24_300),
                ..usage
            },
            Estimate::default(),
        );
        assert!(!chat.displayed_totals().last_input_estimated);
        assert_eq!(chat.displayed_totals().last_input, Some(24_300));
    }

    #[test]
    fn failed_post_turn_compaction_keeps_the_answer_in_the_transcript() {
        use crate::llm::Progress;
        let mut chat = Chat::default();
        chat.append_delta("final answer");
        chat.progress(Progress::Compacting);
        chat.progress(Progress::Compacting);
        chat.progress(Progress::CompactionFailed("mock failure".into()));
        assert!(!chat.compacting);
        assert_eq!(
            chat.messages[1],
            (
                '!',
                "Automatic context compaction failed: mock failure".to_owned()
            )
        );
        chat.finish(Ok(Reply {
            estimate: Estimate::default(),
            text: "final answer".into(),
            usage: Usage {
                input: Some(1_000),
                output: Some(20),
                total: Some(1_020),
                cached: None,
            },
            effort: None,
        }));
        assert_eq!(chat.messages[0], ('●', "final answer".into()));
        assert!(!chat.displayed_totals().last_input_estimated);
        assert_eq!(chat.totals.last_input, Some(1_000));
    }

    #[test]
    fn post_turn_compaction_notices_follow_nonstreaming_answers() {
        use crate::llm::Progress;

        for (event, notice) in [
            (
                Progress::Compacted {
                    before: 120_000,
                    after: 24_000,
                    post_turn: true,
                    manual: false,
                },
                (
                    '·',
                    "Context compacted automatically · 120K → ~24K tokens".into(),
                ),
            ),
            (
                Progress::CompactionFailed("mock failure".into()),
                (
                    '!',
                    "Automatic context compaction failed: mock failure".into(),
                ),
            ),
        ] {
            let mut chat = Chat::default();
            chat.progress(Progress::AnswerReady {
                text: "answer from JSON".into(),
                usage: Usage::default(),
                estimate: Estimate::default(),
            });
            chat.progress(Progress::Compacting);
            chat.progress(event);
            assert!(!chat.compacting);
            assert_eq!(
                chat.messages,
                [('●', "answer from JSON".into()), notice.clone()]
            );

            chat.finish(Ok(Reply {
                estimate: Estimate::default(),
                text: "answer from JSON".into(),
                usage: Usage::default(),
                effort: None,
            }));
            assert_eq!(chat.messages, [('●', "answer from JSON".into()), notice]);
        }
    }

    #[test]
    fn interrupted_maintenance_keeps_the_answer_and_notice_once() {
        use crate::llm::Progress;

        let mut chat = Chat::default();
        chat.progress(Progress::AnswerReady {
            text: "first answer".into(),
            usage: Usage::default(),
            estimate: Estimate::default(),
        });
        chat.progress(Progress::Compacted {
            before: 120_000,
            after: 24_000,
            post_turn: true,
            manual: false,
        });
        assert_eq!(chat.messages.len(), 2);

        chat.finish(Err(anyhow::anyhow!("Stopped by user")));
        chat.finish(Ok(Reply {
            estimate: Estimate::default(),
            text: "next answer".into(),
            usage: Usage::default(),
            effort: None,
        }));
        assert_eq!(
            chat.messages,
            [
                ('●', "first answer".into()),
                (
                    '·',
                    "Context compacted automatically · 120K → ~24K tokens".into()
                ),
                ('!', "Stopped by user".into()),
                ('●', "next answer".into()),
            ]
        );
    }

    #[test]
    fn sanitize_base_url_and_sync_cache_target_semantics() {
        use crate::llm::Api;

        assert_eq!(
            sanitize_base_url("https://user:s3cr3t@API.Example.COM:443/v1/?api_key=tok#frag"),
            "https://api.example.com/v1"
        );
        assert_eq!(
            sanitize_base_url("http://:onlypass@127.0.0.1:8080/v1?x=1#y"),
            "http://127.0.0.1:8080/v1"
        );
        assert_eq!(
            sanitize_base_url("https://user@example.com/v1/"),
            "https://example.com/v1"
        );
        assert_eq!(
            sanitize_base_url("https://secret:pw@bad host/v1?k=v#sec"),
            "https://bad host/v1"
        );

        let mut chat = Chat::default();
        chat.commit_usage(
            Usage {
                input: Some(1_000),
                output: Some(100),
                total: Some(1_100),
                cached: Some(800),
            },
            Estimate::default(),
        );
        chat.update_usage(
            Usage {
                input: Some(500),
                output: Some(25),
                total: Some(525),
                cached: Some(250),
            },
            Estimate::default(),
        );

        let base = CacheTarget::new(
            "acme",
            "m1",
            Api::Responses,
            "https://user:pass@api.example.com/v1/?key=secret#frag",
        );
        assert_eq!(base.base_url, "https://api.example.com/v1");

        // None -> None is a no-op; None -> Some adopts without wiping cache.
        assert!(!chat.sync_cache_target(None));
        assert!(!chat.sync_cache_target(Some(base.clone())));
        assert_eq!(chat.cache_target(), Some(&base));
        assert_eq!(chat.totals.cached, Some(800));
        assert_eq!(chat.displayed_totals().cached, Some(1_050));

        // Re-syncing an equivalent target (even with trailing slash/secrets) does not reset.
        let equivalent = CacheTarget {
            provider_key: "acme".into(),
            model_id: "m1".into(),
            api: Api::Responses,
            base_url: "https://other:pw@api.example.com/v1#x".into(),
        };
        assert!(!chat.sync_cache_target(Some(equivalent)));
        assert_eq!(chat.totals.cached, Some(800));

        // Dropping to local mode (None) keeps the target; reconnecting to the same target keeps cache.
        assert!(!chat.sync_cache_target(None));
        assert_eq!(chat.cache_target(), Some(&base));
        assert!(!chat.sync_cache_target(Some(base.clone())));
        assert_eq!(chat.totals.cached, Some(800));

        // Changing any of provider_key, model_id, api, or sanitized base_url resets only cache.
        let variants = [
            CacheTarget::new("beta", "m1", Api::Responses, "https://api.example.com/v1"),
            CacheTarget::new("beta", "m2", Api::Responses, "https://api.example.com/v1"),
            CacheTarget::new(
                "beta",
                "m2",
                Api::ChatCompletions,
                "https://api.example.com/v1",
            ),
            CacheTarget::new(
                "beta",
                "m2",
                Api::ChatCompletions,
                "https://other.example.com/v1",
            ),
        ];
        for next in variants {
            chat.totals.cached = Some(400);
            chat.totals.actual_input = Some(1_000);
            chat.in_flight.cached = Some(200);
            chat.in_flight.actual_input = Some(500);
            let before_input = chat.displayed_totals().input;
            let before_output = chat.displayed_totals().output;
            assert!(chat.sync_cache_target(Some(next.clone())));
            assert_eq!(chat.cache_target(), Some(&next));
            assert_eq!(chat.totals.cached, None);
            assert_eq!(chat.totals.actual_input, None);
            assert_eq!(chat.in_flight.cached, None);
            assert_eq!(chat.in_flight.actual_input, None);
            assert_eq!(chat.displayed_totals().input, before_input);
            assert_eq!(chat.displayed_totals().output, before_output);
            assert_eq!(chat.usage.cached, Some(250));
        }

        // Dropping to local mode then reconnecting to a different target resets cache.
        chat.totals.cached = Some(300);
        chat.totals.actual_input = Some(600);
        assert!(!chat.sync_cache_target(None));
        assert!(chat.sync_cache_target(Some(base.clone())));
        assert_eq!(chat.totals.cached, None);
        assert_eq!(chat.totals.actual_input, None);
    }

    #[test]
    fn pasted_images_follow_draft_order_and_undo_without_sending_labels() {
        let mut chat = Chat {
            status: Some("test".into()),
            ..Chat::default()
        };
        let first = PathBuf::from("image-1.png");
        let second = PathBuf::from("image-2.png");
        chat.input(b"literal [#image 1]\n");
        chat.attach("[#image 1]", Body::Image(first.clone()));
        chat.input(b"\x1b[D");
        chat.attach("[#image 2]", Body::Image(second.clone()));
        chat.input(b"\x7f");
        assert_eq!(chat.prompt().images, std::slice::from_ref(&first));
        chat.input(b"\x1a\x03\x1a\r");
        assert_eq!(
            chat.messages[0].1,
            "literal [#image 1]\n[#image 2][#image 1]"
        );
        let prompt = chat.submission.unwrap();
        assert_eq!(prompt.text, "literal [#image 1]\n");
        assert_eq!(prompt.images, [second, first]);
    }

    #[test]
    fn image_only_and_next_message_have_independent_attachments() {
        let mut chat = Chat {
            status: Some("test".into()),
            ..Chat::default()
        };
        chat.attach("[#image 1]", Body::Image("image-1.png".into()));
        chat.input(b"\r");
        let prompt = chat.submission.take().unwrap();
        assert!(prompt.text.is_empty());
        assert_eq!(prompt.images.len(), 1);
        chat.waiting = false;
        chat.input(b"next\r");
        assert!(chat.submission.unwrap().images.is_empty());
    }

    #[test]
    fn extended_clipboard_keys_ignore_release_and_locks() {
        for seq in [
            "\x1b[118;5u",
            "\x1b[118;133u",
            "\x1b[118;3u",
            "\x1b[27;5;118~",
        ] {
            assert_eq!(control_byte(seq.as_bytes()), Some(22));
        }
        assert_eq!(control_byte(b"\x1b[118;5:3u"), None);
    }

    #[test]
    fn word_backspace_variants_and_undo() {
        for key in [
            "\x08",
            "\x17",
            "\x1b\x7f",
            "\x1b\x08",
            "\x1b[127;5u",
            "\x1b[127;131u",
            "\x1b[27;5;127~",
            "\x1b[27;3;8~",
        ] {
            let mut chat = Chat::default();
            chat.input("one naïve  ".as_bytes());
            for byte in key.bytes() {
                assert!(chat.input(&[byte]));
            }
            assert_eq!(chat.draft, "one ", "{key:?}");
            chat.input(b"\x1a");
            assert_eq!(chat.draft, "one naïve  ");
        }
        let mut chat = Chat {
            backspace_is_bs: true,
            ..Chat::default()
        };
        chat.input(b"word\x08");
        assert_eq!(chat.draft, "wor");
        chat.input(b"\x1b\x08");
        assert!(chat.draft.is_empty());
    }

    #[test]
    fn word_deletion_preserves_attachment_boundaries() {
        let mut chat = Chat::default();
        let data = "foo\n".repeat(40);
        chat.input(format!("a\x1b[200~{data}\x1b[201~b\x1b[D\x17").as_bytes());
        assert_eq!(chat.draft, "ab");
        chat.input(b"\x1a\x1b[D\x1b[3;5~");
        assert_eq!(chat.draft, "ab");
        chat.input(b"\x1a");
        assert_eq!(chat.prompt().text, format!("a{data}b"));
    }

    #[test]
    fn home_end_variants_target_logical_lines() {
        for (home, end) in [
            ("\x1b[H", "\x1b[F"),
            ("\x1bOH", "\x1bOF"),
            ("\x1b[7~", "\x1b[8~"),
            ("\x1b[1~", "\x1b[4~"),
            ("\x1b[57356;129u", "\x1b[57357;129u"),
            ("\x1b[1;65H", "\x1b[1;65F"),
        ] {
            let mut chat = Chat::default();
            chat.composer.width = 3;
            chat.input("abc\n界long\nxyz\x1b[D\x1b[D\x1b[D\x1b[D".as_bytes());
            for b in home.bytes() {
                chat.input(&[b]);
            }
            assert_eq!(chat.cursor, 4, "{home:?}");
            chat.input(end.as_bytes());
            assert_eq!(chat.cursor, "abc\n界long".len());
            chat.input(b"\x1b[1;5~");
            assert_eq!(chat.cursor, 0);
            chat.input(b"\x1b[4;5~");
            assert_eq!(chat.cursor, chat.draft.len());
        }
    }
    #[test]
    fn undo_cursor_is_stable_across_navigation_and_redo() {
        let mut chat = Chat::default();
        chat.input(b"abc\nxyz\x1b[D\x0b\x1a");
        assert_eq!(chat.cursor, 6);
        chat.input(b"\x01\x19");
        assert_eq!(chat.cursor, 3);
        chat.input(b"\x1a");
        assert_eq!(chat.cursor, 6);
        assert_eq!(chat.draft, "abc\nxyz");
    }

    #[test]
    fn clear_undo_redo_preserves_cursor_and_attachments() {
        let mut chat = Chat::default();
        let data = "code\n".repeat(50);
        chat.input(format!("start\n\x1b[200~{data}\x1b[201~end\x1b[D").as_bytes());
        let pos = chat.cursor;
        assert!(chat.input(b"\x03"));
        assert!(chat.draft.is_empty());
        assert_eq!(chat.cursor, 0);
        chat.input(b"\x1a");
        assert_eq!(chat.prompt().text, format!("start\n{data}end"));
        assert_eq!(chat.cursor, pos);
        chat.input(b"\x19");
        assert!(chat.draft.is_empty());
        assert!(!chat.input(b"\x03"));
    }

    #[test]
    fn history_groups_typing_and_resets_on_submit_or_new_edits() {
        let mut chat = Chat::default();
        chat.input("hello world\x1a".as_bytes());
        assert_eq!(chat.draft, "hello ");
        chat.input(b"\x19\n\x1b[200~a\rb\x1b[201~\x1a");
        assert_eq!(chat.draft, "hello world\n");
        chat.input(b"\x1a");
        assert_eq!(chat.draft, "hello world");
        chat.input(b"!\x19");
        assert_eq!(chat.draft, "hello world!");
        chat.input(b"\r\x1a\x19");
        assert!(chat.draft.is_empty());
        assert_eq!(chat.messages.len(), 1);
    }

    #[test]
    fn history_shortcuts_from_extended_terminals() {
        for (clear, undo, redo) in [
            ("\x1b[99;133u", "\x1b[122;133u", "\x1b[122;134u"),
            ("\x1b[99;5u", "\x1b[122;5u", "\x1b[121;5u"),
            ("\x1b[27;5;99~", "\x1b[27;5;122~", "\x1b[27;6;90~"),
        ] {
            let mut chat = Chat::default();
            chat.input("界".as_bytes());
            for (seq, expected) in [(clear, ""), (undo, "界"), (redo, "")] {
                for b in seq.bytes() {
                    assert!(chat.input(&[b]));
                }
                assert_eq!(chat.draft, expected);
            }
        }
    }

    #[test]
    fn undo_redo_line_and_attachment_deletion() {
        let mut chat = Chat::default();
        let a = "first\n".repeat(31);
        let b = "second\n".repeat(31);
        chat.input(format!("\x1b[200~{a}\x1b[201~\n\x1b[200~{b}\x1b[201~").as_bytes());
        chat.input(b"\x1b[1;5H\x0b\x1a");
        assert_eq!(chat.prompt().text, format!("{a}\n{b}"));
        chat.input(b"\x19");
        assert_eq!(chat.prompt().text, b);
        chat.input(b"\x1b[3~\x1a\x1a");
        assert_eq!(chat.prompt().text, format!("{a}\n{b}"));
        chat.input(b"\x19\x19");
        assert!(chat.draft.is_empty());
    }
    #[test]
    fn ctrl_k_deletes_whole_logical_lines() {
        for key in ["\x0b", "\x1b[107;5u", "\x1b[107;197u", "\x1b[27;5;107~"] {
            let mut chat = Chat::default();
            chat.composer.width = 4;
            chat.input("one\n界long line\n\nlast\x1b[1;5H\x1b[B\x1b[C".as_bytes());
            for byte in key.bytes() {
                assert!(chat.input(&[byte]));
            }
            assert_eq!(chat.draft, "one\n\nlast");
            assert_eq!(chat.cursor, 4);
            chat.input(key.as_bytes());
            assert_eq!(chat.draft, "one\nlast");
            chat.input(key.as_bytes());
            assert_eq!(chat.draft, "one");
            assert_eq!(chat.cursor, 3);
            chat.input(key.as_bytes());
            chat.input(key.as_bytes());
            assert!(chat.draft.is_empty());
            assert!(chat.messages.is_empty());
        }
    }

    #[test]
    fn ctrl_k_removes_only_attachments_on_deleted_line() {
        let mut chat = Chat::default();
        let data = "x\n".repeat(31);
        chat.input(
            format!("old\x1b[200~{data}\x1b[201~\nkeep\x1b[200~{data}\x1b[201~\x1b[1;5H\x0b")
                .as_bytes(),
        );
        assert_eq!(chat.cursor, 0);
        assert_eq!(chat.prompt().text, format!("keep{data}"));
        assert_eq!(chat.attachments.len(), 1);
    }

    #[test]
    fn background_shortcuts_in_split_terminal_input() {
        use crate::team::ROOT_NAME;
        use std::time::{Duration, Instant};
        for key in [
            "\x02",
            "\x1bb",
            "\x1b[98;3u",
            "\x1b[98;5u",
            "\x1b[98:66;69:1u",
            "\x1b[27;3;98~",
            "\x1b[27;5;98~",
        ] {
            let mut chat = Chat::default();
            chat.input(b"word left");
            let commands = chat.command_registry.clone();
            let worker = std::thread::spawn(move || {
                commands.run(
                    ROOT_NAME,
                    "sleep 30",
                    std::path::Path::new("."),
                    false,
                    Some(5000),
                    Default::default(),
                )
            });
            let start = Instant::now();
            while !chat.command_registry.foreground(ROOT_NAME) {
                assert!(start.elapsed() < Duration::from_secs(3));
                std::thread::sleep(Duration::from_millis(5));
            }
            chat.input(b"\x1b[98;5:3u"); // Kitty release must not promote.
            assert!(chat.command_registry.foreground(ROOT_NAME));
            for byte in key.bytes() {
                assert!(chat.input(&[byte]));
            }
            let info = worker.join().unwrap().unwrap();
            chat.command_registry.shutdown();
            assert!(info.user_backgrounded, "{key:?}");
            assert_eq!(info.timeout_ms, Some(5000));
            assert_eq!(chat.cursor, chat.draft.len());
        }
    }

    #[test]
    fn word_shortcuts_in_split_terminal_input() {
        for (left, right) in [
            ("\x1b[1;5D", "\x1b[1;5C"),
            ("\x1b[1;3D", "\x1b[1;3C"),
            ("\x1b[1;197:2D", "\x1b[1;197:2C"),
            ("\x1b[57350;5u", "\x1b[57351;5u"),
            ("\x1bb", "\x1bf"),
            ("\x1b[98;3u", "\x1b[102;3u"),
        ] {
            let mut chat = Chat::default();
            chat.input("cafe\u{301}  \nnaïve".as_bytes());
            for (key, pos) in [
                (left, 9),
                (left, 0),
                (left, 0),
                (right, 6),
                (right, 15),
                (right, 15),
            ] {
                for b in key.bytes() {
                    assert!(chat.input(&[b]));
                }
                assert_eq!(chat.cursor, pos, "{key:?}");
            }
            chat.input(b"\x1b[1;5:3D\x1b[57350;5:3u");
            assert_eq!(chat.cursor, chat.draft.len());
        }
    }

    #[test]
    fn word_motion_keeps_paste_atomic() {
        let mut chat = Chat::default();
        chat.input(format!("foo_bar\x1b[200~{}\x1b[201~baz", "a\n".repeat(31)).as_bytes());
        chat.input(b"\x1b[1;5D\x1b[1;5D");
        assert_eq!(chat.cursor, 7);
        chat.input(b"\x1b[1;5D");
        assert_eq!(chat.cursor, 0);
        chat.input(b"\x1b[1;5C\x1b[1;5C!");
        assert_eq!(chat.draft, "foo_bar[#31 lines]!baz");
    }

    #[test]
    fn paste_at_inline_limits_remains_editable() {
        for text in ["a\n".repeat(30), "界".repeat(4000)] {
            let mut chat = Chat::default();
            chat.input(format!("\x1b[200~{text}\x1b[201~").as_bytes());
            assert_eq!(chat.draft, text);
            assert!(chat.attachments.is_empty());
        }
    }

    #[test]
    fn paste_does_not_submit() {
        for data in ["a\rb\rc", "a\rb", "a\r\nb\n", "界\r🦀"] {
            let input = format!("\x1b[200~{data}\x1b[201~");
            for size in 1..=input.len() {
                let mut chat = Chat::default();
                for bytes in input.as_bytes().chunks(size) {
                    assert!(chat.input(bytes));
                }
                assert!(chat.messages.is_empty(), "{:?}", chat.messages);
                assert_eq!(chat.draft, data.replace("\r\n", "\n").replace('\r', "\n"));
                chat.input(b"\r");
                assert_eq!(chat.messages.len(), 1);
            }
        }
    }

    #[test]
    fn paste_click_and_vertical_navigation_keep_label_intact() {
        let mut chat = Chat::default();
        chat.composer.width = 40;
        chat.composer.area = 1..3;
        chat.input(format!("\x1b[200~{}\x1b[201~\nabc\x1b[AX", "a\n".repeat(31)).as_bytes());
        assert_eq!(chat.draft, "X[#31 lines]\nabc");
        chat.input(b"\x1b[<0;8;2MY\x1b[C!");
        assert_eq!(chat.draft, "XY[#31 lines]!\nabc");
        assert_eq!(chat.prompt().text, format!("XY{}!\nabc", "a\n".repeat(31)));
    }

    #[test]
    fn paste_control_bytes_are_inert() {
        let mut chat = Chat::default();
        assert!(chat.input(b"\x1b[200~a\x03\x04\x1b[D\x7f\rb\x1b[201~!"));
        assert_eq!(chat.draft, "a[D\nb!");
        assert!(chat.messages.is_empty());
    }

    #[test]
    fn paste_attachments_follow_edits_and_expand_only_on_send() {
        let mut chat = Chat {
            status: Some("test".into()),
            ..Default::default()
        };
        let a = "\talpha\n".repeat(255);
        let b = "beta\n".repeat(255);
        chat.input(format!("X\x1b[200~{a}\x1b[201~\n\x1b[200~{b}\x1b[201~").as_bytes());
        assert_eq!(chat.draft, "X[#255 lines]\n[#255 lines]");
        chat.input(b"\x1b[D\x7f\x1b[D!\x1b[C\n");
        assert_eq!(chat.draft, "X![#255 lines]\n[#255 lines]");
        chat.input(b"\x1b[1;5H[#255 lines]\r");
        assert_eq!(
            chat.submission.unwrap().text,
            format!("[#255 lines]X!{a}\n{b}")
        );
        assert_eq!(
            chat.messages[0].1,
            "[#255 lines]X![#255 lines]\n[#255 lines]"
        );
    }

    #[test]
    fn paste_delete_and_backspace_remove_whole_attachments() {
        let mut chat = Chat::default();
        let data = format!("\x1b[200~{}\x1b[201~", "x".repeat(4001));
        chat.input(data.repeat(2).as_bytes());
        assert_eq!(chat.draft, "[#1 line][#1 line]");
        chat.input(b"\x7f");
        assert_eq!(chat.draft, "[#1 line]");
        chat.input(b"\x1b[1;5H\x1b[3~");
        assert!(chat.draft.is_empty());
    }
    #[test]
    fn background_replies_can_split_at_any_byte_without_editing_the_draft() {
        for (reply, color) in [
            ("\x1b]11;rgb:ffff/8080/0000\x1b\\", Some([255, 128, 0])),
            ("\x1b]11;rgb:12/34/56\x07", Some([18, 52, 86])),
            ("\x1b]11;rgb:0/fff/f\x07", Some([0, 255, 255])),
            ("\x1b]11;rgb:xyz/00/00\x07", None),
        ] {
            let mut chat = Chat::default();
            for byte in format!("a{reply}b").bytes() {
                assert!(chat.input(&[byte]));
            }
            assert_eq!(chat.background, color);
            assert_eq!(chat.draft, "ab");
            assert!(chat.idle_input());
        }
    }

    #[test]
    fn osc_background_and_accent_replies_parse_concatenated_and_split() {
        assert_eq!(
            parse_osc_rgb(b"\x1b]11;rgb:1818/1818/1818", b"\x1b]11;rgb:"),
            Some([24, 24, 24])
        );
        assert_eq!(
            parse_osc_rgb(b"\x1b]4;3;rgb:f0f0/c6c6/7474", b"\x1b]4;3;rgb:"),
            Some([240, 198, 116])
        );
        assert_eq!(
            parse_osc_rgb(b"\x1b]4;2;rgb:f0f0/c6c6/7474", b"\x1b]4;3;rgb:"),
            None
        );
        assert_eq!(parse_osc_rgb(b"\x1b]4;3;rgb:f0/c6", b"\x1b]4;3;rgb:"), None);
        assert_eq!(
            parse_osc_rgb(b"\x1b]4;3;rgb:f0/c6/74/00", b"\x1b]4;3;rgb:"),
            None
        );
        assert_eq!(
            parse_osc_rgb(b"\x1b]4;3;rgb:zzzz/00/00", b"\x1b]4;3;rgb:"),
            None
        );

        let pairs = [
            (
                b"\x1b]11;rgb:1818/1818/1818\x1b\\\x1b]4;3;rgb:f0f0/c6c6/7474\x1b\\".as_slice(),
                Some([24, 24, 24]),
                Some([240, 198, 116]),
            ),
            (
                b"\x1b]11;rgb:f5/f5/f5\x07\x1b]4;3;rgb:a0/60/10\x07".as_slice(),
                Some([245, 245, 245]),
                Some([160, 96, 16]),
            ),
            (
                b"\x1b]4;3;rgb:f/c/7\x1b\\\x1b]11;rgb:1000/2000/3000\x07".as_slice(),
                Some([15, 31, 47]),
                Some([255, 204, 119]),
            ),
        ];
        for (payload, expected_bg, expected_accent) in pairs {
            // Concatenated in a single read surrounded by typed characters.
            let mut single = Chat::default();
            let mut combined = Vec::with_capacity(payload.len() + 2);
            combined.push(b'x');
            combined.extend_from_slice(payload);
            combined.push(b'y');
            assert!(single.input(&combined));
            assert_eq!(single.background, expected_bg);
            assert_eq!(single.accent, expected_accent);
            assert_eq!(single.draft, "xy");

            // Split byte-by-byte across reads, then followed by an invalid reply.
            let mut split = Chat::default();
            for &byte in &combined {
                assert!(split.input(&[byte]));
            }
            assert!(split.input(b"\x1b]4;3;rgb:bad\x07\x1b]11;rgb:12345/0/0\x1b\\"));
            assert_eq!(split.background, expected_bg);
            assert_eq!(split.accent, expected_accent);
            assert_eq!(split.draft, "xy");
            assert!(split.idle_input());
        }
    }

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
    fn shift_space_inserts_one_space() {
        for seq in [
            " ",
            "\x1b[32u",
            "\x1b[32;2u",
            "\x1b[32;130:2u",
            "\x1b[27;2;32~",
        ] {
            let mut chat = Chat::default();
            chat.input(b"A");
            for byte in seq.bytes() {
                assert!(chat.input(&[byte]));
            }
            chat.input(b"\x1b[32;2:3u\x1b[32;5uB");
            assert_eq!(chat.draft, "A B", "{seq:?}");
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

    fn wizard_chat() -> Chat {
        let mut chat = Chat {
            status: Some("test".into()),
            config_path: PathBuf::from("/tmp/nexi-config.toml"),
            ..Chat::default()
        };
        chat.messages.push(('●', "existing history".into()));
        chat
    }

    #[test]
    fn provider_command_opens_wizard_and_esc_restores_the_draft() {
        let mut chat = wizard_chat();
        chat.input(b"/provider");
        assert_eq!(chat.cursor, "/provider".len());
        assert!(chat.input(b"\r"), "opening the wizard never quits");
        assert!(
            chat.composer_panel.is_some(),
            "enter on /provider opens the wizard"
        );
        assert!(chat.messages.len() == 1, "no message is pushed");
        assert_eq!(chat.messages[0].1, "existing history");
        assert!(chat.draft.is_empty(), "the composer is cleared while open");
        assert_eq!(chat.stash.as_deref(), Some("/provider"));
        assert!(chat.submission.is_none(), "nothing is sent to the model");
        assert!(chat.input(b"\x1b"), "lone esc stays buffered until timeout");
        assert!(chat.escape_pending());
        assert!(chat.composer_panel.is_some());
        assert!(chat.expire_escape(), "esc closes once the timeout expires");
        assert!(chat.composer_panel.is_none());
        assert_eq!(chat.draft, "/provider", "draft restored verbatim");
        assert_eq!(chat.cursor, chat.draft.len(), "cursor at the end");
        assert_eq!(chat.messages.len(), 1, "history stayed untouched");
        assert!(chat.stash.is_none());
    }

    #[test]
    fn unknown_slash_command_pushes_exactly_one_system_line() {
        let mut chat = wizard_chat();
        chat.input(b"/foo bar");
        assert!(chat.input(b"\r"));
        assert!(
            chat.composer_panel.is_none(),
            "unknown commands never open the wizard"
        );
        assert_eq!(chat.messages.len(), 2);
        assert_eq!(chat.messages[1], ('!', "Unknown command: /foo".to_owned()));
        assert!(chat.draft.is_empty());
        assert!(chat.submission.is_none());
    }

    #[test]
    fn wizard_swallows_enter_and_text_and_never_quits() {
        let mut chat = wizard_chat();
        chat.input(b"/provider\r");
        assert!(chat.composer_panel.is_some());
        let history = chat.messages.clone();
        assert!(chat.input(b"\r"), "enter inside the wizard never quits");
        assert_eq!(chat.messages, history, "enter never appends a message");
        assert!(chat.input(b"typed text"));
        assert!(
            chat.draft.is_empty(),
            "printable text never lands in the draft"
        );
        assert!(chat.input(&[4]), "ctrl+d inside the wizard never quits");
        assert!(
            chat.composer_panel.is_some(),
            "ctrl+d only clears a wizard selection"
        );
        assert!(chat.input(&[3]), "ctrl+c on empty wizard input closes it");
        assert!(chat.composer_panel.is_none());
        assert_eq!(chat.draft, "/provider", "the stashed draft comes back");
        assert_eq!(chat.messages, history);
    }

    #[test]
    fn tick_polls_only_while_the_wizard_is_open() {
        let mut chat = wizard_chat();
        assert!(!chat.tick(), "nothing to poll without a wizard");
        chat.input(b"/provider\r");
        let config = chat.config.clone();
        assert!(!chat.tick(), "the root menu has no asynchronous work");
        assert!(
            chat.composer_panel.is_some(),
            "tick never closes the wizard"
        );
        assert_eq!(chat.config, config, "config is only replaced by a save");
        // `take_saved` is only reachable through the provider flow's save step
        // (B4); `Wizard` exposes no way to fake a saved config from here.
    }

    #[test]
    fn saving_through_the_wizard_applies_the_config_without_tick() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let mut chat = Chat {
            status: Some("test".into()),
            config_path: path.clone(),
            ..Chat::default()
        };
        chat.input(b"/provider");
        assert!(chat.input(b"\r"), "opening the wizard never quits");
        assert!(chat.composer_panel.is_some());

        // Add flow: protocol -> name -> URL -> API key -> add manually -> review.
        for bytes in [
            &b"\r"[..],                        // Add provider
            b"\r",                             // OpenAI Chat Completions
            b"OpenRouter\r",                   // name
            b"https://openrouter.ai/api/v1\r", // base URL
            b"\r",                             // API key
            b"sk-test-123\r",                  // secret entry
            b"\x1b[B",                         // Add manually
            b"\r",                             // open the id input
            b"gpt-4.1\r",                      // add the ids
            b"\r",                             // continue to review
        ] {
            assert!(chat.input(bytes), "wizard stays open for {bytes:?}");
            assert!(chat.composer_panel.is_some());
        }

        // `main` polls before each read, so the save and the close arrive in
        // the same call; the saved config must be applied right there.
        assert!(!chat.tick(), "nothing is saved before the review page");
        assert!(chat.input(b"\r"), "Save provider never quits the app");
        assert!(chat.composer_panel.is_none(), "saving closes the wizard");
        assert_eq!(chat.draft, "/provider", "the stashed draft comes back");

        assert!(
            chat.config.providers.contains_key("openrouter"),
            "live config: {:?}",
            chat.config.providers.keys().collect::<Vec<_>>()
        );
        assert_eq!(chat.config.default_model, "openrouter/gpt-4.1");
        assert_eq!(
            chat.config.providers["openrouter"].models,
            ["gpt-4.1".to_owned()]
        );
        let disk = Config::load(&path)
            .unwrap()
            .expect("config written on save");
        assert_eq!(disk, chat.config, "on-disk TOML matches the live config");
    }

    #[test]
    fn a_manage_edit_that_does_not_close_the_wizard_is_applied_by_tick() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let mut config = Config::default();
        config.providers.insert(
            "acme".to_owned(),
            crate::config::Provider {
                name: Some("Acme".to_owned()),
                api: crate::llm::Api::ChatCompletions,
                base_url: "https://example.com/v1".to_owned(),
                api_key: Some("sk-test-123".to_owned()),
                api_key_env: None,
                models: vec!["m1".to_owned()],
                headers: BTreeMap::new(),
                settings: BTreeMap::new(),
            },
        );
        config.save(&path).unwrap();
        let mut chat = Chat {
            status: Some("test".into()),
            config_path: path.clone(),
            config: config.clone(),
            ..Chat::default()
        };
        chat.input(b"/provider\r");
        // Manage -> the only provider -> Name.
        chat.input(b"\x1b[B\r"); // Manage
        assert!(chat.composer_panel.is_some());
        chat.input(b"\r"); // open the provider detail
        chat.input(b"\r"); // open the Name editor
        chat.input(b"\x03"); // clear the field
        chat.input(b"Renamed\r"); // commit; the wizard stays open
        assert!(
            chat.composer_panel.is_some(),
            "a manage edit keeps the wizard open"
        );
        assert!(chat.tick(), "the pending save is drained by tick");
        assert_eq!(
            chat.config.providers["acme"].name.as_deref(),
            Some("Renamed")
        );
        assert!(chat.composer_panel.is_some());
    }

    #[test]
    fn notification_policy_respects_focus_and_cancellation() {
        let mut chat = Chat {
            waiting: true,
            ..Chat::default()
        };
        assert!(!chat.should_notify());
        chat.config.notifications = crate::config::Notifications::Always;
        assert!(chat.should_notify());
        chat.config.notifications = crate::config::Notifications::Unfocused;
        chat.input(b"\x1b[O");
        assert!(chat.should_notify());
        chat.config.notifications = crate::config::Notifications::Off;
        assert!(!chat.should_notify());
        chat.config.notifications = crate::config::Notifications::Always;
        chat.stopping = true;
        assert!(!chat.should_notify());
    }

    #[test]
    fn focus_reports_do_not_edit_the_draft_or_dismiss_panels() {
        let mut chat = wizard_chat();
        chat.input(b"ab\x1b[");
        chat.input(b"Ocd");
        assert!(chat.unfocused);
        assert_eq!(chat.draft, "abcd");
        chat.input(b"\x1b[200~\x1b[I\x1b[201~");
        assert!(chat.unfocused);
        chat.input(b"\x1b[I\x03");
        assert!(!chat.unfocused);
        chat.input(b"/provider\r");
        chat.input(b"\x1b[");
        chat.input(b"O");
        assert!(chat.unfocused);
        chat.input(b"\x1b[I");
        assert!(!chat.unfocused);
        assert!(chat.composer_panel.is_some());
    }

    #[test]
    fn split_escape_sequence_does_not_close_composer_panel() {
        let mut chat = wizard_chat();
        chat.input(b"/provider\r");
        assert!(chat.composer_panel.is_some());
        // Deliver ESC and `[B` in separate reads (as happens over SSH/tmux).
        assert!(chat.input(b"\x1b"));
        assert!(chat.escape_pending());
        assert!(chat.composer_panel.is_some());
        assert!(chat.input(b"[B"));
        assert!(!chat.escape_pending());
        assert!(chat.composer_panel.is_some());
        // Kitty CSI-u Escape closes immediately without waiting for timeout.
        assert!(chat.input(b"\x1b[27u"));
        assert!(chat.composer_panel.is_none());
    }

    #[test]
    fn config_command_opens_while_waiting_clears_draft_and_wires_live_prefs() {
        let dir = tempfile::tempdir().unwrap();
        let mut chat = Chat {
            status: Some("test".into()),
            waiting: true,
            config_path: dir.path().join("config.toml"),
            ..Chat::default()
        };

        // Allowed while waiting, without cancelling the active turn.
        assert!(chat.input(b"/config\r"));
        assert!(chat.composer_panel.is_some());
        assert!(chat.waiting && !chat.stop_requested);
        assert!(chat.draft.is_empty());

        // Scroll lines (index 2) -> 7: defaults start empty, so Enter + 7 + Enter saves
        // immediately without backspacing or triggering a client reconfigure.
        assert!(chat.input(b"\x1b[B\x1b[B\r7\r"));
        assert_eq!(chat.config.scroll_lines, 7);
        assert!(chat.take_config_change().is_none());

        // Paste collapse lines (index 3) -> 0: disables line-count check, no reconfigure.
        assert!(chat.input(b"\x1b[B\r0\r"));
        assert_eq!(chat.config.paste_collapse_lines, 0);
        assert!(chat.take_config_change().is_none());

        // Notifications apply to the current turn without rebuilding the client.
        assert!(chat.input(b"\x1b[B "));
        assert!(chat.should_notify());
        assert!(chat.take_config_change().is_none());

        // Request timeout (index 5) -> 45: triggers client reconfigure.
        assert!(chat.input(b"\x1b[B\r45\r"));
        assert_eq!(chat.config.request_timeout_secs, 45);
        assert!(chat.take_config_change().is_some());

        // Esc closes `/config`, clears draft (does not restore "/config"), and
        // does not stop the running turn.
        assert!(chat.input(b"\x1b"));
        assert!(chat.escape_pending());
        assert!(chat.expire_escape());
        assert!(chat.composer_panel.is_none());
        assert!(chat.draft.is_empty() && chat.cursor == 0);
        assert!(!chat.stop_requested);

        // Mouse wheel honors updated `scroll_lines = 7`.
        chat.scroll.clear();
        assert!(chat.input(b"\x1b[<65;1;1M\x1b[<64;1;1M"));
        assert_eq!(
            chat.scroll,
            vec![
                Scroll::Wheel {
                    col: 1,
                    row: 0,
                    delta: 7
                },
                Scroll::Wheel {
                    col: 1,
                    row: 0,
                    delta: -7
                },
            ]
        );

        // `paste_collapse_lines = 0` keeps 50 short lines inline, while >4000
        // chars still collapses.
        chat.waiting = false;
        let many_lines = "a\n".repeat(50);
        chat.insert_paste(many_lines.clone().into_bytes());
        assert_eq!(chat.draft, many_lines);
        chat.draft.clear();
        chat.cursor = 0;
        chat.insert_paste("x".repeat(4001).into_bytes());
        assert_eq!(chat.draft, "[#1 line]");

        // Ctrl+D inside `/config` exits cleanly.
        assert!(chat.input(b"\x03/config\r"));
        assert!(chat.composer_panel.is_some());
        assert!(!chat.input(&[4]));

        // Opening `/config` forwards the active model's effective context window.
        let config: Config = toml::from_str(
            r#"
default_model = "p/m"
[providers.p]
api = "responses"
base_url = "https://example.com/v1"
models = [{ id = "m", context_window = 200000 }]
"#,
        )
        .unwrap();
        let mut with_model = Chat {
            config,
            config_path: dir.path().join("model.toml"),
            ..Chat::default()
        };
        assert!(with_model.input(b"/config\r"));
        let rendered = with_model
            .composer_panel
            .as_ref()
            .unwrap()
            .lines(100)
            .join("\n");
        assert!(rendered.contains("150,000 tokens"), "{rendered}");
        assert!(rendered.contains("200k model"), "{rendered}");

        // `/config <query>` opens pre-filtered (including while waiting) in browse mode,
        // so Enter edits the matched setting, 1st Esc clears the filter, 2nd Esc closes
        // and leaves the draft empty.
        let mut filtered = Chat {
            status: Some("test".into()),
            waiting: true,
            config_path: dir.path().join("filtered.toml"),
            ..Chat::default()
        };
        assert!(filtered.input(b"/config rto\r"));
        assert!(filtered.composer_panel.is_some());
        assert!(filtered.draft.is_empty());
        let text = filtered
            .composer_panel
            .as_ref()
            .unwrap()
            .lines(76)
            .join("\n");
        assert!(text.contains("/ rto") && text.contains("Request timeout"));
        assert!(!text.contains("Scroll lines"));
        assert!(
            !text.contains('█'),
            "opens in browse mode without search caret"
        );
        assert!(filtered.input(b"\r90\r"));
        assert_eq!(filtered.config.request_timeout_secs, 90);
        // 1st Esc clears filter (panel stays open); 2nd Esc closes and clears draft.
        assert!(filtered.input(b"\x1b"));
        assert!(filtered.expire_escape());
        assert!(filtered.composer_panel.is_some());
        assert!(
            filtered
                .composer_panel
                .as_ref()
                .unwrap()
                .lines(76)
                .join("\n")
                .contains("Scroll lines")
        );
        assert!(filtered.input(b"\x1b"));
        assert!(filtered.expire_escape());
        assert!(filtered.composer_panel.is_none());
        assert!(filtered.draft.is_empty() && filtered.cursor == 0);
    }

    #[test]
    fn mail_progress_updates_wait_agent_and_appends_received() {
        use crate::llm::Progress;

        let mut chat = Chat {
            status: Some("test".into()),
            waiting: true,
            ..Default::default()
        };

        // wait_agent updates in place to receive_mail on arrival without bumping failures.
        chat.progress(Progress::Started {
            edit_ops: None,
            name: "wait_agent".into(),
            target: "team".into(),
        });
        assert!(chat.activities[&0].actions[0].at_ms.is_some());
        chat.activities.get_mut(&0).unwrap().actions[0].at_ms = None;
        chat.progress(Progress::Finished {
            error: None,
            name: Some("receive_mail"),
            target: Some("supervisor/rani (failed)".into()),
        });
        let group = &chat.activities[&0];
        assert_eq!(group.actions.len(), 1);
        assert_eq!(group.failures, 0);
        assert_eq!(group.actions[0].name, "receive_mail");
        assert_eq!(group.actions[0].target, "supervisor/rani (failed)");
        assert!(group.actions[0].state == ActionState::Succeeded);
        assert!(group.actions[0].at_ms.is_some());

        // Finished never mutates an already-Succeeded action in place.
        chat.progress(Progress::Finished {
            error: None,
            name: Some("receive_mail"),
            target: Some("should-not-overwrite".into()),
        });
        assert_eq!(
            chat.activities[&0].actions[0].target,
            "supervisor/rani (failed)"
        );

        // Empty wait_agent updates target to "team · no updates".
        chat.progress(Progress::Started {
            edit_ops: None,
            name: "wait_agent".into(),
            target: "team".into(),
        });
        chat.progress(Progress::Finished {
            error: None,
            name: None,
            target: Some("team · no updates".into()),
        });
        let group = &chat.activities[&0];
        assert_eq!(group.actions.len(), 2);
        assert_eq!(group.actions[1].name, "wait_agent");
        assert_eq!(group.actions[1].target, "team · no updates");
        assert!(group.actions[1].state == ActionState::Succeeded);

        // Blank/control target on Finished falls back to "team".
        chat.progress(Progress::Started {
            edit_ops: None,
            name: "wait_agent".into(),
            target: "team".into(),
        });
        chat.progress(Progress::Finished {
            error: None,
            name: Some("receive_mail"),
            target: Some("  \t\r\n\x07 ".into()),
        });
        assert_eq!(chat.activities[&0].actions[2].name, "receive_mail");
        assert_eq!(chat.activities[&0].actions[2].target, "team");

        // Progress::Received appends to trailing activity group, strips ANSI/control chars,
        // and falls back to "team" when empty.
        chat.progress(Progress::Received("supervisor/a\n\t\x07\x1b[31m".into()));
        let sanitized = &chat.activities[&0].actions[3];
        assert_eq!(sanitized.name, "receive_mail");
        assert!(sanitized.state == ActionState::Succeeded);
        assert_eq!(sanitized.target, "supervisor/a");

        chat.progress(Progress::Received("   \n\x00".into()));
        assert_eq!(chat.activities[&0].actions[4].target, "team");
        chat.progress(Progress::Received("\x1b[2J\x1b]0;title\x07".into()));
        assert_eq!(chat.activities[&0].actions[5].target, "team");
        chat.progress(Progress::Completed("\x1b[2J\x1b]0;title\x07".into()));
        assert_eq!(chat.activities[&0].actions[6].name, "complete_agent");
        assert_eq!(chat.activities[&0].actions[6].target, "team");
        assert_eq!(chat.messages.len(), 1);

        // Streaming followed directly by Received clears streaming and opens a new group.
        chat.append_delta("partial");
        assert!(chat.streaming.is_some());
        chat.progress(Progress::Received("supervisor/b".into()));
        assert!(chat.streaming.is_none());
        assert_eq!(chat.messages.len(), 3);
        assert_eq!(chat.messages[2].0, '◆');
        assert_eq!(chat.activities[&2].actions.len(), 1);
        assert_eq!(chat.activities[&2].actions[0].target, "supervisor/b");

        // Commentary followed by Received preserves the streamed reply and opens a new group.
        chat.append_delta("intermediate");
        assert_eq!(chat.messages.len(), 4);
        chat.progress(Progress::Commentary("intermediate".into()));
        chat.progress(Progress::Received("supervisor/c".into()));
        assert!(chat.streaming.is_none());
        assert_eq!(chat.messages[3], ('●', "intermediate".into()));
        assert_eq!(chat.messages[4].0, '◆');
        assert_eq!(chat.activities[&2].actions.len(), 1);
        assert_eq!(chat.activities[&4].actions.len(), 1);
        assert_eq!(chat.activities[&4].actions[0].target, "supervisor/c");

        // After a user message, Retrying still pops a failed partial stream.
        chat.messages.push(('›', "next".into()));
        chat.append_delta("failed-partial");
        chat.progress(Progress::Retrying("retry".into()));
        chat.progress(Progress::Received("supervisor/d".into()));
        assert!(
            chat.messages
                .iter()
                .all(|(_, text)| text != "failed-partial")
        );
        assert_eq!(chat.messages.last().map(|(m, _)| *m), Some('◆'));
        let last_id = chat.messages.len() - 1;
        assert_eq!(chat.activities[&last_id].actions[0].target, "supervisor/d");

        // wait_agent completion and Progress::Completed use complete_agent without failing.
        chat.progress(Progress::Started {
            edit_ops: None,
            name: "wait_agent".into(),
            target: "team".into(),
        });
        chat.progress(Progress::Finished {
            error: None,
            name: Some("complete_agent"),
            target: Some("supervisor/rani".into()),
        });
        assert_eq!(chat.activities[&last_id].actions[1].name, "complete_agent");
        assert_eq!(
            chat.activities[&last_id].actions[1].target,
            "supervisor/rani"
        );
        assert!(chat.activities[&last_id].actions[1].state == ActionState::Succeeded);
        assert_eq!(chat.activities[&last_id].failures, 0);

        chat.append_delta("still-waiting");
        chat.progress(Progress::Commentary("still-waiting".into()));
        chat.progress(Progress::Completed("supervisor/bima".into()));
        assert!(chat.streaming.is_none());
        let commentary_id = last_id + 1;
        let completed_group_id = last_id + 2;
        assert_eq!(chat.messages[commentary_id], ('●', "still-waiting".into()));
        assert_eq!(chat.messages[completed_group_id].0, '◆');
        assert_eq!(
            chat.activities[&completed_group_id].actions[0].name,
            "complete_agent"
        );
        assert_eq!(
            chat.activities[&completed_group_id].actions[0].target,
            "supervisor/bima"
        );
        assert!(chat.activities[&completed_group_id].actions[0].state == ActionState::Succeeded);
    }

    #[test]
    fn pending_streaming_calls_sanitize_replace_waiting_and_clear_on_transitions() {
        use crate::llm::{Progress, StreamingCall};

        let sample = |target: &str, bytes| StreamingCall {
            index: 0,
            name: "wr\x1b[31mite\n".into(),
            name_ready: true,
            target: target.into(),
            bytes,
        };
        let mut chat = Chat {
            waiting: true,
            ..Default::default()
        };
        assert!(chat.is_waiting_row() && chat.is_thinking() && chat.has_animated_indicator());

        chat.progress(Progress::Calling(vec![sample(
            "  src/app.rs\x1b[2J\nignored  ",
            512,
        )]));
        assert_eq!(chat.pending_epoch, 1);
        assert_eq!(chat.messages.len(), 0);
        assert!(chat.activities.is_empty());
        assert_eq!(chat.pending_calls.len(), 1);
        assert_eq!(chat.pending_calls[0].name, "write ");
        assert_eq!(chat.pending_calls[0].target, "src/app.rs …");
        assert!(!chat.is_waiting_row() && !chat.is_thinking() && chat.has_animated_indicator());

        // Identical sanitized snapshot does not bump pending_epoch.
        chat.progress(Progress::Calling(vec![sample("src/app.rs\nignored", 512)]));
        assert_eq!(chat.pending_epoch, 1);

        // Keeps has_animated_indicator true even while assistant text is streaming.
        chat.append_delta("Applying...");
        assert!(chat.streaming.is_some());
        assert!(chat.has_animated_indicator());

        // Preserved across Commentary so Thinking… does not flash before Started.
        chat.progress(Progress::Commentary("Applying...".into()));
        assert!(chat.streaming.is_none());
        assert_eq!(chat.pending_calls.len(), 1);
        assert!(!chat.is_waiting_row());

        let exec_call = |index, target: &str| StreamingCall {
            index,
            name: "exec".into(),
            name_ready: true,
            target: target.into(),
            bytes: 16,
        };

        // Started pops pending_calls one by one while Finished retains queued calls
        // so later entries stay visible in place without flashing Thinking….
        chat.progress(Progress::Calling(vec![
            exec_call(0, "echo one"),
            exec_call(1, "echo two"),
        ]));
        let epoch = chat.pending_epoch;
        chat.progress(Progress::Started {
            edit_ops: None,
            name: "exec".into(),
            target: "echo one".into(),
        });
        assert_eq!(chat.pending_calls.len(), 1);
        assert_eq!(chat.pending_calls[0].target, "echo two");
        assert_eq!(chat.pending_epoch, epoch + 1);
        assert!(!chat.is_waiting_row());

        chat.progress(Progress::Finished {
            error: None,
            name: None,
            target: None,
        });
        assert_eq!(chat.pending_calls.len(), 1);
        assert_eq!(chat.pending_calls[0].target, "echo two");
        assert_eq!(chat.pending_epoch, epoch + 1);
        assert!(!chat.is_waiting_row());

        chat.progress(Progress::Started {
            edit_ops: None,
            name: "exec".into(),
            target: "echo two".into(),
        });
        assert!(chat.pending_calls.is_empty());
        assert_eq!(chat.pending_epoch, epoch + 2);
        chat.progress(Progress::Started {
            edit_ops: None,
            name: "exec".into(),
            target: "echo three".into(),
        });
        assert_eq!(chat.pending_epoch, epoch + 2);

        // Every clearing transition wipes all remaining pending_calls and bumps epoch once.
        for event in [
            Progress::Retrying("retry".into()),
            Progress::Steered {
                reply: None,
                ids: vec![],
            },
            Progress::Received("worker".into()),
            Progress::Completed("worker".into()),
        ] {
            chat.progress(Progress::Calling(vec![
                exec_call(0, "ls"),
                exec_call(1, "pwd"),
            ]));
            let epoch = chat.pending_epoch;
            chat.progress(event);
            assert!(chat.pending_calls.is_empty());
            assert_eq!(chat.pending_epoch, epoch + 1);
        }

        // Clearing when already empty does not bump pending_epoch.
        let epoch = chat.pending_epoch;
        chat.progress(Progress::Retrying("retry".into()));
        assert_eq!(chat.pending_epoch, epoch);

        // detach_turn (via finish) also clears pending_calls.
        chat.progress(Progress::Calling(vec![exec_call(0, "ls")]));
        let epoch = chat.pending_epoch;
        chat.finish(Err(anyhow::anyhow!("Stopped")));
        assert!(chat.pending_calls.is_empty());
        assert_eq!(chat.pending_epoch, epoch + 1);

        // Calling trims trailing whitespace on streaming text and drops whitespace-only tails;
        // Commentary preserves the trimmed text while Retrying discards a failed partial tail.
        let mut trimmed = Chat {
            waiting: true,
            ..Default::default()
        };
        trimmed.messages.push(('›', "hi".into()));
        trimmed.append_delta("I'll inspect...\n\n");
        trimmed.progress(Progress::Calling(vec![exec_call(0, "ls")]));
        assert_eq!(trimmed.streaming, Some(1));
        assert_eq!(trimmed.messages[1], ('●', "I'll inspect...".into()));
        trimmed.progress(Progress::Commentary("I'll inspect...\n\n".into()));
        assert_eq!(trimmed.messages[1], ('●', "I'll inspect...".into()));
        assert!(trimmed.streaming.is_none());

        trimmed.append_delta("  \n\n");
        trimmed.progress(Progress::Calling(vec![exec_call(0, "ls")]));
        assert_eq!(trimmed.messages.len(), 2);
        assert_eq!(trimmed.messages[0], ('›', "hi".into()));
        assert_eq!(trimmed.messages[1], ('●', "I'll inspect...".into()));
        assert!(trimmed.streaming.is_none());
        assert_eq!(trimmed.pending_calls.len(), 1);
        trimmed.progress(Progress::Retrying("retry".into()));
        assert_eq!(trimmed.messages.len(), 2);
        assert!(trimmed.pending_calls.is_empty());
    }

    #[test]
    fn streaming_text_indicator_pauses_for_retry_compaction_calls_and_activity() {
        use crate::llm::{Progress, StreamingCall};

        let mut chat = Chat {
            waiting: true,
            ..Default::default()
        };
        // Waiting without assistant text is Thinking…, not streaming text.
        assert!(!chat.is_streaming_text());

        chat.append_delta("partial");
        assert!(chat.is_streaming_text() && chat.has_animated_indicator());

        // A retry or a compaction owns the row instead of the streaming text.
        chat.retry = Some("Retrying (1/3)".into());
        assert!(!chat.is_streaming_text() && !chat.has_animated_indicator());
        chat.retry = None;
        chat.compacting = true;
        assert!(!chat.is_streaming_text() && chat.has_animated_indicator());
        chat.compacting = false;

        // Queued calls take over too, and a started call hands over to the action row.
        chat.pending_calls.push(StreamingCall {
            index: 0,
            name: "read".into(),
            name_ready: true,
            target: "src/main.rs".into(),
            bytes: 1,
        });
        assert!(!chat.is_streaming_text() && chat.has_animated_indicator());
        chat.progress(Progress::Started {
            edit_ops: None,
            name: "read".into(),
            target: "src/main.rs".into(),
        });
        assert!(chat.pending_calls.is_empty() && chat.has_running_tool());
        assert!(!chat.is_streaming_text() && chat.has_animated_indicator());
        chat.progress(Progress::Finished {
            error: None,
            name: None,
            target: None,
        });
        // The finished turn stops waiting, which clears the indicator again.
        chat.waiting = false;
        assert!(!chat.is_streaming_text() && !chat.has_animated_indicator());
    }

    #[test]
    fn edit_diffs_persist_and_reload_within_the_memory_budget() {
        use crate::llm::Progress;
        let temp = tempfile::tempdir().unwrap();
        let dir = SessionDir::pending(temp.path(), chrono::Local::now().date_naive());
        let mut chat = Chat {
            directory: Some(dir.clone()),
            ..Default::default()
        };
        chat.messages.push(('›', "hi".into()));
        let start = |name: &str| Progress::Started {
            edit_ops: None,
            name: name.into(),
            target: "a.txt".into(),
        };
        chat.progress(start("read"));
        chat.progress(Progress::EditDiff("ignored".into()));
        assert!(chat.activities[&1].actions[0].diff.is_none());
        let finish = || Progress::Finished {
            error: None,
            name: None,
            target: None,
        };
        chat.progress(finish());
        chat.progress(start("edit_memory"));
        chat.progress(Progress::EditDiff("memory diff".into()));
        assert_eq!(
            chat.activities[&1].actions[1].diff.as_deref(),
            Some("memory diff")
        );
        chat.progress(finish());
        for n in 0..=MAX_RETAINED_EDIT_DIFFS {
            chat.progress(start("edit"));
            chat.progress(Progress::EditDiff(format!("private diff {n}")));
            chat.progress(finish());
        }
        chat.save_chat().unwrap();
        let journal = std::fs::read_to_string(dir.path().join("chat.jsonl")).unwrap();
        assert!(journal.contains("private diff 0"));
        assert!(journal.contains(&format!("private diff {MAX_RETAINED_EDIT_DIFFS}")));
        chat.restore_chat(dir.clone()).unwrap();
        assert_eq!(
            chat.activities[&1].actions[1].diff.as_deref(),
            Some("memory diff")
        );
        // A newer row turns the first one into history, so its diffs leave memory.
        chat.messages.push(('›', "next".into()));
        chat.progress(start("edit"));
        chat.progress(Progress::EditDiff("fresh diff".into()));
        chat.progress(finish());
        let actions = &chat.activities[&1].actions;
        assert!(actions[1].diff.is_none());
        assert!(actions[2].diff.is_none());
        assert!(actions[3].diff.is_none());
        assert_eq!(actions[4].diff.as_deref(), Some("private diff 2"));
        assert_eq!(chat.edit_diffs.len(), MAX_RETAINED_EDIT_DIFFS);
        assert_eq!(
            chat.activities[&3].actions[0].diff.as_deref(),
            Some("fresh diff")
        );
        // Eviction only drops memory: the journal still holds the trimmed diff.
        chat.save_chat().unwrap();
        let journal = std::fs::read_to_string(dir.path().join("chat.jsonl")).unwrap();
        assert!(journal.contains("private diff 0"));
        let mut reloaded = Chat::default();
        reloaded.restore_chat(dir).unwrap();
        assert_eq!(
            reloaded.activities[&1].actions[4].diff.as_deref(),
            Some("private diff 2")
        );
    }
    #[test]
    fn mcp_detail_attaches_without_dirtying_journal_or_serializing() {
        use crate::llm::Progress;
        let temp = tempfile::tempdir().unwrap();
        let dir = SessionDir::pending(temp.path(), chrono::Local::now().date_naive());
        let mut chat = Chat {
            directory: Some(dir.clone()),
            ..Default::default()
        };
        chat.messages.push(('›', "hi".into()));
        chat.progress(Progress::Started {
            edit_ops: None,
            name: "toolbox".into(),
            target: "run docs/lookup".into(),
        });
        chat.save_chat().unwrap();
        let journal = dir.path().join("chat.jsonl");
        let meta = dir.path().join("metadata.json");
        let before = std::fs::read(&journal).unwrap();
        assert!(!meta.exists());

        let detail = crate::llm::McpDetail {
            label: Some("docs/lookup · 12 ms".into()),
            params: "{\n  \"token\": \"secret-123\"\n}".into(),
            output: "{\n  \"ok\": true\n}".into(),
        };
        chat.progress(Progress::McpDetail(detail.clone()));
        assert_eq!(chat.activities[&1].actions[0].mcp.as_ref(), Some(&detail));
        assert_eq!(chat.mcp_details.len(), 1);

        // Saving after McpDetail alone is a no-op (journal was not marked dirty).
        chat.save_chat().unwrap();
        assert_eq!(std::fs::read(&journal).unwrap(), before);
        assert!(!meta.exists());

        // Action JSON and persisted journal never include McpDetail payloads.
        let serialized = serde_json::to_string(&chat.activities[&1].actions[0]).unwrap();
        assert!(!serialized.contains("mcp"));
        assert!(!serialized.contains("secret-123"));
        assert!(!serialized.contains("docs/lookup · 12 ms"));

        chat.progress(Progress::Finished {
            error: None,
            name: None,
            target: None,
        });
        chat.save_chat().unwrap();
        let saved = std::fs::read_to_string(&journal).unwrap();
        assert!(!saved.contains("secret-123"));
        assert!(!saved.contains("docs/lookup · 12 ms"));

        // Non-MCP actions ignore McpDetail, and restore_chat drops mcp details.
        chat.progress(Progress::Started {
            edit_ops: None,
            name: "read".into(),
            target: "README.md".into(),
        });
        chat.progress(Progress::McpDetail(detail.clone()));
        assert!(chat.activities[&1].actions[1].mcp.is_none());
        assert_eq!(chat.mcp_details.len(), 1);

        chat.restore_chat(dir).unwrap();
        assert!(chat.mcp_details.is_empty());
        assert!(chat.activities[&1].actions[0].mcp.is_none());
    }

    #[test]
    fn mcp_detail_evicts_oldest_entries_past_retention_limit() {
        use crate::llm::Progress;
        let mut chat = Chat::default();
        let total = MAX_RETAINED_MCP_DETAILS + 3;
        for i in 0..total {
            if i == MAX_RETAINED_MCP_DETAILS / 2 {
                chat.progress(Progress::Commentary("midpoint".into()));
            }
            chat.progress(Progress::Started {
                edit_ops: None,
                name: "mcp__docs__lookup".into(),
                target: format!("docs/lookup #{i}"),
            });
            let detail = crate::llm::McpDetail {
                label: None,
                params: format!("{{\"i\":{i}}}"),
                output: String::new(),
            };
            chat.progress(Progress::McpDetail(detail.clone()));
            // Duplicate updates on the same action do not inflate the retention queue.
            if i == 0 {
                chat.progress(Progress::McpDetail(detail));
            }
            chat.progress(Progress::Finished {
                error: None,
                name: None,
                target: None,
            });
        }
        let retained: Vec<bool> = chat
            .activities
            .values()
            .flat_map(|group| group.actions.iter().map(|action| action.mcp.is_some()))
            .collect();
        assert_eq!(retained.len(), total);
        assert!(retained[..3].iter().all(|has| !has));
        assert!(retained[3..].iter().all(|has| *has));
        assert_eq!(chat.mcp_details.len(), MAX_RETAINED_MCP_DETAILS);
    }

    #[test]
    fn parses_csi_16t_cell_size_across_split_reads() {
        let mut chat = Chat::default();
        assert!(chat.input(b"\x1b[6;18"));
        assert_eq!(chat.cell_size, None);
        assert!(chat.input(b";9t"));
        assert_eq!(chat.cell_size, Some((9, 18)));
        assert!(chat.draft.is_empty());
    }

    #[test]
    fn image_overlay_handles_keys_escape_and_mouse_buttons() {
        let mut chat = Chat::default();
        let path = PathBuf::from("/tmp/sample.png");
        chat.open_image_overlay(path.clone());
        let overlay = chat.image_overlay.as_mut().unwrap();
        overlay.frame_rect = Some((2, 1, 76, 22));
        overlay.open_button = Some((2, 65..71));
        overlay.close_button = Some((2, 72..75));

        // Pressing 'o' requests external open without closing.
        assert!(chat.input(b"o"));
        assert_eq!(chat.take_open_external_image(), Some(path.clone()));
        assert!(chat.image_overlay.is_some());

        // Hover -> Press -> Drag off -> Release on Open cancels without triggering.
        assert_eq!(chat.motion(b"\x1b[<35;66;3M"), Some(true));
        assert_eq!(
            chat.image_overlay
                .as_ref()
                .unwrap()
                .button_state(OverlayTarget::Open),
            OverlayButtonState::Hovered
        );
        assert!(chat.input(b"\x1b[<0;66;3M"));
        assert_eq!(
            chat.image_overlay
                .as_ref()
                .unwrap()
                .button_state(OverlayTarget::Open),
            OverlayButtonState::Pressed
        );
        assert_eq!(chat.take_open_external_image(), None);
        assert!(chat.input(b"\x1b[<32;20;10M"));
        assert_eq!(
            chat.image_overlay
                .as_ref()
                .unwrap()
                .button_state(OverlayTarget::Open),
            OverlayButtonState::Idle
        );
        assert!(chat.input(b"\x1b[<0;20;10m"));
        assert_eq!(chat.take_open_external_image(), None);
        assert!(chat.image_overlay.is_some());

        // Press on Close, drag to Open, release cancels both.
        assert!(chat.input(b"\x1b[<0;73;3M\x1b[<32;66;3M\x1b[<0;66;3m"));
        assert_eq!(chat.take_open_external_image(), None);
        assert!(chat.image_overlay.is_some());

        // Press -> Release on Open triggers external open.
        assert!(chat.input(b"\x1b[<0;66;3M"));
        assert_eq!(chat.take_open_external_image(), None);
        assert!(chat.input(b"\x1b[<0;66;3m"));
        assert_eq!(chat.take_open_external_image(), Some(path.clone()));
        assert!(chat.image_overlay.is_some());

        // Press -> Release inside frame does not close.
        assert!(chat.input(b"\x1b[<0;20;10M\x1b[<0;20;10m"));
        assert!(chat.image_overlay.is_some());

        // Press on Close stays open until Release on Close.
        assert!(chat.input(b"\x1b[<0;73;3M"));
        assert!(chat.image_overlay.is_some());
        assert_eq!(
            chat.image_overlay
                .as_ref()
                .unwrap()
                .button_state(OverlayTarget::Close),
            OverlayButtonState::Pressed
        );
        assert!(chat.input(b"\x1b[<0;73;3m"));
        assert!(chat.image_overlay.is_none());

        // Pressing Esc closes (after escape_pending expires).
        chat.open_image_overlay(path.clone());
        assert!(chat.input(b"\x1b"));
        assert!(chat.escape_pending());
        assert!(chat.expire_escape());
        assert!(chat.image_overlay.is_none());

        // Press -> Release outside modal frame closes; press outside + release inside cancels.
        chat.open_image_overlay(path.clone());
        chat.image_overlay.as_mut().unwrap().frame_rect = Some((2, 1, 76, 22));
        assert!(chat.input(b"\x1b[<0;1;1M\x1b[<0;20;10m"));
        assert!(chat.image_overlay.is_some());
        assert!(chat.input(b"\x1b[<0;1;1M\x1b[<0;1;1m"));
        assert!(chat.image_overlay.is_none());

        // Pressing 'q' closes; Ctrl+D exits app.
        chat.open_image_overlay(path.clone());
        assert!(chat.input(b"q"));
        assert!(chat.image_overlay.is_none());
        chat.open_image_overlay(path);
        assert!(!chat.input(&[4]));
    }
}
