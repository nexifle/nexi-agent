//! Reusable wizard primitives: key parsing, list widgets, text inputs and
//! display-cell helpers. Every widget owns its own state, so a page can be
//! left and re-entered with selection, scroll offset and query intact.
//!
//! Rendering is plain text (no ANSI): the caller decides on styling by
//! prefixing each line with its own escape sequences. Lines produced by the
//! widgets are already truncated to a display-cell budget.

use std::fmt;
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

/// A logical key press decoded from raw terminal bytes.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Key {
    Up,
    Down,
    Left,
    Right,
    Enter,
    CtrlJ,
    Esc,
    Backspace,
    Delete,
    Tab,
    Space,
    PageUp,
    PageDown,
    Home,
    End,
    CtrlA,
    CtrlC,
    CtrlD,
    CtrlF,
    CtrlW,
    Char(char),
    MouseWheelUp,
    MouseWheelDown,
    Click { col: usize, row: usize },
}

const ESC: u8 = 0x1b;
const PASTE_END: &[u8] = b"\x1b[201~";
const MAX_CSI_LEN: usize = 64;
const MAX_OSC_LEN: usize = 512;

/// Incremental decoder for raw terminal input.
///
/// Reads can split escape sequences, OSC replies, bracketed pastes and UTF-8
/// characters, so bytes that cannot be decoded yet stay in `partial` until a
/// later `push` completes them. A trailing lone `ESC` is ambiguous (it may be
/// the start of a sequence); call `flush` when the terminal has been idle for a
/// moment and it is emitted as `Key::Esc`. `flush` clears the partial buffer
/// (leaving an active bracketed paste intact), so nothing can get stuck.
#[derive(Clone, Debug, Default)]
pub struct KeyParser {
    pub(super) unfocused: Option<bool>,
    partial: Vec<u8>,
    paste: Option<Vec<u8>>,
    backspace_is_bs: bool,
}

enum Step {
    Emit(Key, usize),
    /// Two keys completed by one prefix (the `ESC ESC` double tap).
    EmitPair(Key, usize),
    /// Enter bracketed-paste mode after consuming `ESC [ 2 0 0 ~`.
    StartPaste(usize),
    Skip(usize),
    More,
}

impl KeyParser {
    pub fn new() -> Self {
        Self::default()
    }

    /// Match the terminal's `VERASE` setting: when `true`, raw `0x08` decodes
    /// as `Key::Backspace`; when `false` (the default on modern terminals),
    /// raw `0x08` decodes as `Key::CtrlW` (delete word), matching the composer.
    pub fn set_backspace_is_bs(&mut self, value: bool) {
        self.backspace_is_bs = value;
    }

    /// Whether a lone `ESC` is buffered waiting for a follow-up byte or timeout.
    pub fn escape_pending(&self) -> bool {
        self.paste.is_none() && self.partial == [ESC]
    }

    /// Feed raw bytes; returns every key completed by this input.
    pub fn push(&mut self, bytes: &[u8]) -> Vec<Key> {
        self.partial.extend_from_slice(bytes);
        let mut keys = Vec::new();
        loop {
            if let Some(paste) = &mut self.paste {
                if self.partial.is_empty() {
                    break;
                }
                let mut finished = false;
                let mut consumed = 0;
                for &byte in &self.partial {
                    paste.push(byte);
                    consumed += 1;
                    if paste.ends_with(PASTE_END) {
                        finished = true;
                        break;
                    }
                }
                self.partial.drain(..consumed);
                if finished {
                    let mut data = self.paste.take().unwrap();
                    data.truncate(data.len() - PASTE_END.len());
                    emit_paste(&data, &mut keys);
                    continue;
                }
                break;
            }
            match step(&self.partial, self.backspace_is_bs) {
                Step::More => break,
                Step::Emit(key, used) => {
                    keys.push(key);
                    self.partial.drain(..used);
                }
                Step::EmitPair(key, used) => {
                    keys.push(key);
                    keys.push(key);
                    self.partial.drain(..used);
                }
                Step::StartPaste(used) => {
                    self.partial.drain(..used);
                    self.paste = Some(Vec::new());
                }
                Step::Skip(used) => {
                    if matches!(self.partial.get(..used), Some(b"\x1b[I" | b"\x1b[O")) {
                        self.unfocused = Some(self.partial[2] == b'O');
                    }
                    if used == 0 || used > self.partial.len() {
                        self.partial.clear();
                    } else {
                        self.partial.drain(..used);
                    }
                }
            }
        }
        keys
    }

    /// Resolve a pending ambiguous prefix. A single `ESC` becomes `Key::Esc`;
    /// any other incomplete sequence is discarded. Active bracketed pastes are
    /// left untouched.
    pub fn flush(&mut self) -> Vec<Key> {
        if self.paste.is_some() {
            return Vec::new();
        }
        let partial = std::mem::take(&mut self.partial);
        if partial == [ESC] {
            vec![Key::Esc]
        } else {
            Vec::new()
        }
    }
}

/// Emit printable characters from a bracketed paste. Control bytes (including
/// `\r` and `\n`) are dropped so pasting text can never trigger `Key::Enter` or
/// control shortcuts in single-line inputs.
fn emit_paste(data: &[u8], keys: &mut Vec<Key>) {
    let text = String::from_utf8_lossy(data);
    for ch in text.chars() {
        if ch == ' ' {
            keys.push(Key::Space);
        } else if !ch.is_control() {
            keys.push(Key::Char(ch));
        }
    }
}

fn step(buf: &[u8], backspace_is_bs: bool) -> Step {
    let Some(&first) = buf.first() else {
        return Step::More;
    };
    if first == ESC {
        return escape(buf, backspace_is_bs);
    }
    match first {
        9 => Step::Emit(Key::Tab, 1),
        10 => Step::Emit(Key::CtrlJ, 1),
        13 => Step::Emit(Key::Enter, 1),
        8 => Step::Emit(
            if backspace_is_bs {
                Key::Backspace
            } else {
                Key::CtrlW
            },
            1,
        ),
        127 => Step::Emit(Key::Backspace, 1),
        32 => Step::Emit(Key::Space, 1),
        1 => Step::Emit(Key::CtrlA, 1),
        3 => Step::Emit(Key::CtrlC, 1),
        4 => Step::Emit(Key::CtrlD, 1),
        6 => Step::Emit(Key::CtrlF, 1),
        23 => Step::Emit(Key::CtrlW, 1),
        0..=31 => Step::Skip(1),
        _ => utf8(buf),
    }
}

fn utf8(buf: &[u8]) -> Step {
    let length = match buf[0] {
        0x00..=0x7f => 1,
        0xc2..=0xdf => 2,
        0xe0..=0xef => 3,
        0xf0..=0xf4 => 4,
        _ => return Step::Skip(1),
    };
    if buf.len() < length {
        // Wait only when the bytes so far are a valid prefix.
        return match std::str::from_utf8(buf) {
            Err(e) if e.error_len().is_some() => Step::Skip(1),
            _ => Step::More,
        };
    }
    match std::str::from_utf8(&buf[..length]) {
        Ok(text) => match text.chars().next() {
            Some(c) => Step::Emit(Key::Char(c), length),
            None => Step::Skip(length),
        },
        Err(_) => Step::Skip(1),
    }
}

fn escape(buf: &[u8], backspace_is_bs: bool) -> Step {
    match buf.get(1) {
        None => Step::More,
        Some(b'[') => csi(buf, backspace_is_bs),
        Some(b']') => osc(buf),
        Some(b'O') => match buf.get(2) {
            None => Step::More,
            Some(&byte) => match ss3(byte) {
                Some(key) => Step::Emit(key, 3),
                None => Step::Skip(3),
            },
        },
        // `ESC ESC` is a rapid double tap or a coalesced burst of two Esc
        // presses. When the second ESC introduces a CSI/SS3/OSC sequence it is
        // kept as the introducer (so `ESC ESC [` + `B` still resolves to a
        // Down and nothing is eaten); otherwise both bytes are two Esc.
        Some(&ESC) => match buf.get(2) {
            Some(b'[') | Some(b'O') | Some(b']') => Step::Emit(Key::Esc, 1),
            _ => Step::EmitPair(Key::Esc, 2),
        },
        // Legacy Alt+Backspace (`ESC BS` / `ESC DEL`) deletes a word.
        Some(0x08 | 0x7f) => Step::Emit(Key::CtrlW, 2),
        // ESC followed by another control byte: drop the ESC and let the
        // control byte be decoded on its own.
        Some(&byte) if byte < 0x20 => Step::Skip(1),
        // Alt + key, or an unknown two byte sequence.
        Some(_) => Step::Skip(2),
    }
}

/// Consume an OSC sequence (`ESC ] ... BEL` or `ESC ] ... ESC \`) so terminal
/// replies such as OSC 11 background queries never leak into text inputs.
fn osc(buf: &[u8]) -> Step {
    let mut i = 2;
    while i < buf.len() {
        let byte = buf[i];
        if byte == 0x07 || (byte == b'\\' && buf[i - 1] == ESC) {
            return Step::Skip(i + 1);
        }
        if byte < 0x20 && byte != ESC {
            return Step::Skip(i);
        }
        if i >= MAX_OSC_LEN {
            return Step::Skip(i + 1);
        }
        i += 1;
    }
    Step::More
}

fn ss3(byte: u8) -> Option<Key> {
    match byte {
        b'A' => Some(Key::Up),
        b'B' => Some(Key::Down),
        b'C' => Some(Key::Right),
        b'D' => Some(Key::Left),
        b'H' => Some(Key::Home),
        b'F' => Some(Key::End),
        _ => None,
    }
}

fn is_release(params: &[u8]) -> bool {
    let Ok(text) = std::str::from_utf8(params) else {
        return false;
    };
    text.split(';')
        .nth(1)
        .and_then(|mods| mods.split(':').nth(1))
        == Some("3")
}

fn parse_modifiers(raw: &str) -> Option<u16> {
    let mods = raw.split(':').next()?.parse::<u16>().ok()?;
    Some(mods.checked_sub(1)? & !(64 | 128))
}

fn csi(buf: &[u8], backspace_is_bs: bool) -> Step {
    let mut end = None;
    for (index, &byte) in buf.iter().enumerate().skip(2) {
        if (0x40..=0x7e).contains(&byte) {
            end = Some(index);
            break;
        }
        if !(0x20..=0x3f).contains(&byte) {
            // Malformed: drop the ESC[ prefix and reprocess the stray byte.
            return Step::Skip(index);
        }
        if index >= MAX_CSI_LEN {
            return Step::Skip(index + 1);
        }
    }
    let Some(end) = end else {
        return Step::More;
    };
    let used = end + 1;
    let params = &buf[2..end];
    if !matches!(buf[end], b'M' | b'm') && is_release(params) {
        return Step::Skip(used);
    }
    if buf[end] == b'~' {
        if params == b"200" {
            return Step::StartPaste(used);
        }
        if params == b"201" {
            return Step::Skip(used);
        }
    }
    let key = match buf[end] {
        b'A' => Some(Key::Up),
        b'B' => Some(Key::Down),
        b'C' => Some(Key::Right),
        b'D' => Some(Key::Left),
        b'H' => Some(Key::Home),
        b'F' => Some(Key::End),
        b'~' => tilde(params, backspace_is_bs),
        b'u' => kitty(params, backspace_is_bs),
        b'M' => mouse(params, true),
        b'm' => mouse(params, false),
        _ => None,
    };
    match key {
        Some(key) => Step::Emit(key, used),
        None => Step::Skip(used),
    }
}

fn tilde(params: &[u8], backspace_is_bs: bool) -> Option<Key> {
    let params = std::str::from_utf8(params).ok()?;
    if let Some(rest) = params.strip_prefix("27;") {
        let (mods_str, code_str) = rest.split_once(';')?;
        let code = code_str.split(':').next()?.parse::<u32>().ok()?;
        let modifiers = parse_modifiers(mods_str)?;
        return decode_modified(code, None, modifiers, backspace_is_bs);
    }
    let code = params.split(';').next()?.split(':').next()?;
    match code {
        "1" | "7" => Some(Key::Home),
        "3" => Some(Key::Delete),
        "4" | "8" => Some(Key::End),
        "5" => Some(Key::PageUp),
        "6" => Some(Key::PageDown),
        // Insert and anything else has no wizard meaning.
        _ => None,
    }
}

fn kitty(params: &[u8], backspace_is_bs: bool) -> Option<Key> {
    let params = std::str::from_utf8(params).ok()?;
    let mut fields = params.split(';');
    let mut code_parts = fields.next()?.split(':');
    let code = code_parts.next()?.parse::<u32>().ok()?;
    let shifted = code_parts
        .next()
        .filter(|part| !part.is_empty())
        .and_then(|part| part.parse::<u32>().ok());
    let modifiers = parse_modifiers(fields.next().unwrap_or("1"))?;
    decode_modified(code, shifted, modifiers, backspace_is_bs)
}

fn decode_modified(
    code: u32,
    shifted: Option<u32>,
    modifiers: u16,
    backspace_is_bs: bool,
) -> Option<Key> {
    match code {
        57349 => return Some(Key::Delete),
        57350 => return Some(Key::Left),
        57351 => return Some(Key::Right),
        57352 => return Some(Key::Up),
        57353 => return Some(Key::Down),
        57354 => return Some(Key::PageUp),
        57355 => return Some(Key::PageDown),
        57356 => return Some(Key::Home),
        57357 => return Some(Key::End),
        _ => {}
    }
    match (code, modifiers) {
        (9, 0) => Some(Key::Tab),
        (13, 0) => Some(Key::Enter),
        (13, 1) | (10, 0) => Some(Key::CtrlJ),
        (27, 0) => Some(Key::Esc),
        (32, 0 | 1) => Some(Key::Space),
        (8 | 127, 0) => Some(Key::Backspace),
        (8 | 127, 2 | 4) => Some(Key::CtrlW),
        (c, 4) if c < 0x80 && (c as u8).is_ascii_alphabetic() => {
            control(c as u8 & 0x1f, backspace_is_bs)
        }
        (1 | 3 | 4 | 6 | 10 | 23, 4) => control(code as u8, backspace_is_bs),
        (33..=126, 0 | 1) => {
            let resolved = if modifiers == 1 {
                shifted.unwrap_or_else(|| (code as u8).to_ascii_uppercase() as u32)
            } else {
                code
            };
            char::from_u32(resolved)
                .filter(|ch| !ch.is_control())
                .map(Key::Char)
        }
        (c, 0 | 1) if c >= 0x80 && !(57344..=63743).contains(&c) => {
            let resolved = if modifiers == 1 {
                shifted.unwrap_or(c)
            } else {
                c
            };
            char::from_u32(resolved)
                .filter(|ch| !ch.is_control())
                .map(Key::Char)
        }
        _ => None,
    }
}

fn control(byte: u8, backspace_is_bs: bool) -> Option<Key> {
    match byte {
        1 => Some(Key::CtrlA),
        3 => Some(Key::CtrlC),
        4 => Some(Key::CtrlD),
        6 => Some(Key::CtrlF),
        8 => Some(if backspace_is_bs {
            Key::Backspace
        } else {
            Key::CtrlW
        }),
        10 => Some(Key::CtrlJ),
        13 => Some(Key::Enter),
        23 => Some(Key::CtrlW),
        _ => None,
    }
}

fn mouse(params: &[u8], press: bool) -> Option<Key> {
    if !press {
        return None;
    }
    let params = std::str::from_utf8(params.strip_prefix(b"<")?).ok()?;
    let mut fields = params.split(';');
    let button = fields.next()?.parse::<u16>().ok()?;
    let col = fields.next()?.parse::<usize>().ok()?;
    let row = fields.next()?.parse::<usize>().ok()?;
    match button {
        64 => Some(Key::MouseWheelUp),
        65 => Some(Key::MouseWheelDown),
        0 => Some(Key::Click { col, row }),
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// Text helpers
// ---------------------------------------------------------------------------

/// Display width of `text` in terminal cells.
pub fn width_of(text: &str) -> usize {
    UnicodeWidthStr::width(text)
}

/// Truncate `text` to at most `width` display cells without splitting a
/// grapheme cluster, marking the cut with `…`.
pub fn fit(text: &str, width: usize) -> String {
    if UnicodeWidthStr::width(text) <= width {
        return text.to_string();
    }
    if width == 0 {
        return String::new();
    }
    let budget = width - 1;
    let mut out = String::new();
    let mut used = 0;
    for grapheme in text.graphemes(true) {
        let cells = UnicodeWidthStr::width(grapheme);
        if used + cells > budget {
            break;
        }
        out.push_str(grapheme);
        used += cells;
    }
    out.push('…');
    out
}

/// Spaces separating the widest label from the left-aligned value column.
pub const COLUMN_GAP: usize = 4;

/// Maximum label-column width before a single outlier row falls back to a
/// local gap, keeping short labels closely paired with their values.
pub const MAX_LABEL_COLUMN: usize = 40;

/// Render `label` with `value` right-aligned against `width`.
///
/// Output never exceeds `width` display cells and never panics, whatever the
/// width is.
#[cfg(test)]
pub fn pad(label: &str, value: &str, width: usize) -> String {
    if width == 0 {
        return String::new();
    }
    let label = fit(label, width);
    if value.is_empty() {
        return label;
    }
    let label_width = UnicodeWidthStr::width(label.as_str());
    let value_width = UnicodeWidthStr::width(value);
    if label_width + value_width <= width {
        let gap = width - label_width - value_width;
        return format!("{label}{}{value}", " ".repeat(gap));
    }
    let keep = width.saturating_sub(label_width + 1);
    if keep == 0 {
        return fit(value, width);
    }
    format!("{label} {}", fit(value, keep))
}

/// Shared value column (0-based display cell) for plain label/value pairs
/// without a marker prefix.
pub fn pair_column(labels: &[&str]) -> usize {
    let widest = labels
        .iter()
        .map(|label| width_of(label))
        .max()
        .unwrap_or(0);
    if widest == 0 {
        0
    } else {
        widest.min(MAX_LABEL_COLUMN) + COLUMN_GAP
    }
}

/// Split a compact two-column row into `(label, gap, value)` whose combined
/// display width never exceeds `width`.
///
/// Values start at `column.max(label_width + COLUMN_GAP)` so sibling rows share
/// one vertical column close to their labels even on ultra-wide terminals,
/// while long values can still use all remaining terminal width. On narrow
/// terminals the gap tightens before truncating.
pub fn pad_column_parts(
    label: &str,
    value: &str,
    column: usize,
    width: usize,
) -> (String, usize, String) {
    pad_column_parts_with_gap(label, value, column, width, COLUMN_GAP)
}

/// Like [`pad_column_parts`], using `min_gap` (clamped to at least 1) as the
/// preferred minimum spacing between `label` and `value` before tightening.
pub fn pad_column_parts_with_gap(
    label: &str,
    value: &str,
    column: usize,
    width: usize,
    min_gap: usize,
) -> (String, usize, String) {
    if width == 0 {
        return (String::new(), 0, String::new());
    }
    if value.is_empty() {
        return (fit(label, width), 0, String::new());
    }
    let fitted_label = fit(label, width);
    let label_width = width_of(&fitted_label);
    let value_width = width_of(value);
    let target = column.max(label_width.saturating_add(min_gap.max(1)));
    if target.saturating_add(value_width) <= width {
        return (fitted_label, target - label_width, value.to_owned());
    }
    // Tighten only the alignment gap first when the full value still fits.
    if label_width.saturating_add(1).saturating_add(value_width) <= width {
        let gap = width - label_width - value_width;
        return (fitted_label, gap, value.to_owned());
    }
    // Truncate `value`, keeping shared column alignment when enough room stays
    // at `column` (e.g. a very long URL or description on a wide terminal).
    let aligned_target = column.max(label_width.saturating_add(1));
    if width.saturating_sub(aligned_target) >= 8 {
        let keep = width - aligned_target;
        return (fitted_label, aligned_target - label_width, fit(value, keep));
    }
    let keep = width.saturating_sub(label_width.saturating_add(1));
    if keep == 0 {
        if value_width < width.saturating_sub(2) {
            let label_keep = width - value_width - 1;
            return (fit(label, label_keep), 1, value.to_owned());
        }
        return (String::new(), 0, fit(value, width));
    }
    (fitted_label, 1, fit(value, keep))
}

/// Render `label` with `value` left-aligned on `column` inside `width`.
pub fn pad_column(label: &str, value: &str, column: usize, width: usize) -> String {
    let (head, gap, tail) = pad_column_parts(label, value, column, width);
    if tail.is_empty() {
        head
    } else if head.is_empty() {
        tail
    } else {
        format!("{head}{}{tail}", " ".repeat(gap))
    }
}

fn marker(marked: bool) -> &'static str {
    if marked { "› " } else { "  " }
}

fn checkbox(checked: bool) -> &'static str {
    if checked { "◉ " } else { "○ " }
}

// ---------------------------------------------------------------------------
// Rows
// ---------------------------------------------------------------------------

/// One selectable row of a plain list.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Row {
    pub label: String,
    /// Right-aligned metadata (counts, context size, status).
    pub note: String,
    /// `None` hides the checkbox, `Some` renders `◉`/`○`.
    pub checked: Option<bool>,
}

impl Row {
    pub fn new(label: impl Into<String>) -> Self {
        Self {
            label: label.into(),
            ..Self::default()
        }
    }

    pub fn with_note(mut self, note: impl Into<String>) -> Self {
        self.note = note.into();
        self
    }

    pub fn with_checked(mut self, checked: bool) -> Self {
        self.checked = Some(checked);
        self
    }
}

/// A row as it should appear on screen for the current viewport.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RowView {
    /// Selection marker (`›`).
    pub marker: bool,
    pub checkbox: Option<bool>,
    pub label: String,
    /// Right-aligned against the available width.
    pub note: String,
}

impl RowView {
    /// Leading prefix (`› ` / `  `, optional checkbox `◉ ` / `○ `) plus label.
    pub fn head(&self) -> String {
        let mut head = String::from(marker(self.marker));
        if let Some(checked) = self.checkbox {
            head.push_str(checkbox(checked));
        }
        head.push_str(&self.label);
        head
    }

    /// Plain-text rendering fitted exactly to `width` cells.
    #[cfg(test)]
    pub fn line(&self, width: usize) -> String {
        pad(&self.head(), &self.note, width)
    }

    /// Plain-text rendering with `note` left-aligned on `column` inside `width`.
    pub fn line_aligned(&self, width: usize, column: usize) -> String {
        pad_column(&self.head(), &self.note, column, width)
    }
}

/// Effective first visible row for a retained `top` and a `selected` row.
fn window(top: usize, selected: usize, len: usize, visible: usize) -> usize {
    if len == 0 {
        return 0;
    }
    let visible = if visible == 0 { 1 } else { visible.min(len) };
    let mut start = top.min(len - visible);
    if selected < start {
        start = selected;
    }
    if selected >= start + visible {
        start = selected + 1 - visible;
    }
    start.min(len - visible)
}

fn reveal(selected: usize, top: &mut usize, len: usize, visible: usize) {
    if len == 0 {
        *top = 0;
        return;
    }
    let visible = if visible == 0 { 1 } else { visible.min(len) };
    if selected < *top {
        *top = selected;
    }
    if selected >= *top + visible {
        *top = selected + 1 - visible;
    }
    let max_top = len.saturating_sub(visible);
    if *top > max_top {
        *top = max_top;
    }
}

// ---------------------------------------------------------------------------
// Select
// ---------------------------------------------------------------------------

/// Single-choice list with wrapping cursor movement and retained scroll offset.
#[derive(Clone, Debug, Default)]
pub struct Select {
    pub rows: Vec<Row>,
    pub selected: usize,
    pub top: usize,
}

impl Select {
    pub fn new(rows: Vec<Row>) -> Self {
        Self {
            rows,
            selected: 0,
            top: 0,
        }
    }

    pub fn len(&self) -> usize {
        self.rows.len()
    }

    pub fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }

    pub fn selected_row(&self) -> Option<&Row> {
        self.rows.get(self.selected)
    }

    #[cfg(test)]
    pub fn scroll_top(&self) -> usize {
        self.top
    }

    /// Effective first row index rendered by [`Self::view`] for `visible` rows.
    pub fn view_start(&self, visible: usize) -> usize {
        if visible == 0 {
            return 0;
        }
        window(self.top, self.selected, self.rows.len(), visible)
    }

    /// Shared value column (0-based display cell within inner width) for rows
    /// that carry a note.
    pub fn value_column(&self) -> usize {
        let widest = self
            .rows
            .iter()
            .filter(|row| !row.note.is_empty())
            .map(|row| {
                let prefix = if row.checked.is_some() { 4 } else { 2 };
                prefix + width_of(&row.label)
            })
            .max()
            .unwrap_or(0);
        if widest == 0 {
            0
        } else {
            widest.min(MAX_LABEL_COLUMN) + COLUMN_GAP
        }
    }

    pub fn up(&mut self, visible: usize) {
        if self.rows.is_empty() {
            return;
        }
        self.selected = if self.selected == 0 {
            self.rows.len() - 1
        } else {
            self.selected - 1
        };
        reveal(self.selected, &mut self.top, self.rows.len(), visible);
    }

    pub fn down(&mut self, visible: usize) {
        if self.rows.is_empty() {
            return;
        }
        self.selected = if self.selected + 1 >= self.rows.len() {
            0
        } else {
            self.selected + 1
        };
        reveal(self.selected, &mut self.top, self.rows.len(), visible);
    }

    pub fn page(&mut self, delta: isize, visible: usize) {
        if self.rows.is_empty() {
            return;
        }
        let step = if visible == 0 { 1 } else { visible } as isize;
        let target = self.selected as isize + delta.saturating_mul(step);
        self.selected = target.clamp(0, self.rows.len() as isize - 1) as usize;
        reveal(self.selected, &mut self.top, self.rows.len(), visible);
    }

    pub fn home(&mut self) {
        self.selected = 0;
        self.top = 0;
    }

    pub fn end(&mut self, visible: usize) {
        if self.rows.is_empty() {
            return;
        }
        self.selected = self.rows.len() - 1;
        reveal(self.selected, &mut self.top, self.rows.len(), visible);
    }

    /// Select the row a click landed on (absolute index into `rows`).
    pub fn click(&mut self, row: usize, visible: usize) {
        if row >= self.rows.len() {
            return;
        }
        self.selected = row;
        reveal(self.selected, &mut self.top, self.rows.len(), visible);
    }

    /// Visible rows paired with their absolute index in [`Self::rows`].
    pub fn view_indexed(&self, visible: usize) -> Vec<(usize, RowView)> {
        if visible == 0 {
            return Vec::new();
        }
        let len = self.rows.len();
        let start = self.view_start(visible);
        let end = (start + visible).min(len);
        (start..end)
            .map(|index| {
                let row = &self.rows[index];
                (
                    index,
                    RowView {
                        marker: index == self.selected,
                        checkbox: row.checked,
                        label: row.label.clone(),
                        note: row.note.clone(),
                    },
                )
            })
            .collect()
    }

    pub fn view(&self, visible: usize) -> Vec<RowView> {
        self.view_indexed(visible)
            .into_iter()
            .map(|(_, row)| row)
            .collect()
    }
}

// ---------------------------------------------------------------------------
// MultiSelect
// ---------------------------------------------------------------------------

/// A model/row entry of a searchable multi-select list.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MultiRow {
    pub label: String,
    pub note: String,
    pub checked: bool,
    /// Already configured for this provider; marked distinctly and kept.
    pub registered: bool,
}

impl MultiRow {
    pub fn new(label: impl Into<String>) -> Self {
        Self {
            label: label.into(),
            ..Self::default()
        }
    }

    pub fn with_note(mut self, note: impl Into<String>) -> Self {
        self.note = note.into();
        self
    }

    pub fn with_checked(mut self, checked: bool) -> Self {
        self.checked = checked;
        self
    }

    pub fn mark_registered(mut self) -> Self {
        self.registered = true;
        self
    }
}

/// Searchable multi-choice list with retained query, selection and scroll.
#[derive(Clone, Debug, Default)]
pub struct MultiSelect {
    pub rows: Vec<MultiRow>,
    pub query: String,
    /// Index into the *filtered* rows, matching what `view` renders.
    pub selected: usize,
    /// Scroll offset into the filtered rows.
    pub top: usize,
}

impl MultiSelect {
    pub fn new(rows: Vec<MultiRow>) -> Self {
        Self {
            rows,
            query: String::new(),
            selected: 0,
            top: 0,
        }
    }

    pub fn len(&self) -> usize {
        self.rows.len()
    }

    pub fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }

    pub fn set_query(&mut self, query: impl Into<String>) {
        self.query = query.into();
        self.selected = 0;
        self.top = 0;
    }

    pub fn query(&self) -> &str {
        &self.query
    }

    /// Indices into `rows` matching the current query.
    pub fn visible_indices(&self) -> Vec<usize> {
        let needle = self.query.trim().to_lowercase();
        self.rows
            .iter()
            .enumerate()
            .filter(|(_, row)| needle.is_empty() || row.label.to_lowercase().contains(&needle))
            .map(|(index, _)| index)
            .collect()
    }

    pub fn visible_rows(&self) -> Vec<&MultiRow> {
        self.visible_indices()
            .into_iter()
            .filter_map(|index| self.rows.get(index))
            .collect()
    }

    fn clamp(&mut self) {
        let len = self.visible_indices().len();
        if len == 0 {
            self.selected = 0;
            self.top = 0;
            return;
        }
        self.selected = self.selected.min(len - 1);
        if self.top > self.selected {
            self.top = self.selected;
        }
    }

    pub fn toggle(&mut self) {
        if let Some(index) = self.visible_indices().get(self.selected).copied()
            && let Some(row) = self.rows.get_mut(index)
        {
            row.checked = !row.checked;
        }
    }

    /// `Tab` behaves like `Space` in searchable lists.
    pub fn toggle_tab(&mut self) {
        self.toggle();
    }

    pub fn select_all_filtered(&mut self) {
        for index in self.visible_indices() {
            if let Some(row) = self.rows.get_mut(index) {
                row.checked = true;
            }
        }
    }

    pub fn clear_selection(&mut self) {
        for row in &mut self.rows {
            row.checked = false;
        }
    }

    pub fn up(&mut self) {
        let len = self.visible_indices().len();
        if len == 0 {
            return;
        }
        self.selected = if self.selected == 0 {
            len - 1
        } else {
            self.selected - 1
        };
        self.clamp();
    }

    pub fn down(&mut self) {
        let len = self.visible_indices().len();
        if len == 0 {
            return;
        }
        self.selected = if self.selected + 1 >= len {
            0
        } else {
            self.selected + 1
        };
        self.clamp();
    }

    pub fn page(&mut self, delta: isize, visible: usize) {
        let len = self.visible_indices().len();
        if len == 0 {
            return;
        }
        let step = if visible == 0 { 1 } else { visible } as isize;
        let target = self.selected as isize + delta.saturating_mul(step);
        self.selected = target.clamp(0, len as isize - 1) as usize;
        self.clamp();
    }

    pub fn home(&mut self) {
        self.selected = 0;
        self.top = 0;
    }

    pub fn end(&mut self) {
        let len = self.visible_indices().len();
        if len == 0 {
            return;
        }
        self.selected = len - 1;
    }

    /// Select the entry at `row`, an index into the *filtered* list.
    pub fn click(&mut self, row: usize) {
        let len = self.visible_indices().len();
        if row >= len {
            return;
        }
        self.selected = row;
        self.clamp();
    }

    pub fn selected_count(&self) -> usize {
        self.rows.iter().filter(|row| row.checked).count()
    }

    /// Total number of entries, independent of the active filter.
    pub fn available_count(&self) -> usize {
        self.rows.len()
    }

    /// `2 selected · 324 available`
    pub fn footer(&self) -> String {
        format!(
            "{} selected · {} available",
            self.selected_count(),
            self.available_count()
        )
    }

    /// Effective first filtered row index rendered for `visible` rows.
    pub fn view_start(&self, visible: usize) -> usize {
        if visible == 0 {
            return 0;
        }
        let len = self.visible_indices().len();
        if len == 0 {
            return 0;
        }
        let selected = self.selected.min(len - 1);
        window(self.top.min(selected), selected, len, visible)
    }

    /// Shared value column (0-based display cell within inner width) for
    /// filtered rows that carry a note or registered badge.
    pub fn value_column(&self, registered_note: &str) -> usize {
        let widest = self
            .visible_rows()
            .into_iter()
            .filter(|row| !row.note.is_empty() || (row.registered && !registered_note.is_empty()))
            .map(|row| 4 + width_of(&row.label))
            .max()
            .unwrap_or(0);
        if widest == 0 {
            0
        } else {
            widest.min(MAX_LABEL_COLUMN) + COLUMN_GAP
        }
    }

    /// Rows of the current viewport. Also normalises the scroll offset so the
    /// selection stays on screen for the given height.
    #[cfg(test)]
    pub fn view(&mut self, visible: usize) -> Vec<RowView> {
        if visible == 0 {
            return Vec::new();
        }
        self.clamp();
        let indices = self.visible_indices();
        let len = indices.len();
        if len == 0 {
            return Vec::new();
        }
        reveal(self.selected, &mut self.top, len, visible);
        let start = self.top.min(len);
        let end = (start + visible).min(len);
        let mut out = Vec::with_capacity(end.saturating_sub(start));
        for (offset, &index) in indices[start..end].iter().enumerate() {
            let row = &self.rows[index];
            let note = if row.registered {
                if row.note.is_empty() {
                    String::from("registered")
                } else {
                    format!("{} · registered", row.note)
                }
            } else {
                row.note.clone()
            };
            out.push(RowView {
                marker: start + offset == self.selected,
                checkbox: Some(row.checked),
                label: row.label.clone(),
                note,
            });
        }
        out
    }
}

// ---------------------------------------------------------------------------
// Text inputs
// ---------------------------------------------------------------------------

/// Single-line text editor with a grapheme-cluster-safe cursor.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TextInput {
    pub value: String,
    /// Byte offset, always on a grapheme boundary.
    pub cursor: usize,
}

impl TextInput {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn value(&self) -> &str {
        &self.value
    }

    pub fn is_empty(&self) -> bool {
        self.value.is_empty()
    }

    /// Replace the whole value; the cursor moves to the end.
    pub fn set(&mut self, value: impl Into<String>) {
        self.value = value.into();
        self.cursor = self.value.len();
    }

    pub fn clear(&mut self) {
        self.value.clear();
        self.cursor = 0;
    }

    pub fn insert(&mut self, ch: char) {
        if ch.is_control() {
            return;
        }
        self.value.insert(self.cursor, ch);
        self.cursor += ch.len_utf8();
    }

    pub fn insert_str(&mut self, text: &str) {
        let clean: String = text.chars().filter(|c| !c.is_control()).collect();
        if clean.is_empty() {
            return;
        }
        self.value.insert_str(self.cursor, &clean);
        self.cursor += clean.len();
    }

    pub fn backspace(&mut self) {
        if let Some((start, _)) = self.prev() {
            self.value.replace_range(start..self.cursor, "");
            self.cursor = start;
        }
    }

    pub fn delete_word(&mut self) {
        let start = self.value[..self.cursor]
            .unicode_word_indices()
            .next_back()
            .map_or(0, |(index, _)| index);
        if start < self.cursor {
            self.value.replace_range(start..self.cursor, "");
            self.cursor = start;
        }
    }

    pub fn delete(&mut self) {
        if let Some((_, end)) = self.next() {
            self.value.replace_range(self.cursor..end, "");
        }
    }

    pub fn left(&mut self) {
        if let Some((start, _)) = self.prev() {
            self.cursor = start;
        }
    }

    pub fn right(&mut self) {
        if let Some((_, end)) = self.next() {
            self.cursor = end;
        }
    }

    pub fn home(&mut self) {
        self.cursor = 0;
    }

    pub fn end(&mut self) {
        self.cursor = self.value.len();
    }

    /// Byte range of the grapheme cluster before the cursor.
    fn prev(&self) -> Option<(usize, usize)> {
        self.value
            .grapheme_indices(true)
            .take_while(|(index, _)| *index < self.cursor)
            .last()
            .map(|(index, grapheme)| (index, index + grapheme.len()))
    }

    /// Byte range of the grapheme cluster at the cursor.
    fn next(&self) -> Option<(usize, usize)> {
        self.value
            .grapheme_indices(true)
            .find(|(index, _)| *index >= self.cursor)
            .map(|(index, grapheme)| (index, index + grapheme.len()))
    }
}

/// A `TextInput` whose contents are never rendered or debug-printed.
#[derive(Clone, Default)]
pub struct SecretInput {
    input: TextInput,
}

impl SecretInput {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn set(&mut self, value: impl Into<String>) {
        self.input.set(value);
    }

    pub fn clear(&mut self) {
        self.input.clear();
    }

    pub fn insert(&mut self, ch: char) {
        self.input.insert(ch);
    }

    pub fn insert_str(&mut self, text: &str) {
        self.input.insert_str(text);
    }

    pub fn backspace(&mut self) {
        self.input.backspace();
    }

    pub fn delete_word(&mut self) {
        self.input.delete_word();
    }

    pub fn delete(&mut self) {
        self.input.delete();
    }

    pub fn left(&mut self) {
        self.input.left();
    }

    pub fn right(&mut self) {
        self.input.right();
    }

    pub fn home(&mut self) {
        self.input.home();
    }

    pub fn end(&mut self) {
        self.input.end();
    }

    pub fn is_empty(&self) -> bool {
        self.input.is_empty()
    }

    /// The only way to read the plaintext back.
    pub fn expose(&self) -> &str {
        self.input.value()
    }

    /// One `•` per grapheme cluster.
    pub fn masked(&self) -> String {
        "•".repeat(self.input.value().graphemes(true).count())
    }

    /// Display column of the caret inside [`SecretInput::masked`].
    pub fn masked_cursor(&self) -> usize {
        self.input.value()[..self.input.cursor.min(self.input.value().len())]
            .graphemes(true)
            .count()
    }
}

impl fmt::Debug for SecretInput {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("<redacted>")
    }
}

// ---------------------------------------------------------------------------
// Confirm
// ---------------------------------------------------------------------------

/// Two-action confirmation; index 0 (`Cancel`) is the default so a stray
/// Enter never destroys data.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Confirm {
    pub selected: usize,
}

impl Confirm {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn selected(&self) -> usize {
        self.selected
    }

    pub fn up(&mut self) {
        self.selected = if self.selected == 0 { 1 } else { 0 };
    }

    pub fn down(&mut self) {
        self.up();
    }

    pub fn is_cancel(&self) -> bool {
        self.selected == 0
    }
}

// ---------------------------------------------------------------------------
// SettingsList
// ---------------------------------------------------------------------------

/// One row of an editable settings list. `action: true` marks a command row
/// (`Test connection`) that has no value column.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SettingsRow {
    pub label: String,
    pub value: String,
    pub action: bool,
}

impl SettingsRow {
    pub fn new(label: impl Into<String>, value: impl Into<String>) -> Self {
        Self {
            label: label.into(),
            value: value.into(),
            action: false,
        }
    }

    pub fn action(label: impl Into<String>) -> Self {
        Self {
            label: label.into(),
            value: String::new(),
            action: true,
        }
    }
}

/// Settings/command list with the same navigation API as [`Select`].
#[derive(Clone, Debug, Default)]
pub struct SettingsList {
    pub rows: Vec<SettingsRow>,
    pub selected: usize,
    pub top: usize,
}

impl SettingsList {
    pub fn new(rows: Vec<SettingsRow>) -> Self {
        Self {
            rows,
            selected: 0,
            top: 0,
        }
    }

    pub fn len(&self) -> usize {
        self.rows.len()
    }

    pub fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }

    pub fn selected_row(&self) -> Option<&SettingsRow> {
        self.rows.get(self.selected)
    }

    #[cfg(test)]
    pub fn scroll_top(&self) -> usize {
        self.top
    }

    /// Effective first row index rendered by [`Self::view`] for `visible` rows.
    pub fn view_start(&self, visible: usize) -> usize {
        if visible == 0 {
            return 0;
        }
        window(self.top, self.selected, self.rows.len(), visible)
    }

    /// Shared value column (0-based display cell within inner width) for
    /// non-action rows that carry a value.
    pub fn value_column(&self) -> usize {
        let widest = self
            .rows
            .iter()
            .filter(|row| !row.action && !row.value.is_empty())
            .map(|row| 2 + width_of(&row.label))
            .max()
            .unwrap_or(0);
        if widest == 0 {
            0
        } else {
            widest.min(MAX_LABEL_COLUMN) + COLUMN_GAP
        }
    }

    pub fn up(&mut self, visible: usize) {
        if self.rows.is_empty() {
            return;
        }
        self.selected = if self.selected == 0 {
            self.rows.len() - 1
        } else {
            self.selected - 1
        };
        reveal(self.selected, &mut self.top, self.rows.len(), visible);
    }

    pub fn down(&mut self, visible: usize) {
        if self.rows.is_empty() {
            return;
        }
        self.selected = if self.selected + 1 >= self.rows.len() {
            0
        } else {
            self.selected + 1
        };
        reveal(self.selected, &mut self.top, self.rows.len(), visible);
    }

    pub fn page(&mut self, delta: isize, visible: usize) {
        if self.rows.is_empty() {
            return;
        }
        let step = if visible == 0 { 1 } else { visible } as isize;
        let target = self.selected as isize + delta.saturating_mul(step);
        self.selected = target.clamp(0, self.rows.len() as isize - 1) as usize;
        reveal(self.selected, &mut self.top, self.rows.len(), visible);
    }

    pub fn home(&mut self) {
        self.selected = 0;
        self.top = 0;
    }

    pub fn end(&mut self, visible: usize) {
        if self.rows.is_empty() {
            return;
        }
        self.selected = self.rows.len() - 1;
        reveal(self.selected, &mut self.top, self.rows.len(), visible);
    }

    pub fn click(&mut self, row: usize, visible: usize) {
        if row >= self.rows.len() {
            return;
        }
        self.selected = row;
        reveal(self.selected, &mut self.top, self.rows.len(), visible);
    }

    /// Visible rows paired with their absolute index in [`Self::rows`].
    pub fn view_indexed(&self, visible: usize) -> Vec<(usize, RowView)> {
        if visible == 0 {
            return Vec::new();
        }
        let len = self.rows.len();
        let start = self.view_start(visible);
        let end = (start + visible).min(len);
        (start..end)
            .map(|index| {
                let row = &self.rows[index];
                (
                    index,
                    RowView {
                        marker: index == self.selected,
                        checkbox: None,
                        label: row.label.clone(),
                        note: if row.action {
                            String::new()
                        } else {
                            row.value.clone()
                        },
                    },
                )
            })
            .collect()
    }

    #[cfg(test)]
    pub fn view(&self, visible: usize) -> Vec<RowView> {
        self.view_indexed(visible)
            .into_iter()
            .map(|(_, row)| row)
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn keys(parser: &mut KeyParser, bytes: &[u8]) -> Vec<Key> {
        parser.push(bytes)
    }

    #[test]
    fn parses_plain_and_control_keys() {
        let mut parser = KeyParser::new();
        assert_eq!(
            keys(&mut parser, b"\r\n\t \x7f\x08\x01\x03\x04\x06\x17"),
            vec![
                Key::Enter,
                Key::CtrlJ,
                Key::Tab,
                Key::Space,
                Key::Backspace,
                Key::CtrlW,
                Key::CtrlA,
                Key::CtrlC,
                Key::CtrlD,
                Key::CtrlF,
                Key::CtrlW,
            ]
        );
        assert_eq!(keys(&mut parser, b"q"), vec![Key::Char('q')]);

        // When VERASE is BS (0x08), raw 0x08 decodes as Backspace while
        // explicit Ctrl+W and Alt+Backspace still delete a word.
        parser.set_backspace_is_bs(true);
        assert_eq!(
            keys(&mut parser, b"\x08\x7f\x17\x1b\x08\x1b\x7f"),
            vec![
                Key::Backspace,
                Key::Backspace,
                Key::CtrlW,
                Key::CtrlW,
                Key::CtrlW,
            ]
        );
    }

    #[test]
    fn parses_modify_other_keys_and_skips_kitty_releases() {
        let mut parser = KeyParser::new();
        for (sequence, expected) in [
            (&b"\x1b[27;1;13~"[..], Key::Enter),
            (&b"\x1b[27;2;13~"[..], Key::CtrlJ),
            (&b"\x1b[27;1;10~"[..], Key::CtrlJ),
            (&b"\x1b[27;5;106~"[..], Key::CtrlJ),
            (&b"\x1b[27;1;27~"[..], Key::Esc),
            (&b"\x1b[27;1;9~"[..], Key::Tab),
            (&b"\x1b[27;1;32~"[..], Key::Space),
            (&b"\x1b[27;1;127~"[..], Key::Backspace),
            (&b"\x1b[27;5;127~"[..], Key::CtrlW),
            (&b"\x1b[27;3;8~"[..], Key::CtrlW),
            (&b"\x1b[27;5;99~"[..], Key::CtrlC),
            (&b"\x1b[27;5;100~"[..], Key::CtrlD),
            (&b"\x1b[27;5;102~"[..], Key::CtrlF),
            (&b"\x1b[27;2;37~"[..], Key::Char('%')),
            (&b"\x1b[13;2u"[..], Key::CtrlJ),
            (&b"\x1b[10u"[..], Key::CtrlJ),
            (&b"\x1b[106;5u"[..], Key::CtrlJ),
            (&b"\x1b[119;5u"[..], Key::CtrlW),
            (&b"\x1b[127;5u"[..], Key::CtrlW),
            (&b"\x1b[97:65;2u"[..], Key::Char('A')),
            (&b"\x1b[233u"[..], Key::Char('é')),
            (&b"\x1b[13;1:1u"[..], Key::Enter),
        ] {
            assert_eq!(keys(&mut parser, sequence), vec![expected], "{sequence:?}");
        }

        // Key-release events (`:3`) are ignored across CSI-u, arrows, and tilde.
        for release in [
            &b"\x1b[13;1:3u"[..],
            &b"\x1b[27;1:3u"[..],
            &b"\x1b[1;1:3A"[..],
            &b"\x1b[1;5:3B"[..],
            &b"\x1b[3;1:3~"[..],
            &b"\x1b[27;1:3;13~"[..],
        ] {
            assert!(keys(&mut parser, release).is_empty(), "{release:?}");
        }
        assert_eq!(keys(&mut parser, b"x"), vec![Key::Char('x')]);
    }

    #[test]
    fn bracketed_paste_drops_newlines_and_survives_splits() {
        let mut parser = KeyParser::new();
        assert_eq!(
            keys(&mut parser, b"\x1b[200~64k\r\n\x1b[201~"),
            vec![Key::Char('6'), Key::Char('4'), Key::Char('k')]
        );
        assert!(!parser.escape_pending());

        // Split across reads including inside start/end markers, with Enter after.
        assert!(keys(&mut parser, b"\x1b[20").is_empty());
        assert!(keys(&mut parser, b"0~12\n3").is_empty());
        assert!(keys(&mut parser, b"\x03\x1b[20").is_empty());
        assert!(
            parser.flush().is_empty(),
            "flush does not abort an active paste"
        );
        assert_eq!(
            keys(&mut parser, b"1~\r"),
            vec![Key::Char('1'), Key::Char('2'), Key::Char('3'), Key::Enter]
        );
    }

    #[test]
    fn osc_replies_are_stripped_including_split_st_and_bel() {
        let mut parser = KeyParser::new();
        assert!(keys(&mut parser, b"\x1b]11;rgb:1e1e/1e1e/1e1e\x1b\\").is_empty());
        assert_eq!(
            keys(&mut parser, b"\x1b]11;rgb:0000/0000/0000\x07k"),
            vec![Key::Char('k')]
        );

        // Split right between ESC and backslash of ST.
        assert!(keys(&mut parser, b"\x1b]11;rgb:ffff/ffff/ffff\x1b").is_empty());
        assert!(!parser.escape_pending());
        assert_eq!(keys(&mut parser, b"\\a"), vec![Key::Char('a')]);

        // Ctrl+C interrupts an unterminated OSC sequence.
        assert!(keys(&mut parser, b"\x1b]11;partial").is_empty());
        assert_eq!(keys(&mut parser, b"\x03"), vec![Key::CtrlC]);
    }

    #[test]
    fn parses_csi_and_ss3_arrows() {
        for (sequence, expected) in [
            (&b"\x1b[A"[..], Key::Up),
            (&b"\x1b[B"[..], Key::Down),
            (&b"\x1b[C"[..], Key::Right),
            (&b"\x1b[D"[..], Key::Left),
            (&b"\x1bOA"[..], Key::Up),
            (&b"\x1bOB"[..], Key::Down),
            (&b"\x1bOC"[..], Key::Right),
            (&b"\x1bOD"[..], Key::Left),
            (&b"\x1b[1;1A"[..], Key::Up),
            (&b"\x1b[1;5A"[..], Key::Up),
            (&b"\x1b[1;5B"[..], Key::Down),
        ] {
            let mut parser = KeyParser::new();
            assert_eq!(keys(&mut parser, sequence), vec![expected], "{sequence:?}");
        }
    }

    #[test]
    fn parses_tilde_navigation_keys() {
        for (sequence, expected) in [
            (&b"\x1b[5~"[..], Key::PageUp),
            (&b"\x1b[6~"[..], Key::PageDown),
            (&b"\x1b[H"[..], Key::Home),
            (&b"\x1b[F"[..], Key::End),
            (&b"\x1b[1~"[..], Key::Home),
            (&b"\x1b[7~"[..], Key::Home),
            (&b"\x1b[4~"[..], Key::End),
            (&b"\x1b[8~"[..], Key::End),
            (&b"\x1b[3~"[..], Key::Delete),
        ] {
            let mut parser = KeyParser::new();
            assert_eq!(keys(&mut parser, sequence), vec![expected], "{sequence:?}");
        }
        let mut parser = KeyParser::new();
        assert!(keys(&mut parser, b"\x1b[2~").is_empty());
    }

    #[test]
    fn parses_kitty_csi_u_keys() {
        for (sequence, expected) in [
            (&b"\x1b[57352u"[..], Key::Up),
            (&b"\x1b[57353u"[..], Key::Down),
            (&b"\x1b[57350u"[..], Key::Left),
            (&b"\x1b[57351u"[..], Key::Right),
            (&b"\x1b[57354u"[..], Key::PageUp),
            (&b"\x1b[57355u"[..], Key::PageDown),
            (&b"\x1b[57356u"[..], Key::Home),
            (&b"\x1b[57357u"[..], Key::End),
            (&b"\x1b[57349u"[..], Key::Delete),
            (&b"\x1b[13u"[..], Key::Enter),
            (&b"\x1b[27u"[..], Key::Esc),
            (&b"\x1b[32u"[..], Key::Space),
            (&b"\x1b[97;5u"[..], Key::CtrlA),
            (&b"\x1b[99;5u"[..], Key::CtrlC),
            (&b"\x1b[100;5u"[..], Key::CtrlD),
            (&b"\x1b[102;5u"[..], Key::CtrlF),
            (&b"\x1b[115u"[..], Key::Char('s')),
        ] {
            let mut parser = KeyParser::new();
            assert_eq!(keys(&mut parser, sequence), vec![expected], "{sequence:?}");
        }
    }

    #[test]
    fn parses_sgr_mouse() {
        let mut parser = KeyParser::new();
        assert_eq!(
            keys(&mut parser, b"\x1b[<64;5;7M\x1b[<65;5;7M\x1b[<0;4;9M"),
            vec![
                Key::MouseWheelUp,
                Key::MouseWheelDown,
                Key::Click { col: 4, row: 9 },
            ]
        );
        // Release and drag events carry no wizard meaning.
        assert!(keys(&mut parser, b"\x1b[<0;4;9m\x1b[<32;4;9M").is_empty());
    }

    #[test]
    fn buffers_sequences_split_across_pushes() {
        let mut parser = KeyParser::new();
        assert!(keys(&mut parser, b"\x1b").is_empty());
        assert_eq!(keys(&mut parser, b"[A"), vec![Key::Up]);

        assert!(keys(&mut parser, b"\x1b[5").is_empty());
        assert_eq!(keys(&mut parser, b"~"), vec![Key::PageUp]);

        assert!(keys(&mut parser, b"\x1b[<64;12").is_empty());
        assert_eq!(keys(&mut parser, b";3M"), vec![Key::MouseWheelUp]);

        assert!(keys(&mut parser, b"\x1b[5735").is_empty());
        assert_eq!(keys(&mut parser, b"2u"), vec![Key::Up]);
    }

    #[test]
    fn buffers_utf8_split_across_pushes() {
        let mut parser = KeyParser::new();
        let bytes = "é".as_bytes();
        assert!(keys(&mut parser, &bytes[..1]).is_empty());
        assert_eq!(keys(&mut parser, &bytes[1..]), vec![Key::Char('é')]);

        let emoji = "👩‍👩‍👧‍👧".as_bytes();
        let mut parser = KeyParser::new();
        let mut collected = Vec::new();
        for byte in emoji {
            collected.extend(keys(&mut parser, &[*byte]));
        }
        let expected: Vec<Key> = "👩‍👩‍👧‍👧".chars().map(Key::Char).collect();
        assert_eq!(collected, expected, "split UTF-8 decoded byte by byte");
    }

    #[test]
    fn flushes_lone_escape_and_swallows_unknown_sequences() {
        let mut parser = KeyParser::new();
        assert!(keys(&mut parser, b"\x1b").is_empty());
        assert_eq!(parser.flush(), vec![Key::Esc]);
        assert!(parser.flush().is_empty());

        let mut parser = KeyParser::new();
        assert!(keys(&mut parser, b"\x1b[1").is_empty());
        assert!(parser.flush().is_empty());

        let mut parser = KeyParser::new();
        assert!(keys(&mut parser, b"\x1b[99z").is_empty());
        assert_eq!(keys(&mut parser, b"a"), vec![Key::Char('a')]);

        let mut parser = KeyParser::new();
        assert!(keys(&mut parser, b"\x1b[?25l").is_empty());
        assert!(keys(&mut parser, b"\x1bx").is_empty());
    }

    #[test]
    fn parses_a_double_escape_as_two_esc_keys() {
        let mut parser = KeyParser::new();
        assert_eq!(keys(&mut parser, b"\x1b\x1b"), vec![Key::Esc, Key::Esc]);

        let mut parser = KeyParser::new();
        assert_eq!(
            keys(&mut parser, b"\x1b\x1b\x1b[A"),
            vec![Key::Esc, Key::Esc, Key::Up]
        );

        // Byte-at-a-time delivery of the same double tap.
        let mut parser = KeyParser::new();
        assert!(keys(&mut parser, b"\x1b").is_empty());
        assert_eq!(keys(&mut parser, b"\x1b"), vec![Key::Esc, Key::Esc]);

        // A double tap followed by ordinary text keeps the text.
        let mut parser = KeyParser::new();
        assert_eq!(
            keys(&mut parser, b"\x1b\x1bx"),
            vec![Key::Esc, Key::Esc, Key::Char('x')]
        );
    }

    #[test]
    fn double_escape_keeps_a_trailing_partial_sequence() {
        // `ESC ESC ESC [` is Esc, Esc, then the partial CSI for the following
        // `B`: the incomplete sequence stays buffered instead of being eaten.
        let mut parser = KeyParser::new();
        assert_eq!(
            keys(&mut parser, b"\x1b\x1b\x1b["),
            vec![Key::Esc, Key::Esc]
        );
        assert_eq!(keys(&mut parser, b"B"), vec![Key::Down]);

        // `ESC ESC [` keeps the second ESC as the CSI introducer.
        let mut parser = KeyParser::new();
        assert_eq!(keys(&mut parser, b"\x1b\x1b["), vec![Key::Esc]);
        assert_eq!(keys(&mut parser, b"B"), vec![Key::Down]);

        // Whole-read CSI after a double tap.
        let mut parser = KeyParser::new();
        assert_eq!(keys(&mut parser, b"\x1b\x1b[A"), vec![Key::Esc, Key::Up]);
        assert_eq!(
            keys(&mut parser, b"\x1b\x1b[1;5B"),
            vec![Key::Esc, Key::Down]
        );
    }

    fn rows(count: usize) -> Vec<Row> {
        (0..count)
            .map(|index| Row::new(format!("row{index}")))
            .collect()
    }

    #[test]
    fn select_wraps_pages_and_tracks_scroll() {
        let mut select = Select::new(rows(5));
        assert_eq!(select.len(), 5);
        assert!(!select.is_empty());

        select.up(3);
        assert_eq!(select.selected, 4);
        assert_eq!(select.scroll_top(), 2);

        select.down(3);
        assert_eq!(select.selected, 0);
        assert_eq!(select.scroll_top(), 0);

        select.page(1, 2);
        assert_eq!(select.selected, 2);
        select.page(1, 2);
        assert_eq!(select.selected, 4);
        select.page(1, 2);
        assert_eq!(select.selected, 4, "paging clamps at the end");
        select.page(-1, 2);
        assert_eq!(select.selected, 2);

        select.end(2);
        assert_eq!(select.selected, 4);
        assert_eq!(select.scroll_top(), 3);
        assert_eq!(select.view_start(2), 3);
        assert_eq!(select.view_start(5), 0);
        assert_eq!(
            select.selected_row().map(|row| row.label.as_str()),
            Some("row4")
        );
        select.home();
        assert_eq!(select.selected, 0);
        assert_eq!(select.scroll_top(), 0);

        select.click(3, 2);
        assert_eq!(select.selected, 3);
        select.click(99, 2);
        assert_eq!(select.selected, 3);

        let view = select.view(2);
        assert_eq!(view.len(), 2);
        assert!(view[0].marker || view[1].marker);
        assert_eq!(view.iter().filter(|row| row.marker).count(), 1);
        assert!(Select::new(Vec::new()).view(3).is_empty());
        assert!(select.view(0).is_empty());
    }

    #[test]
    fn select_view_right_aligns_notes() {
        let mut select = Select::new(vec![
            Row::new("OpenAI").with_note("8 models"),
            Row::new("OpenRouter").with_note("24 models"),
        ]);
        select.down(4);
        let view = select.view(4);
        let first = view[0].line(24);
        assert_eq!(width_of(&first), 24);
        assert!(first.starts_with("  OpenAI"));
        assert!(first.ends_with("8 models"));
        assert!(view[1].line(24).starts_with("› "));
        assert_eq!(view[1].line(24), "› OpenRouter   24 models");
    }

    fn models() -> Vec<MultiRow> {
        vec![
            MultiRow::new("gpt-4.1").with_note("1M"),
            MultiRow::new("gpt-4.1-mini").with_note("1M"),
            MultiRow::new("o3").with_note("200K"),
            MultiRow::new("llama-3-70b").mark_registered(),
        ]
    }

    #[test]
    fn multi_select_filters_and_keeps_state() {
        let mut list = MultiSelect::new(models());
        assert_eq!(list.len(), 4);
        assert_eq!(list.available_count(), 4);

        list.toggle();
        list.down();
        list.toggle_tab();
        assert_eq!(list.selected_count(), 2);

        list.set_query("GPT-4.1");
        assert_eq!(list.query(), "GPT-4.1");
        assert_eq!(list.visible_rows().len(), 2);
        assert_eq!(list.selected_count(), 2, "selection survives filtering");
        assert_eq!(list.footer(), "2 selected · 4 available");

        list.set_query("o3");
        list.select_all_filtered();
        assert_eq!(list.selected_count(), 3);
        list.set_query("GPT-4.1");
        list.clear_selection();
        assert_eq!(list.selected_count(), 0);

        list.set_query("");
        assert_eq!(list.visible_rows().len(), 4);
        list.click(2);
        list.toggle();
        assert_eq!(list.selected_count(), 1);
        assert!(list.rows[2].checked);
    }

    #[test]
    fn multi_select_navigation_and_view() {
        let mut list = MultiSelect::new(models());
        list.up();
        assert_eq!(list.selected, 3);
        list.down();
        assert_eq!(list.selected, 0);
        list.page(1, 3);
        assert_eq!(list.selected, 3);
        list.home();
        assert_eq!(list.selected, 0);
        list.end();
        assert_eq!(list.selected, 3);
        list.click(99);
        assert_eq!(list.selected, 3);

        list.set_query("gpt");
        let view = list.view(4);
        assert_eq!(view.len(), 2);
        for row in &view {
            assert!(row.label.starts_with("gpt"));
        }
        assert!(view[0].marker);
        assert_eq!(view.iter().filter(|row| row.marker).count(), 1);

        list.set_query("");
        let view = list.view(2);
        assert_eq!(view.len(), 2);
        assert!(view[0].marker);
        assert_eq!(view[0].checkbox, Some(false));

        list.end();
        let view = list.view(2);
        assert!(!view[0].marker);
        assert!(view[1].marker);
        assert!(view[1].note.contains("registered"));

        assert!(MultiSelect::new(Vec::new()).view(3).is_empty());
        assert!(list.view(0).is_empty());
    }

    #[test]
    fn text_input_edits_whole_graphemes() {
        let mut input = TextInput::new();
        input.insert_str("e\u{301}x");
        assert_eq!(input.value(), "e\u{301}x");
        input.left();
        assert_eq!(input.cursor, 3, "cursor sits before x, after the cluster");
        input.backspace();
        assert_eq!(input.value(), "x");
        assert_eq!(input.cursor, 0);

        input.end();
        input.insert('\u{301}');
        assert_eq!(input.value(), "x\u{301}");
        input.backspace();
        assert!(input.value().is_empty(), "cluster removed as a unit");

        input.clear();
        assert!(input.is_empty());
        let family = "👩‍👩‍👧‍👧";
        input.insert_str(family);
        input.backspace();
        assert!(input.value().is_empty(), "family emoji removed as one unit");

        input.set("abc");
        assert_eq!(input.cursor, 3);
        input.home();
        input.delete();
        assert_eq!(input.value(), "bc");
        assert_eq!(input.cursor, 0);
        input.right();
        assert_eq!(input.cursor, 1);
        input.insert('Z');
        assert_eq!(input.value(), "bZc");
    }

    #[test]
    fn secret_input_masks_and_redacts() {
        let mut secret = SecretInput::new();
        secret.insert_str("sk-test-123");
        assert_eq!(secret.expose(), "sk-test-123");
        let masked = secret.masked();
        assert_eq!(masked, "•".repeat(11));
        assert!(!masked.contains("sk-test"));
        assert_eq!(secret.masked_cursor(), 11);
        secret.home();
        assert_eq!(secret.masked_cursor(), 0);
        let debug = format!("{secret:?}");
        assert!(!debug.contains("sk-test"));
        assert_eq!(debug, "<redacted>");
        secret.end();
        secret.backspace();
        assert_eq!(secret.expose(), "sk-test-12");
        secret.set("abc");
        assert_eq!(secret.masked(), "•••");
        secret.clear();
        assert!(secret.is_empty());
    }

    #[test]
    fn confirm_defaults_to_cancel_and_toggles() {
        let mut confirm = Confirm::new();
        assert_eq!(confirm.selected(), 0);
        assert!(confirm.is_cancel());
        confirm.up();
        assert!(!confirm.is_cancel());
        confirm.down();
        assert!(confirm.is_cancel());
        confirm.down();
        assert!(!confirm.is_cancel());
    }

    fn settings() -> Vec<SettingsRow> {
        vec![
            SettingsRow::new("Name", "OpenRouter"),
            SettingsRow::new("Protocol", "Chat Completions"),
            SettingsRow::action("Test connection"),
        ]
    }

    #[test]
    fn settings_list_navigates_and_renders_actions() {
        let mut list = SettingsList::new(settings());
        assert_eq!(list.len(), 3);
        list.up(3);
        assert_eq!(list.selected, 2);
        assert_eq!(
            list.selected_row().map(|row| row.label.as_str()),
            Some("Test connection")
        );
        list.down(3);
        assert_eq!(list.selected, 0);
        list.page(1, 2);
        assert_eq!(list.selected, 2);
        list.home();
        list.end(3);
        assert_eq!(list.scroll_top(), 0);
        assert_eq!(list.view_start(2), 1);

        let view = list.view(3);
        assert_eq!(view.len(), 3);
        assert!(view[2].marker);
        assert!(view[2].note.is_empty(), "action rows have no value column");
        let line = view[0].line(24);
        assert_eq!(width_of(&line), 24);
        assert!(line.starts_with("  Name"));
        assert!(line.ends_with("OpenRouter"));
        list.click(1, 3);
        assert_eq!(list.scroll_top(), 0);
        assert_eq!(list.selected, 1);
        assert!(list.view(0).is_empty());
        assert!(SettingsList::new(Vec::new()).selected_row().is_none());
    }

    #[test]
    fn fit_and_pad_respect_cell_budgets() {
        let samples = [
            "",
            "a",
            "OpenRouter",
            "https://openrouter.ai/api/v1",
            "👩‍👩‍👧‍👧 family",
            "éééé",
            "1M",
        ];
        for width in [1usize, 2, 5, 80] {
            for text in samples {
                let fitted = fit(text, width);
                assert!(
                    width_of(&fitted) <= width,
                    "fit({text:?}, {width}) = {fitted:?}"
                );
                assert!(!fitted.is_empty() || text.is_empty() || width == 0);
                for value in samples {
                    let padded = pad(text, value, width);
                    assert!(
                        width_of(&padded) <= width,
                        "pad({text:?}, {value:?}, {width}) = {padded:?}"
                    );
                }
            }
        }
        assert_eq!(fit("OpenRouter", 80), "OpenRouter");
        assert_eq!(fit("OpenRouter", 4), "Ope…");
        assert_eq!(width_of(&fit("OpenRouter", 4)), 4);
        assert_eq!(pad("Name", "OpenRouter", 20), "Name      OpenRouter");
        assert_eq!(pad("", "", 5), "");
        assert_eq!(pad("label", "", 3), "la…");
        assert_eq!(fit("abc", 0), "");
        assert_eq!(pad("abc", "def", 0), "");
    }

    #[test]
    fn view_indexed_and_view_start_stay_in_sync_across_visible_sizes_and_end() {
        let mut select = Select::new(rows(12));
        for _ in 0..9 {
            select.down(8);
        }
        assert_eq!(select.selected, 9);
        assert_eq!(select.scroll_top(), 2);
        // Rendering all rows starts at 0 even when `top` was advanced for a
        // smaller visible window.
        assert_eq!(select.view_start(12), 0);
        let all = select.view_indexed(12);
        assert_eq!(all.len(), 12);
        assert_eq!(all[0].0, 0);
        assert_eq!(all[9].0, 9);
        assert!(all[9].1.marker);

        // `end(visible)` updates `top` so subsequent `up` does not jump.
        select.home();
        select.end(4);
        assert_eq!(select.scroll_top(), 8);
        assert_eq!(select.view_start(4), 8);
        let window = select.view_indexed(4);
        assert_eq!(
            window.iter().map(|(index, _)| *index).collect::<Vec<_>>(),
            vec![8, 9, 10, 11]
        );
        select.up(4);
        assert_eq!(select.selected, 10);
        assert_eq!(select.scroll_top(), 8);

        // Same invariant holds for `SettingsList`.
        let mut list = SettingsList::new(
            (0..14)
                .map(|index| SettingsRow::new(format!("Row {index}"), format!("Val {index}")))
                .collect(),
        );
        for _ in 0..10 {
            list.down(8);
        }
        assert_eq!(list.view_start(14), 0);
        let all = list.view_indexed(14);
        assert_eq!(all[0].0, 0);
        assert_eq!(all[10].0, 10);
        assert!(all[10].1.marker);
        list.home();
        list.end(8);
        assert_eq!(list.scroll_top(), 6);
        assert_eq!(list.view_start(8), 6);

        // `MultiSelect::view_start` tracks filtered selection bounds.
        let mut multi = MultiSelect::new(
            (0..12)
                .map(|index| MultiRow::new(format!("model-{index:02}")))
                .collect(),
        );
        multi.end();
        assert_eq!(multi.view_start(8), 4);
        multi.set_query("model-1");
        assert_eq!(multi.visible_indices().len(), 2);
        multi.end();
        assert_eq!(multi.view_start(8), 0);
    }

    #[test]
    fn pad_column_aligns_close_on_wide_terminals_and_fits_narrow_widths() {
        let col = pair_column(&["Display name", "Model ID", "API protocol", "Enabled"]);
        assert_eq!(col, "Display name".len() + COLUMN_GAP);

        // Wide terminals keep fields and values close together, aligned on `col`.
        let r1 = pad_column("Display name", "Unset", col, 200);
        let r2 = pad_column("Model ID", "deepseek-ai/deepseek-v4.1-flash-1017", col, 200);
        let r3 = pad_column("Enabled", "Enabled", col, 200);
        assert_eq!(r1, "Display name    Unset");
        assert_eq!(r2, "Model ID        deepseek-ai/deepseek-v4.1-flash-1017");
        assert_eq!(r3, "Enabled         Enabled");
        assert_eq!(r1.rfind("Unset"), r2.find("deepseek-ai"));
        assert_eq!(r1.rfind("Unset"), r3.rfind("Enabled"));

        // Long values still use the wide terminal's full remaining space.
        let long_url = "https://gateway.example.com/openai/compatible/v1/chat/completions/custom";
        let wide = pad_column("Base URL", long_url, col, 200);
        assert!(
            wide.ends_with(long_url),
            "no premature truncation: {wide:?}"
        );
        assert_eq!(wide.find("https://"), Some(col));

        // Outlier label longer than MAX_LABEL_COLUMN uses a local gap without
        // pushing short sibling rows out past MAX_LABEL_COLUMN + COLUMN_GAP.
        let giant = "x".repeat(MAX_LABEL_COLUMN + 15);
        let capped = pair_column(&["Short", &giant]);
        assert_eq!(capped, MAX_LABEL_COLUMN + COLUMN_GAP);
        let outlier = pad_column(&giant, "128K", capped, 200);
        assert_eq!(outlier, format!("{giant}    128K"));

        // Narrow terminals tighten the gap before truncating, and never exceed
        // `width` for any width or multi-byte input.
        let tight = pad_column("Display name", "Unset", col, 18);
        assert_eq!(tight, "Display name Unset");
        assert_eq!(width_of(&tight), 18);
        for (label, value) in [
            ("Display name", "Unset"),
            ("Àcme 界", "Unsupported ●•"),
            ("🇮🇩 label", "https://example.com/very/long/path"),
            ("e\u{301}e\u{301}", "val"),
            ("", "only"),
            ("only", ""),
        ] {
            for width in 0..=40 {
                let rendered = pad_column(label, value, col, width);
                assert!(
                    width_of(&rendered) <= width,
                    "pad_column({label:?}, {value:?}, {col}, {width}) = {rendered:?}"
                );
            }
        }
    }
}
