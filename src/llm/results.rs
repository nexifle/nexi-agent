//! Central cap for model-facing tool results.
//!
//! One result that exceeds the configured cap is stored under
//! `<session_dir>/tool-results/` and the model receives a bounded preview with a
//! handle it can page or search with `read_result`.

use crate::commands::log::{MAX_OUTPUT_LIMIT as MAX_LIMIT, MIN_OUTPUT_LIMIT as MIN_LIMIT};
use anyhow::{Context, Result, bail, ensure};
use rust_agent_tool::{ImagePart, ToolError, ToolOutput, ToolSpec};
use serde_json::{Value, json};
use std::{
    fs::{self, OpenOptions},
    io::{Read, Write},
    os::unix::fs::{DirBuilderExt, OpenOptionsExt},
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
};

/// Default byte cap for one model-facing tool result.
pub(crate) const DEFAULT_LIMIT: usize = 64 * 1024;
/// Stored full results live in this subdirectory of the session directory.
const DIRECTORY: &str = "tool-results";
/// Every handle starts with this prefix, so it never starts with a dot.
const HANDLE_PREFIX: &str = "result-";
/// Call id bytes kept in one handle.
const HANDLE_SEGMENT_MAX: usize = 48;
/// Longest handle `read_result` accepts.
const HANDLE_MAX: usize = 128;
/// Collision suffixes tried before the store keeps the preview without a
/// handle instead of refusing the tool result.
const HANDLE_ATTEMPTS: usize = 1000;
/// Largest stored result `read_result` loads into memory.
const MAX_STORED: u64 = 4 * 1024 * 1024;
/// Default page size for `read_result`.
const DEFAULT_PAGE: usize = 8 * 1024;
/// Largest page `read_result` returns.
const MAX_PAGE: usize = 64 * 1024;
/// Matching lines `read_result` returns when the call does not ask for more.
const DEFAULT_MATCHES: usize = 50;
/// Most matching lines one `read_result` query returns.
const MAX_MATCHES: usize = 200;
/// A query matches a line on its first bytes only.
const SEARCH_LINE_SCANNED: usize = 64 * 1024;
/// A matching line is reported from its first bytes only.
const SEARCH_LINE_SHOWN: usize = 400;

/// Per-session store shared by every agent of one team. Reading a session must
/// not create directories, so the store only remembers the session directory
/// and creates `tool-results/` on the first stored result.
#[derive(Clone)]
pub(crate) struct ResultStore(Arc<Inner>);

struct Inner {
    state: Mutex<State>,
    limit: AtomicUsize,
}

#[derive(Default)]
struct State {
    directory: Option<crate::storage::SessionDir>,
}

impl Default for ResultStore {
    fn default() -> Self {
        Self(Arc::new(Inner {
            state: Mutex::new(State::default()),
            limit: AtomicUsize::new(DEFAULT_LIMIT),
        }))
    }
}

impl ResultStore {
    /// Remembers the session directory without creating it. A session keeps
    /// one directory, so attaching another one is an error.
    pub(crate) fn attach(&self, directory: &crate::storage::SessionDir) -> Result<()> {
        let mut state = self.0.state.lock().unwrap();
        if let Some(existing) = &state.directory {
            ensure!(
                existing.path() == directory.path(),
                "Result store is already attached to another session"
            );
            return Ok(());
        }
        state.directory = Some(directory.clone());
        Ok(())
    }

    /// Sets the byte cap for one model-facing tool result. Every agent of the
    /// session shares the store, so children inherit it.
    pub(crate) fn set_limit(&self, bytes: usize) {
        self.0
            .limit
            .store(bytes.clamp(MIN_LIMIT, MAX_LIMIT), Ordering::Relaxed);
    }

    pub(crate) fn limit(&self) -> usize {
        self.0
            .limit
            .load(Ordering::Relaxed)
            .clamp(MIN_LIMIT, MAX_LIMIT)
    }

    /// Caps one model-facing result, storing the full text when a session
    /// directory is attached. A failed store never fails the tool call: the
    /// preview is returned without a handle instead.
    pub(crate) fn cap(&self, tool: &str, call_id: &str, output: ToolOutput) -> ToolOutput {
        let limit = self.limit();
        let text = output.content();
        if text.len() <= limit {
            return output;
        }
        let handle = self.store(call_id, text);
        let preview = preview(text, tool, limit, handle.as_deref());
        let mut capped = if output.is_error() {
            ToolOutput::error_text(preview)
        } else {
            ToolOutput::text(preview)
        };
        for image in output.images() {
            capped = capped.with_image(ImagePart::new(image.media_type(), image.bytes().to_vec()));
        }
        capped
    }

    /// Writes the full text as a new private file and returns its handle. The
    /// handle is a plain file name inside the store directory.
    fn store(&self, call_id: &str, text: &str) -> Option<String> {
        let directory = self.0.state.lock().unwrap().directory.clone()?;
        let root = directory.writable_path().ok()?.join(DIRECTORY);
        if !root.try_exists().ok()? {
            match fs::DirBuilder::new().mode(0o700).create(&root) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(_) => return None,
            }
        }
        // Refuse a symlink or a file where the store directory belongs.
        if !root.symlink_metadata().ok()?.is_dir() {
            return None;
        }
        let segment = handle_segment(call_id);
        for attempt in 1..=HANDLE_ATTEMPTS {
            let handle = if attempt == 1 {
                format!("{HANDLE_PREFIX}{segment}")
            } else {
                format!("{HANDLE_PREFIX}{segment}-{attempt}")
            };
            let path = root.join(&handle);
            let mut file = match OpenOptions::new()
                .create_new(true)
                .write(true)
                .mode(0o600)
                .open(&path)
            {
                Ok(file) => file,
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(_) => return None,
            };
            if file.write_all(text.as_bytes()).is_err() || file.flush().is_err() {
                let _ = fs::remove_file(&path);
                return None;
            }
            return Some(handle);
        }
        None
    }

    /// Runs one `read_result` call. Every failure returns an error text the
    /// model can recover from, never a failed batch.
    pub(crate) fn read(&self, input: &Value) -> ToolOutput {
        match self.try_read(input) {
            Ok(text) => ToolOutput::text(text),
            Err(error) => ToolOutput::error_text(error.to_string()),
        }
    }

    fn try_read(&self, input: &Value) -> Result<String> {
        let args = input.as_object().context("Expected a JSON object")?;
        for key in args.keys() {
            ensure!(
                matches!(
                    key.as_str(),
                    "handle" | "offset" | "limit" | "query" | "max_matches"
                ),
                "Unknown argument: {key}"
            );
        }
        let handle = input["handle"]
            .as_str()
            .filter(|handle| !handle.trim().is_empty())
            .context("Expected a non-empty handle")?;
        validate_handle(handle)?;
        let query = arg::<String>(input, "query")?;
        if let Some(query) = &query {
            ensure!(!query.trim().is_empty(), "Expected a non-empty query");
            ensure!(
                input.get("offset").is_none() && input.get("limit").is_none(),
                "query cannot be combined with offset or limit"
            );
        } else {
            ensure!(
                input.get("max_matches").is_none(),
                "max_matches needs a query"
            );
        }
        // Validate every argument before touching the store directory.
        let query = query.as_deref().map(str::trim);
        let max_matches = match query {
            Some(_) => {
                let max_matches = arg::<usize>(input, "max_matches")?.unwrap_or(DEFAULT_MATCHES);
                ensure!(
                    (1..=MAX_MATCHES).contains(&max_matches),
                    "max_matches must be between 1 and {MAX_MATCHES}"
                );
                max_matches
            }
            None => 0,
        };
        let offset = arg::<usize>(input, "offset")?.unwrap_or(0);
        let limit = arg::<usize>(input, "limit")?.unwrap_or(DEFAULT_PAGE);
        if query.is_none() {
            ensure!(
                (1..=MAX_PAGE).contains(&limit),
                "limit must be between 1 and {MAX_PAGE}"
            );
        }
        let text = self.load(handle)?;
        Ok(match query {
            Some(query) => search(&text, handle, query, max_matches),
            None => page(&text, handle, offset, limit),
        })
    }

    /// Loads one stored result without creating any directory. Mirrors the
    /// command log reader: `O_NOFOLLOW`, a regular file only, size bounded.
    fn load(&self, handle: &str) -> Result<String> {
        let directory = self
            .0
            .state
            .lock()
            .unwrap()
            .directory
            .clone()
            .context("No session directory is attached; read_result is unavailable")?;
        let root = directory.path().join(DIRECTORY);
        if !root.symlink_metadata().is_ok_and(|meta| meta.is_dir()) {
            bail!("Unknown result handle: {handle}");
        }
        let path = root.join(handle);
        let mut file = match OpenOptions::new()
            .read(true)
            .custom_flags(
                (rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK).bits() as i32,
            )
            .open(&path)
        {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                bail!("Unknown result handle: {handle}")
            }
            Err(error) => {
                return Err(error).with_context(|| format!("Cannot open stored result {handle}"));
            }
        };
        let metadata = file.metadata()?;
        ensure!(metadata.is_file(), "Not a stored result file");
        ensure!(
            metadata.len() <= MAX_STORED,
            "Stored result is too large to read ({} bytes; maximum {MAX_STORED})",
            metadata.len()
        );
        let mut bytes = Vec::with_capacity(metadata.len() as usize);
        (&mut file).take(MAX_STORED + 1).read_to_end(&mut bytes)?;
        ensure!(
            bytes.len() as u64 <= MAX_STORED,
            "Stored result is too large to read (maximum {MAX_STORED} bytes)"
        );
        String::from_utf8(bytes).context("Stored result is not valid UTF-8")
    }
}

/// Schema of the `read_result` tool, shown to the model beside the others.
pub(crate) fn spec() -> Result<ToolSpec, ToolError> {
    ToolSpec::new(
        "read_result",
        "Page or search a stored tool result that was too large for the model. The first line of every result is a JSON metadata object: {\"handle\":\"...\",\"offset\":N,\"next_offset\":N or null,\"total\":N} for a page, or {\"handle\":\"...\",\"query\":\"...\",\"matches\":N,\"more_matches\":bool,\"total\":N} for a query. A page returns the bytes from offset up to limit and stays on UTF-8 boundaries; next_offset is null on the last page. A query lists one line per match as `<byte offset of line start>\\t<text>`, oldest first, and stops after max_matches; a line longer than 64 KiB is matched on its first 64 KiB and shown from its first 400 bytes.",
        json!({
            "type": "object",
            "properties": {
                "handle": {"type": "string", "minLength": 1, "description": "The handle from a truncated tool result footer."},
                "offset": {"type": "integer", "minimum": 0, "default": 0, "description": "Bytes to skip from the start of the stored result."},
                "limit": {"type": "integer", "minimum": 1, "maximum": MAX_PAGE, "default": DEFAULT_PAGE, "description": "Maximum bytes to return."},
                "query": {"type": "string", "minLength": 1, "description": "Literal text to find instead of a page; takes no offset or limit."},
                "max_matches": {"type": "integer", "minimum": 1, "maximum": MAX_MATCHES, "default": DEFAULT_MATCHES, "description": "Most matching lines to return with query. A longer line is matched on its first 64 KiB and shown from its first 400 bytes."}
            },
            "required": ["handle"],
            "additionalProperties": false
        }),
    )
}

fn arg<T: serde::de::DeserializeOwned>(input: &Value, field: &str) -> Result<Option<T>> {
    input
        .get(field)
        .map(|value| T::deserialize(value).with_context(|| format!("Invalid {field}")))
        .transpose()
}

/// Rejects anything that is not a plain file name in the store: separators,
/// parent components, a leading dot, whitespace or control characters and
/// names longer than 128 bytes.
fn validate_handle(handle: &str) -> Result<()> {
    ensure!(!handle.is_empty(), "Expected a non-empty handle");
    ensure!(handle.len() <= HANDLE_MAX, "Invalid result handle");
    ensure!(
        !handle.starts_with('.')
            && !handle.contains("..")
            && !handle.contains('/')
            && !handle.contains('\\')
            && !handle.chars().any(|c| c.is_whitespace() || c.is_control()),
        "Invalid result handle"
    );
    Ok(())
}

/// File name segment derived from a call id: only ASCII alphanumerics, `-` and
/// `_` survive, up to 48 of them, with `result` as the fallback.
fn handle_segment(call_id: &str) -> String {
    let mut segment = String::new();
    for c in call_id.chars() {
        if segment.len() >= HANDLE_SEGMENT_MAX {
            break;
        }
        if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
            segment.push(c);
        }
    }
    if segment.is_empty() {
        segment.push_str("result");
    }
    segment
}

fn marker(tool: &str, omitted: usize, total: usize, cap: usize) -> String {
    format!(
        "\n... [tool result truncated for {tool}: omitted {omitted} of {total} bytes; cap is {cap}]\n"
    )
}

fn footer(handle: &str) -> String {
    format!(
        "\n[Full result saved as handle \"{handle}\". Use read_result with that handle to page it.]"
    )
}

/// Bounded preview: the first and the last bytes of the result around a marker
/// that states the exact omitted byte count, plus the handle footer when the
/// full text was stored. Every cut point is a UTF-8 character boundary and the
/// whole text stays within `cap` bytes whenever the marker and footer fit.
fn preview(text: &str, tool: &str, cap: usize, handle: Option<&str>) -> String {
    let total = text.len();
    let footer = handle.map_or_else(String::new, footer);
    // The omitted byte count is part of the marker, so settle its digits first.
    let mut omitted = total;
    for _ in 0..8 {
        let marker = marker(tool, omitted, total, cap);
        let fixed = marker.len() + footer.len();
        if fixed >= cap {
            return degraded(text, total, cap);
        }
        let budget = cap - fixed;
        let head_budget = budget.div_ceil(2);
        let tail_budget = budget - head_budget;
        let head_end = floor_boundary(text, head_budget);
        let tail_start = ceil_boundary(text, total - tail_budget);
        if tail_start <= head_end {
            return degraded(text, total, cap);
        }
        let remaining = head_end + (total - tail_start);
        let shown_omitted = total - remaining;
        if shown_omitted == omitted {
            return format!(
                "{}{}{}{}",
                &text[..head_end],
                marker,
                &text[tail_start..],
                footer
            );
        }
        omitted = shown_omitted;
    }
    degraded(text, total, cap)
}

/// Fallback for a cap too small for the marker and footer: a short note where
/// it fits, otherwise a plain prefix. Either way the text stays within `cap`.
fn degraded(text: &str, total: usize, cap: usize) -> String {
    let note = format!("\n... [tool result truncated; {total} bytes; cap is {cap}]\n");
    if note.len() < cap {
        let head = floor_boundary(text, cap - note.len());
        return format!("{}{note}", &text[..head]);
    }
    text[..floor_boundary(text, cap)].to_owned()
}

/// Largest character boundary at or before `at`.
fn floor_boundary(text: &str, at: usize) -> usize {
    let mut at = at.min(text.len());
    while !text.is_char_boundary(at) {
        at -= 1;
    }
    at
}

/// Smallest character boundary at or after `at`.
fn ceil_boundary(text: &str, at: usize) -> usize {
    let mut at = at.min(text.len());
    while !text.is_char_boundary(at) {
        at += 1;
    }
    at
}

/// One byte page of a stored result. Both ends move onto UTF-8 boundaries so
/// the page never splits a character or needs a replacement character.
fn page(text: &str, handle: &str, offset: usize, limit: usize) -> String {
    let total = text.len();
    let clamped = offset.min(total);
    let start = ceil_boundary(text, clamped);
    let mut end = floor_boundary(text, clamped.saturating_add(limit).min(total));
    if end < start {
        end = start;
    }
    if end == start && start < total {
        // A limit smaller than the character at `start` still returns that
        // whole character, so paging always moves forward.
        end = ceil_boundary(text, start + 1);
    }
    let next = (end < total).then_some(end);
    let metadata = json!({
        "handle": handle,
        "offset": start,
        "next_offset": next,
        "total": total,
    });
    format!("{metadata}\n{}", &text[start..end])
}

/// Matches literal text line by line. Each match reports the byte offset of
/// its line start followed by the shown line text. A line matches on its first
/// 64 KiB and is shown from its first 400 bytes, like `command_output`.
fn search(text: &str, handle: &str, query: &str, max_matches: usize) -> String {
    let needle = query.as_bytes();
    let mut matches: Vec<(usize, String)> = Vec::new();
    let mut more = false;
    let mut offset = 0;
    for part in text.as_bytes().split_inclusive(|&b| b == b'\n') {
        let complete = part.ends_with(b"\n");
        let line = &part[..part.len() - usize::from(complete)];
        let scanned = &line[..line.len().min(SEARCH_LINE_SCANNED)];
        if scanned.windows(needle.len()).any(|window| window == needle) {
            if matches.len() == max_matches {
                more = true;
                break;
            }
            matches.push((offset, shown_line(line)));
        }
        offset += part.len();
    }
    let mut result = json!({
        "handle": handle,
        "query": query,
        "matches": matches.len(),
        "more_matches": more,
        "total": text.len(),
    })
    .to_string();
    for (offset, line) in matches {
        result.push_str(&format!("\n{offset}\t{line}"));
    }
    result
}

fn shown_line(line: &[u8]) -> String {
    if line.len() > SEARCH_LINE_SHOWN {
        format!("{}…", String::from_utf8_lossy(&line[..SEARCH_LINE_SHOWN]))
    } else {
        String::from_utf8_lossy(line.strip_suffix(b"\r").unwrap_or(line)).into_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::tools::{ReadLimits, Tools};
    use serde_json::json;
    use std::os::unix::fs::MetadataExt;

    fn session(root: &std::path::Path) -> crate::storage::SessionDir {
        crate::storage::SessionDir::pending(root, chrono::Local::now().date_naive())
    }

    fn meta(output: &str) -> Value {
        serde_json::from_str(output.lines().next().unwrap()).unwrap()
    }

    fn body(output: &str) -> &str {
        output.split_once('\n').map_or("", |(_, body)| body)
    }

    fn footer_handle(output: &str) -> String {
        output
            .rsplit_once("saved as handle \"")
            .and_then(|(_, rest)| rest.split_once('"'))
            .map(|(handle, _)| handle.to_owned())
            .expect("handle footer")
    }

    #[test]
    fn results_under_the_limit_pass_through_unchanged() {
        let store = ResultStore::default();
        store.set_limit(4096);
        let original = ToolOutput::text("é".repeat(2000));
        let capped = store.cap("read", "call-1", original.clone());
        assert_eq!(capped, original);
    }

    #[test]
    fn over_limit_results_store_the_full_text_and_return_a_bounded_preview() {
        let dir = tempfile::tempdir().unwrap();
        let store = ResultStore::default();
        // Attaching a pending session must not create its directory.
        let session = session(dir.path());
        store.attach(&session).unwrap();
        assert!(!session.path().exists());
        store.set_limit(4096);
        let text: String = (0..400)
            .map(|i| format!("line {i} of the long result\n"))
            .collect();
        let original = ToolOutput::text(text.clone());
        let capped = store.cap("read", "call-1", original);
        let preview = capped.content();
        assert!(!capped.is_error());
        assert!(preview.len() <= 4096, "{}", preview.len());
        assert!(preview.contains("... [tool result truncated for read: omitted "));
        assert!(preview.contains(&format!(" of {} bytes; cap is 4096]", text.len())));
        let handle = footer_handle(preview);
        assert!(handle.starts_with("result-call-1"), "{handle}");
        assert!(
            preview.contains(&format!(
                "\n[Full result saved as handle \"{handle}\". Use read_result with that handle to page it.]"
            ))
        );
        // The omitted count is exact and both ends come straight from the text.
        let footer_text = format!(
            "\n[Full result saved as handle \"{handle}\". Use read_result with that handle to page it.]"
        );
        let (head, rest) = preview
            .split_once("\n... [tool result truncated for read")
            .unwrap();
        let (marker_line, rest) = rest.split_once("]\n").unwrap();
        let tail = rest.strip_suffix(&footer_text).unwrap();
        let omitted = text.len() - head.len() - tail.len();
        assert!(
            marker_line.contains(&format!(
                "omitted {omitted} of {} bytes; cap is 4096",
                text.len()
            )),
            "{marker_line}"
        );
        assert!(text.starts_with(head) && text.ends_with(tail));
        assert!(omitted > 0);

        // The store directory and file are private.
        let root = session.path().join("tool-results");
        assert_eq!(fs::metadata(&root).unwrap().mode() & 0o777, 0o700);
        let file = root.join(&handle);
        assert_eq!(fs::metadata(&file).unwrap().mode() & 0o777, 0o600);
        assert_eq!(fs::read_to_string(&file).unwrap(), text);
    }

    #[test]
    fn odd_call_ids_yield_safe_distinct_handles() {
        let dir = tempfile::tempdir().unwrap();
        let store = ResultStore::default();
        let session = session(dir.path());
        store.attach(&session).unwrap();
        store.set_limit(4096);
        let big = "x".repeat(8192);
        let mut handles = Vec::new();
        for call_id in ["../x y/z", "日本語", &"a".repeat(200), "dup", "dup", "dup"] {
            let capped = store.cap("write", call_id, ToolOutput::text(big.clone()));
            let handle = footer_handle(capped.content());
            assert!(handle.len() <= HANDLE_MAX, "{handle}");
            assert!(!handle.starts_with('.'), "{handle}");
            assert!(!handle.contains(".."), "{handle}");
            assert!(!handle.contains('/'), "{handle}");
            assert!(!handle.contains('\\'), "{handle}");
            assert!(!handle.chars().any(char::is_whitespace), "{handle:?}");
            assert!(
                session.path().join("tool-results").join(&handle).is_file(),
                "{handle}"
            );
            handles.push(handle);
        }
        assert_eq!(handles[0], "result-xyz");
        assert_eq!(handles[1], "result-result");
        assert_eq!(handles[2].len(), "result-".len() + 48);
        assert_eq!(handles[3], "result-dup");
        assert_eq!(handles[4], "result-dup-2");
        assert_eq!(handles[5], "result-dup-3");
        assert_eq!(
            handles
                .iter()
                .collect::<std::collections::BTreeSet<_>>()
                .len(),
            handles.len()
        );
    }

    #[test]
    fn previews_keep_multibyte_text_whole_and_stay_within_the_cap() {
        let store = ResultStore::default();
        store.set_limit(4096);
        // Two-byte characters straddle every candidate cut point.
        let text = "é".repeat(6000);
        for limit in [4096usize, 4097, 4100, 8192] {
            store.set_limit(limit);
            let capped = store.cap("read", "call", ToolOutput::text(text.clone()));
            let preview = capped.content();
            assert!(preview.len() <= limit, "{} > {limit}", preview.len());
            assert!(preview.contains("tool result truncated for read"));
            assert!(!preview.contains('\u{fffd}'), "{preview:?}");
            assert!(preview.starts_with('é'));
        }
        // The exact marker and footer constants are stable.
        assert_eq!(
            marker("read", 10, 100, 4096),
            "\n... [tool result truncated for read: omitted 10 of 100 bytes; cap is 4096]\n"
        );
        assert_eq!(
            footer("result-x"),
            "\n[Full result saved as handle \"result-x\". Use read_result with that handle to page it.]"
        );
    }

    #[test]
    fn a_tiny_cap_degrades_instead_of_panicking() {
        let text = "é".repeat(600);
        for cap in [0usize, 1, 8, 32, 128] {
            assert!(preview(&text, "read", cap, Some("result-x")).len() <= cap);
            assert!(preview(&text, "read", cap, None).len() <= cap);
        }
        // When the marker and footer fit, the exact shape is used.
        let rendered = preview(&text, "read", 512, Some("result-x"));
        assert!(rendered.len() <= 512);
        assert!(rendered.contains("omitted "));
        assert!(rendered.ends_with("page it.]"));
    }

    #[test]
    fn without_a_session_directory_only_the_bounded_preview_is_returned() {
        let store = ResultStore::default();
        store.set_limit(4096);
        let text = "line\n".repeat(2000);
        let capped = store.cap("read", "call-1", ToolOutput::text(text.clone()));
        let preview = capped.content();
        assert!(preview.len() <= 4096);
        assert!(preview.contains(&format!("of {} bytes; cap is 4096]", text.len())));
        assert!(!preview.contains("Full result saved"));
        assert!(!preview.contains("read_result with that handle"));
    }

    #[test]
    fn capping_preserves_the_error_flag_and_images() {
        let dir = tempfile::tempdir().unwrap();
        let store = ResultStore::default();
        let session = session(dir.path());
        store.attach(&session).unwrap();
        store.set_limit(4096);
        let text = "é".repeat(5000);
        let error = ToolOutput::error_text(text.clone())
            .with_image(ImagePart::new("image/png", vec![1u8, 2, 3]));
        let capped = store.cap("read", "err", error);
        assert!(capped.is_error());
        assert!(capped.content().len() <= 4096);
        assert_eq!(capped.images().len(), 1);
        assert_eq!(capped.images()[0].media_type(), "image/png");
        assert_eq!(capped.images()[0].bytes(), &[1, 2, 3]);

        let ok = ToolOutput::text(text).with_image(ImagePart::new("image/jpeg", vec![9u8]));
        let capped = store.cap("read", "ok", ok);
        assert!(!capped.is_error());
        assert_eq!(capped.images().len(), 1);
        assert_eq!(capped.images()[0].bytes(), &[9]);
    }

    fn stored(text: &str) -> (tempfile::TempDir, ResultStore, String) {
        let dir = tempfile::tempdir().unwrap();
        let store = ResultStore::default();
        let session = session(dir.path());
        store.attach(&session).unwrap();
        store.set_limit(4096);
        let capped = store.cap("read", "call-1", ToolOutput::text(text.to_owned()));
        let handle = footer_handle(capped.content());
        (dir, store, handle)
    }

    #[test]
    fn read_result_pages_by_bytes_on_character_boundaries() {
        let text: String = (0..2000).map(|i| format!("{i:04}\n")).collect();
        assert_eq!(text.len(), 10_000);
        let (_dir, store, handle) = stored(&text);
        assert_eq!(store.limit(), 4096);
        // The stored file keeps the exact text.
        let default = store.read(&json!({"handle": handle}));
        assert!(!default.is_error(), "{}", default.content());
        let info = meta(default.content());
        assert_eq!(info["handle"], handle);
        assert_eq!(info["offset"], 0);
        assert_eq!(info["next_offset"], DEFAULT_PAGE);
        assert_eq!(info["total"], text.len());
        assert_eq!(body(default.content()).len(), DEFAULT_PAGE);

        // Custom offset and limit read that exact window.
        let window = store.read(&json!({"handle": handle, "offset": 100, "limit": 50}));
        let info = meta(window.content());
        assert_eq!(info["offset"], 100);
        assert_eq!(info["next_offset"], 150);
        assert_eq!(body(window.content()), &text[100..150]);

        // The final page reports no next offset.
        let last = store.read(&json!({"handle": handle, "offset": 9900, "limit": 500}));
        let info = meta(last.content());
        assert_eq!(info["offset"], 9900);
        assert!(info["next_offset"].is_null());
        assert_eq!(body(last.content()), &text[9900..]);

        // An offset beyond the end clamps to the size and yields an empty page.
        let beyond = store.read(&json!({"handle": handle, "offset": 99_999}));
        let info = meta(beyond.content());
        assert_eq!(info["offset"], text.len());
        assert!(info["next_offset"].is_null());
        assert_eq!(body(beyond.content()), "");

        // Invalid paging arguments are rejected.
        for args in [
            json!({"handle": handle, "limit": 0}),
            json!({"handle": handle, "limit": MAX_PAGE + 1}),
            json!({"handle": handle, "offset": -1}),
            json!({"handle": handle, "extra": 1}),
        ] {
            assert!(store.read(&args).is_error(), "{args}");
        }
    }

    #[test]
    fn read_result_never_splits_a_multibyte_character() {
        // Two-byte characters plus a footer offset that lands inside one.
        let text = format!("{}tail", "é".repeat(5000));
        let (_dir, store, handle) = stored(&text);
        let at = 1; // Inside the first two-byte character.
        let page = store.read(&json!({"handle": handle, "offset": at, "limit": 5}));
        let info = meta(page.content());
        assert_eq!(info["offset"], 2);
        let shown = body(page.content());
        assert!(!shown.contains('\u{fffd}'));
        assert!(shown.len() <= 6);
        assert!(text[2..].starts_with(shown));

        // A limit smaller than one character still returns that character.
        let tiny = store.read(&json!({"handle": handle, "offset": 0, "limit": 1}));
        let info = meta(tiny.content());
        assert_eq!(body(tiny.content()), "é");
        assert_eq!(info["next_offset"], 2);

        // Every page of the whole file concatenates back to the original text.
        let mut offset = 0;
        let mut joined = String::new();
        loop {
            let page = store.read(&json!({"handle": handle, "offset": offset, "limit": 1001}));
            let info = meta(page.content());
            joined.push_str(body(page.content()));
            match info["next_offset"].as_u64() {
                Some(next) => offset = next as usize,
                None => break,
            }
        }
        assert_eq!(joined, text);
    }

    #[test]
    fn read_result_query_lists_matching_lines_with_offsets() {
        let long_line = format!("{}error: early", "y".repeat(SEARCH_LINE_SHOWN + 50));
        let filler = format!("{}error: hidden\n", "z".repeat(SEARCH_LINE_SCANNED));
        let text = format!(
            "first error: one\nsecond\nthird error: two\n{long_line}\n{filler}last error: three"
        );
        let (_dir, store, handle) = stored(&text);
        let found = store.read(&json!({"handle": handle, "query": "error:"}));
        assert!(!found.is_error(), "{}", found.content());
        let info = meta(found.content());
        assert_eq!(info["handle"], handle);
        assert_eq!(info["query"], "error:");
        assert_eq!(info["matches"], 4);
        assert_eq!(info["more_matches"], false);
        assert_eq!(info["total"], text.len());
        let lines: Vec<&str> = body(found.content()).lines().collect();
        assert_eq!(lines.len(), 4);
        assert_eq!(lines[0], "0\tfirst error: one");
        assert_eq!(lines[1], "24\tthird error: two");
        // A long line is shown from its first 400 bytes and still matches.
        let third_start = text.find(&long_line).unwrap();
        assert_eq!(lines[2], format!("{third_start}\t{}…", &long_line[..400]));
        // The line after the 64 KiB scan window does not match.
        assert!(!lines.iter().any(|line| line.contains("hidden")));
        // Output without a final newline is a line too.
        assert_eq!(
            lines[3],
            format!("{}\tlast error: three", text.find("last error").unwrap())
        );
        // The offset a match reports pages straight to that line.
        let page = store.read(&json!({"handle": handle, "offset": 24, "limit": 15}));
        assert!(body(page.content()).starts_with("third error"));

        // One match at a time reports that more exist.
        let first = store.read(&json!({"handle": handle, "query": "error:", "max_matches": 1}));
        assert_eq!(meta(first.content())["matches"], 1);
        assert_eq!(meta(first.content())["more_matches"], true);
        // A capped count with no further match says so.
        let exact = store.read(&json!({"handle": handle, "query": "last", "max_matches": 1}));
        assert_eq!(meta(exact.content())["matches"], 1);
        assert_eq!(meta(exact.content())["more_matches"], false);

        // Paging and searching are separate call shapes.
        for args in [
            json!({"handle": handle, "query": "error:", "offset": 0}),
            json!({"handle": handle, "query": "error:", "limit": 10}),
            json!({"handle": handle, "query": "  "}),
            json!({"handle": handle, "max_matches": 2}),
            json!({"handle": handle, "query": "error:", "max_matches": 0}),
            json!({"handle": handle, "query": "error:", "max_matches": 201}),
        ] {
            assert!(store.read(&args).is_error(), "{args}");
        }
    }

    #[test]
    fn read_result_rejects_unsafe_handles_and_reports_missing_files() {
        let (_dir, store, handle) = stored(&"x".repeat(8192));
        assert!(!store.read(&json!({"handle": handle})).is_error());
        let long = "a".repeat(129);
        for bad in [
            json!({"handle": "../x"}),
            json!({"handle": "/etc/passwd"}),
            json!({"handle": ""}),
            json!({"handle": " "}),
            json!({"handle": long}),
            json!({"handle": "a b"}),
            json!({"handle": ".hidden"}),
            json!({"handle": "a/b"}),
            json!({}),
        ] {
            let result = store.read(&bad);
            assert!(result.is_error(), "{bad}");
            assert!(!result.content().is_empty());
        }
        // A well-formed handle with no file is an error, not a panic.
        let missing = store.read(&json!({"handle": "result-absent"}));
        assert!(missing.is_error());
        assert!(missing.content().contains("Unknown result handle"));
    }

    #[test]
    fn read_result_refuses_without_a_session_and_for_oversize_files() {
        // No attached session directory: nothing exists to read.
        let bare = ResultStore::default();
        let result = bare.read(&json!({"handle": "result-x"}));
        assert!(result.is_error());
        assert!(result.content().contains("No session directory"));

        let dir = tempfile::tempdir().unwrap();
        let store = ResultStore::default();
        let session = session(dir.path());
        store.attach(&session).unwrap();
        let root = session.writable_path().unwrap().join("tool-results");
        fs::DirBuilder::new().mode(0o700).create(&root).unwrap();
        let big = root.join("result-big");
        fs::write(&big, vec![b'a'; MAX_STORED as usize + 1]).unwrap();
        let result = store.read(&json!({"handle": "result-big"}));
        assert!(result.is_error());
        assert!(
            result.content().contains("too large"),
            "{}",
            result.content()
        );
        // A symlink where a stored result belongs is refused too.
        let target = dir.path().join("outside");
        fs::write(&target, "secret").unwrap();
        std::os::unix::fs::symlink(&target, root.join("result-link")).unwrap();
        assert!(store.read(&json!({"handle": "result-link"})).is_error());
    }

    #[test]
    fn attaching_a_second_session_is_refused() {
        let first = tempfile::tempdir().unwrap();
        let second = tempfile::tempdir().unwrap();
        let store = ResultStore::default();
        let a = session(first.path());
        store.attach(&a).unwrap();
        store.attach(&a.clone()).unwrap();
        assert!(store.attach(&session(second.path())).is_err());
    }

    #[test]
    fn tools_cap_large_results_and_page_them_back_with_read_result() {
        let root = tempfile::tempdir().unwrap();
        let session = session(root.path());
        let mut tools = Tools::new(root.path()).unwrap();
        tools.results.attach(&session).unwrap();
        tools.results.set_limit(4096);
        tools
            .set_read_limits(ReadLimits {
                max_lines: 400,
                max_line_bytes: 4000,
                max_output_bytes: 16_384,
                ..ReadLimits::default()
            })
            .unwrap();
        let lines: String = (0..120)
            .map(|i| format!("line {i:03} with enough text to pass the cap\n"))
            .collect();
        fs::write(root.path().join("big.txt"), &lines).unwrap();

        let raw = tools.call("call-1", "read", &json!({"path": "big.txt"}).to_string());
        assert!(!raw.is_error(), "{}", raw.content());
        assert!(raw.content().len() > 4096, "{}", raw.content().len());
        let capped = tools.cap_result("read", "call-1", raw.clone());
        let preview = capped.content();
        assert!(preview.len() <= 4096, "{}", preview.len());
        assert!(preview.contains("... [tool result truncated for read: omitted "));
        assert!(preview.contains("of ") && preview.contains("bytes; cap is 4096]"));
        let handle = footer_handle(preview);

        // Paging the handle with read_result rebuilds the exact read result.
        let mut offset = 0;
        let mut joined = String::new();
        loop {
            let page = tools.call(
                "call-2",
                "read_result",
                &json!({"handle": handle, "offset": offset, "limit": 1000}).to_string(),
            );
            assert!(!page.is_error(), "{}", page.content());
            let info = meta(page.content());
            joined.push_str(body(page.content()));
            match info["next_offset"].as_u64() {
                Some(next) => offset = next as usize,
                None => break,
            }
        }
        assert_eq!(joined, raw.content());

        // A query through the tool finds the numbered text lines.
        let found = tools.call(
            "call-3",
            "read_result",
            &json!({"handle": handle, "query": "line 079"}).to_string(),
        );
        assert!(!found.is_error(), "{}", found.content());
        assert_eq!(meta(found.content())["matches"], 1);

        // Command tools keep their own cap and pagers: no central cap.
        let executed = tools.call(
            "call-4",
            "exec",
            &json!({"command": "printf '%05000d' 0"}).to_string(),
        );
        assert!(!executed.is_error(), "{}", executed.content());
        assert!(executed.content().len() > 4096);
        let passed = tools.cap_result("exec", "call-4", executed.clone());
        assert_eq!(passed, executed);
        assert!(!passed.content().contains("Full result saved"));
        // read_result itself is never capped either.
        let uncapped = tools.cap_result("read_result", "call-5", raw.clone());
        assert_eq!(uncapped, raw);
    }
}
