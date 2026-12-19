//! Secret scrubbing and peer-text sanitization.

use serde_json::Value;
use std::sync::{Arc, RwLock};

/// Marker substituted for known literal secrets.
pub const REDACTED: &str = "[redacted]";

/// Removes terminal escape sequences and non-printable control characters from
/// untrusted peer text.
///
/// Keeps newlines and tabs, normalizes carriage returns to newlines, strips
/// ANSI CSI/OSC escape sequences and drops all other C0/C1 control characters so
/// untrusted strings cannot drive the terminal.
pub fn sanitize_text(text: &str) -> String {
    let mut output = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\u{1b}' => {
                // Skip an ANSI escape sequence without interpreting it.
                match chars.peek().copied() {
                    Some('[') => {
                        chars.next();
                        for next in chars.by_ref() {
                            if ('\u{40}'..='\u{7e}').contains(&next) {
                                break;
                            }
                        }
                    }
                    Some(']') => {
                        chars.next();
                        while let Some(next) = chars.next() {
                            if next == '\u{07}' {
                                break;
                            }
                            if next == '\u{1b}' && chars.peek().copied() == Some('\\') {
                                chars.next();
                                break;
                            }
                        }
                    }
                    Some(_) => {
                        chars.next();
                    }
                    None => {}
                }
            }
            '\r' => {
                if chars.peek().copied() == Some('\n') {
                    chars.next();
                }
                output.push('\n');
            }
            '\n' | '\t' => output.push(ch),
            c if c < ' ' || c == '\u{7f}' || ('\u{80}'..='\u{9f}').contains(&c) => {}
            c => output.push(c),
        }
    }
    output
}

/// Collapses text into a single sanitized line, truncating to `limit` chars.
pub fn sanitize_line(text: &str, limit: usize) -> String {
    let cleaned = sanitize_text(text);
    let mut line = String::with_capacity(cleaned.len().min(limit));
    let mut count = 0usize;
    let mut last_space = false;
    for ch in cleaned.chars() {
        let normal = if ch.is_whitespace() { ' ' } else { ch };
        if normal == ' ' {
            if last_space || line.is_empty() {
                continue;
            }
            last_space = true;
        } else {
            last_space = false;
        }
        if count >= limit {
            break;
        }
        line.push(normal);
        count += 1;
    }
    line.trim_end().to_string()
}

/// Scrubs known literal secret values from peer text.
///
/// Secrets are matched literally and longest-first. This is a defense against
/// accidental reflection of credentials; it cannot prevent a malicious peer
/// from encoding or exfiltrating data it already possesses.
///
/// Clones share their registration table, so a long-lived session and its
/// credential source can register rotated tokens (access and refresh) without
/// rebuilding the session. Registration is internal-only and cheap; scrubbing
/// never performs I/O or holds a lock while running.
#[derive(Clone, Default)]
pub struct Redactor {
    secrets: Arc<RwLock<Vec<String>>>,
}

impl std::fmt::Debug for Redactor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let count = self.secrets.read().map(|guard| guard.len()).unwrap_or(0);
        f.debug_struct("Redactor").field("secrets", &count).finish()
    }
}

impl Redactor {
    /// Empty redactor (no secrets configured).
    pub fn new() -> Self {
        Self::default()
    }

    /// Builds a redactor from an iterator of secret values.
    pub fn with_secrets<I, S>(secrets: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        let mut redactor = Self::new();
        for secret in secrets {
            redactor.add(secret);
        }
        redactor
    }

    /// Registers a literal secret value. Empty strings are ignored.
    pub fn add(&mut self, secret: impl Into<String>) {
        self.include(secret);
    }

    /// Registers a literal secret on a shared clone. Empty strings and
    /// duplicates are ignored; secrets stay sorted longest-first.
    pub fn include(&self, secret: impl Into<String>) {
        let secret = secret.into();
        if secret.is_empty() {
            return;
        }
        let mut secrets = self
            .secrets
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if secrets.iter().any(|known| known == &secret) {
            return;
        }
        secrets.push(secret);
        secrets.sort_by_key(|secret| std::cmp::Reverse(secret.len()));
    }

    /// Snapshot of registered secrets, longest-first.
    fn snapshot(&self) -> Vec<String> {
        self.secrets
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// Replaces every registered secret literal in `text`.
    pub fn scrub(&self, text: &str) -> String {
        let secrets = self.snapshot();
        scrub_literals(&secrets, text)
    }

    /// Replaces registered secrets in every string value of a JSON tree.
    pub fn scrub_value(&self, value: &mut Value) {
        let secrets = self.snapshot();
        if secrets.is_empty() {
            return;
        }
        scrub_value_with(&secrets, value);
    }
}

fn scrub_literals(secrets: &[String], text: &str) -> String {
    if secrets.is_empty() {
        return text.to_string();
    }
    let mut output = text.to_string();
    for secret in secrets {
        if !secret.is_empty() && output.contains(secret.as_str()) {
            output = output.replace(secret.as_str(), REDACTED);
        }
    }
    output
}

fn scrub_value_with(secrets: &[String], value: &mut Value) {
    match value {
        Value::String(text) => {
            let scrubbed = scrub_literals(secrets, text);
            *text = scrubbed;
        }
        Value::Array(items) => {
            for item in items {
                scrub_value_with(secrets, item);
            }
        }
        Value::Object(map) => {
            let old = std::mem::take(map);
            for (key, mut item) in old {
                scrub_value_with(secrets, &mut item);
                map.insert(scrub_literals(secrets, &key), item);
            }
        }
        _ => {}
    }
}

/// Caps a string to `limit` bytes on a UTF-8 character boundary, returning
/// whether truncation happened. Reserves room for `marker` inside the limit.
pub fn truncate_with_marker(text: &str, limit: usize, marker: &str) -> (String, bool) {
    if text.len() <= limit {
        return (text.to_string(), false);
    }
    if limit <= marker.len() {
        let mut cut = limit;
        while cut > 0 && !text.is_char_boundary(cut) {
            cut -= 1;
        }
        return (text[..cut].to_string(), true);
    }
    let budget = limit - marker.len();
    let mut cut = budget;
    while cut > 0 && !text.is_char_boundary(cut) {
        cut -= 1;
    }
    let mut output = String::with_capacity(cut + marker.len());
    output.push_str(&text[..cut]);
    output.push_str(marker);
    (output, true)
}

/// Appends `piece` to `buffer` while staying inside `limit` bytes including a
/// trailing truncation marker. Returns `true` if truncation occurred.
pub fn append_bounded(buffer: &mut String, piece: &str, limit: usize, marker: &str) -> bool {
    if buffer.len() >= limit {
        return true;
    }
    let remaining = limit - buffer.len();
    if piece.len() <= remaining {
        buffer.push_str(piece);
        return false;
    }
    let budget = if remaining > marker.len() {
        remaining - marker.len()
    } else {
        0
    };
    let mut cut = budget;
    while cut > 0 && !piece.is_char_boundary(cut) {
        cut -= 1;
    }
    buffer.push_str(&piece[..cut]);
    if buffer.len() + marker.len() <= limit {
        buffer.push_str(marker);
    }
    true
}
