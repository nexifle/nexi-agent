//! Deferred MCP tool discovery helpers: lexical search, compact menu rendering,
//! and a private on-disk name-only cache keyed by server configuration.

use crate::mcp::store::{Auth, Server, Transport};
use crate::platform::PrivateMode;
#[cfg(windows)]
use crate::windows::fs_ops as platform_fs;
#[cfg(windows)]
use crate::windows::fs_ops::{AtFlags, Mode, OFlags};
use ring::digest;
#[cfg(unix)]
use rustix::fs as platform_fs;
#[cfg(unix)]
use rustix::fs::{AtFlags, Mode, OFlags};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::fs::{self, File};
use std::io::{ErrorKind, Read, Write};
#[cfg(unix)]
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// Default number of entries returned by a single `toolbox` search page.
pub(crate) const DEFAULT_LIMIT: usize = 5;
/// Maximum number of entries returned by a single `toolbox` search page.
pub(crate) const MAX_LIMIT: usize = 20;
/// Maximum byte length of an accepted pagination cursor.
pub(crate) const MAX_CURSOR_BYTES: usize = 160;
/// Maximum byte budget for a formatted `toolbox` search result payload.
pub(crate) const MAX_SEARCH_RESULT_BYTES: usize = 16 * 1024;
/// Maximum byte budget for the rendered name-only server menu.
pub(crate) const MAX_MENU_BYTES: usize = 32 * 1024;
/// Maximum byte budget for a single selected tool schema or shared direct-tool block.
pub(crate) const MAX_SELECTED_SCHEMA_BYTES: usize = 64 * 1024;
/// Maximum byte budget for a single tool description included in search results.
pub(crate) const MAX_TOOL_DESCRIPTION_BYTES: usize = 1024;

const CACHE_DIR_NAME: &str = "mcp-tools";
const CACHE_VERSION: u32 = 1;
const CACHE_KEY_DOMAIN: &[u8] = b"nexi.mcp.tools.v1";
const MAX_CACHE_FILE_BYTES: usize = 1_048_576;
const MAX_CACHED_NAMES: usize = 4096;
#[cfg(unix)]
const PRIVATE_DIR_MODE: u32 = 0o700;
#[cfg(unix)]
const PRIVATE_FILE_MODE: u32 = 0o600;
#[cfg(unix)]
const GROUP_OTHER_BITS: u32 = 0o077;
const TRUNCATION_SUFFIX: &str = "\n... (more tools available via toolbox search)";
const BM25_K1: f64 = 1.2;
const BM25_B: f64 = 0.75;
const IDENTITY_WEIGHT: usize = 2;

static TEMP_SEQUENCE: AtomicU64 = AtomicU64::new(0);

/// One searchable tool descriptor supplied to [`search`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SearchEntry {
    pub alias: String,
    pub server: String,
    pub tool: String,
    pub description: String,
}

/// One paginated slice returned by [`search`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SearchPage {
    pub items: Vec<SearchEntry>,
    pub next_cursor: Option<String>,
    pub total: usize,
}

/// One server row rendered by [`format_menu`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct MenuServer {
    pub name: String,
    pub status: Option<String>,
    pub tools: Vec<String>,
}

#[derive(Deserialize, Serialize)]
struct CachedNames {
    version: u32,
    names: Vec<String>,
}

/// Rank and paginate `entries` using Okapi BM25 (`k1 = 1.2`, `b = 0.75`).
///
/// When `query` is `None`, blank, or yields no alphanumeric tokens, matching
/// entries are returned sorted by `(server, tool)`. Otherwise only entries with
/// a positive score are returned, ordered by descending score with tie-break
/// `(server, tool)`.
pub(crate) fn search(
    entries: &[SearchEntry],
    query: Option<&str>,
    server_filter: Option<&str>,
    limit: usize,
    cursor: Option<&str>,
) -> Result<SearchPage, String> {
    let offset = parse_cursor(cursor)?;
    let effective_limit = if limit == 0 {
        DEFAULT_LIMIT
    } else {
        limit.min(MAX_LIMIT)
    };
    let trimmed_server = server_filter.map(str::trim);
    let mut filtered: Vec<&SearchEntry> = entries
        .iter()
        .filter(|entry| trimmed_server.is_none_or(|target| entry.server == target))
        .collect();

    let query_tokens: Vec<String> = match query {
        Some(text) => {
            let mut seen = BTreeSet::new();
            let mut unique = Vec::new();
            for token in tokenize(text) {
                if seen.insert(token.clone()) {
                    unique.push(token);
                }
            }
            unique
        }
        None => Vec::new(),
    };

    if query_tokens.is_empty() {
        filtered.sort_by(|left, right| {
            left.server
                .cmp(&right.server)
                .then_with(|| left.tool.cmp(&right.tool))
                .then_with(|| left.alias.cmp(&right.alias))
        });
        return Ok(paginate(&filtered, offset, effective_limit));
    }

    let doc_count = filtered.len();
    if doc_count == 0 {
        return Ok(SearchPage {
            items: Vec::new(),
            next_cursor: None,
            total: 0,
        });
    }

    let mut doc_freqs: BTreeMap<&str, usize> = BTreeMap::new();
    let mut docs: Vec<(BTreeMap<String, usize>, usize)> = Vec::with_capacity(doc_count);
    let mut total_len: usize = 0;

    for entry in &filtered {
        let mut counts: BTreeMap<String, usize> = BTreeMap::new();
        let mut length: usize = 0;
        add_tokens(&mut counts, &mut length, &entry.server, IDENTITY_WEIGHT);
        add_tokens(&mut counts, &mut length, &entry.tool, IDENTITY_WEIGHT);
        add_tokens(&mut counts, &mut length, &entry.alias, 1);
        add_tokens(&mut counts, &mut length, &entry.description, 1);
        for token in &query_tokens {
            if counts.contains_key(token.as_str()) {
                *doc_freqs.entry(token.as_str()).or_insert(0) += 1;
            }
        }
        total_len = total_len.saturating_add(length);
        docs.push((counts, length));
    }

    let n = doc_count as f64;
    let avgdl = (total_len as f64 / n).max(1.0);
    let idfs: Vec<(&str, f64)> = query_tokens
        .iter()
        .filter_map(|token| {
            let df = *doc_freqs.get(token.as_str())? as f64;
            let idf = (((n - df + 0.5) / (df + 0.5)) + 1.0).ln();
            Some((token.as_str(), idf))
        })
        .collect();

    let mut scored: Vec<(f64, &SearchEntry)> = Vec::new();
    for (entry, (counts, length)) in filtered.into_iter().zip(docs.iter()) {
        let dl = *length as f64;
        let denom_base = BM25_K1 * (1.0 - BM25_B + BM25_B * dl / avgdl);
        let mut score = 0.0_f64;
        for &(token, idf) in &idfs {
            if let Some(&tf_raw) = counts.get(token) {
                let tf = tf_raw as f64;
                score += idf * (tf * (BM25_K1 + 1.0)) / (tf + denom_base);
            }
        }
        if score > 0.0 {
            scored.push((score, entry));
        }
    }

    scored.sort_by(|left, right| {
        right
            .0
            .total_cmp(&left.0)
            .then_with(|| left.1.server.cmp(&right.1.server))
            .then_with(|| left.1.tool.cmp(&right.1.tool))
            .then_with(|| left.1.alias.cmp(&right.1.alias))
    });
    let ordered: Vec<&SearchEntry> = scored.into_iter().map(|(_, entry)| entry).collect();
    Ok(paginate(&ordered, offset, effective_limit))
}

fn parse_cursor(cursor: Option<&str>) -> Result<usize, String> {
    let Some(raw) = cursor else {
        return Ok(0);
    };
    if raw.is_empty() || raw.len() > MAX_CURSOR_BYTES || !raw.bytes().all(|b| b.is_ascii_digit()) {
        return Err("invalid search cursor".to_owned());
    }
    raw.parse::<usize>()
        .map_err(|_| "invalid search cursor".to_owned())
}

fn paginate(ordered: &[&SearchEntry], offset: usize, limit: usize) -> SearchPage {
    let total = ordered.len();
    let start = offset.min(total);
    let end = start.saturating_add(limit).min(total);
    let items: Vec<SearchEntry> = ordered[start..end]
        .iter()
        .map(|entry| (*entry).clone())
        .collect();
    let next_offset = start.saturating_add(items.len());
    let next_cursor = (next_offset < total).then(|| next_offset.to_string());
    SearchPage {
        items,
        next_cursor,
        total,
    }
}

fn add_tokens(counts: &mut BTreeMap<String, usize>, length: &mut usize, text: &str, weight: usize) {
    for token in tokenize(text) {
        *counts.entry(token).or_insert(0) += weight;
        *length = length.saturating_add(weight);
    }
}

/// Split `text` into lowercase ASCII alphanumeric tokens on non-alphanumeric
/// separators and camelCase boundaries (e.g. `findFiles` -> `find`, `files`).
fn tokenize(text: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let bytes = text.as_bytes();
    let mut run_start: Option<usize> = None;
    for (index, &byte) in bytes.iter().enumerate() {
        if byte.is_ascii_alphanumeric() {
            if run_start.is_none() {
                run_start = Some(index);
            }
        } else if let Some(start) = run_start.take() {
            push_camel_tokens(&bytes[start..index], &mut tokens);
        }
    }
    if let Some(start) = run_start {
        push_camel_tokens(&bytes[start..], &mut tokens);
    }
    tokens
}

fn push_camel_tokens(run: &[u8], out: &mut Vec<String>) {
    let mut start = 0usize;
    for index in 1..run.len() {
        let prev = run[index - 1];
        let curr = run[index];
        let next = run.get(index + 1).copied();
        let lower_or_digit_to_upper =
            (prev.is_ascii_lowercase() || prev.is_ascii_digit()) && curr.is_ascii_uppercase();
        let acronym_to_word = prev.is_ascii_uppercase()
            && curr.is_ascii_uppercase()
            && next.is_some_and(|byte| byte.is_ascii_lowercase());
        if lower_or_digit_to_upper || acronym_to_word {
            if let Ok(part) = std::str::from_utf8(&run[start..index]) {
                out.push(part.to_ascii_lowercase());
            }
            start = index;
        }
    }
    if let Ok(part) = std::str::from_utf8(&run[start..]) {
        out.push(part.to_ascii_lowercase());
    }
}

/// Render a compact, sorted, name-only server menu capped at [`MAX_MENU_BYTES`].
pub(crate) fn format_menu(servers: &[MenuServer]) -> String {
    let mut sorted: Vec<&MenuServer> = servers.iter().collect();
    sorted.sort_by(|left, right| left.name.cmp(&right.name));

    let mut rendered = String::new();
    for (index, server) in sorted.into_iter().enumerate() {
        if index > 0 {
            rendered.push('\n');
        }
        let name = strip_control(&server.name);
        let status = server.status.as_deref().map(strip_control);
        let tools: Vec<String> = server.tools.iter().map(|t| strip_control(t)).collect();
        match (tools.is_empty(), status) {
            (false, None) => {
                let _ = write!(rendered, "- {name}: {}", tools.join(", "));
            }
            (false, Some(status)) => {
                let _ = write!(rendered, "- {name} ({status}): {}", tools.join(", "));
            }
            (true, Some(status)) => {
                let _ = write!(rendered, "- {name}: ({status})");
            }
            (true, None) => {
                let _ = write!(rendered, "- {name}: (no tools)");
            }
        }
    }

    if rendered.len() <= MAX_MENU_BYTES {
        return rendered;
    }

    let budget = MAX_MENU_BYTES.saturating_sub(TRUNCATION_SUFFIX.len());
    let mut end = budget.min(rendered.len());
    while end > 0 && !rendered.is_char_boundary(end) {
        end -= 1;
    }
    if let Some(newline) = rendered[..end].rfind('\n') {
        end = newline;
    }
    rendered.truncate(end);
    rendered.push_str(TRUNCATION_SUFFIX);
    rendered
}

fn strip_control(text: &str) -> String {
    text.chars().filter(|ch| !ch.is_control()).collect()
}

/// Read cached tool names for `(name, server)` from `<mcp.toml dir>/mcp-tools/`.
///
/// Never creates directories or returns errors; returns an empty vector when
/// the file is missing, unreadable, unsafe, malformed, or mismatched.
pub(crate) fn load_names(store_path: &Path, name: &str, server: &Server) -> Vec<String> {
    load_names_inner(store_path, name, server).unwrap_or_default()
}

fn load_names_inner(store_path: &Path, name: &str, server: &Server) -> Option<Vec<String>> {
    let dir = cache_dir(store_path);
    let dir_meta = fs::symlink_metadata(&dir).ok()?;
    validate_private_dir(&dir_meta).ok()?;
    let dirfd = open_private_dir(&dir).ok()?;
    let file_name = format!("{}.json", cache_key(name, server));
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
    let fd = platform_fs::openat(&dirfd, file_name.as_str(), flags, Mode::empty()).ok()?;
    let mut file = File::from(fd);
    let meta = file.metadata().ok()?;
    #[cfg(unix)]
    validate_private_file(&meta).ok()?;
    #[cfg(windows)]
    if !meta.is_file()
        || !crate::windows::single(&file)
        || crate::windows::check_private(&file).is_err()
    {
        return None;
    }
    let mut bytes = Vec::with_capacity(meta.len().min(MAX_CACHE_FILE_BYTES as u64) as usize);
    (&mut file)
        .take((MAX_CACHE_FILE_BYTES + 1) as u64)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() > MAX_CACHE_FILE_BYTES {
        return None;
    }
    let parsed: CachedNames = serde_json::from_slice(&bytes).ok()?;
    if parsed.version != CACHE_VERSION || parsed.names.len() > MAX_CACHED_NAMES {
        return None;
    }
    if parsed
        .names
        .iter()
        .any(|item| item.is_empty() || item.chars().any(char::is_control))
    {
        return None;
    }
    Some(parsed.names)
}

/// Best-effort atomic write of deduplicated, sorted tool names (capped at 4096)
/// into `<mcp.toml dir>/mcp-tools/<sha256>.json` with mode `0600`.
pub(crate) fn save_names(store_path: &Path, name: &str, server: &Server, names: &[String]) {
    let _ = save_names_inner(store_path, name, server, names);
}

fn save_names_inner(
    store_path: &Path,
    name: &str,
    server: &Server,
    names: &[String],
) -> Result<(), ()> {
    let unique: Vec<String> = names
        .iter()
        .filter(|item| !item.is_empty() && !item.chars().any(char::is_control))
        .map(String::as_str)
        .collect::<BTreeSet<_>>()
        .into_iter()
        .take(MAX_CACHED_NAMES)
        .map(str::to_owned)
        .collect();
    let payload = CachedNames {
        version: CACHE_VERSION,
        names: unique,
    };
    let bytes = serde_json::to_vec(&payload).map_err(|_| ())?;
    if bytes.len() > MAX_CACHE_FILE_BYTES {
        return Ok(());
    }

    let dir = cache_dir(store_path);
    ensure_private_dir(&dir)?;
    let dirfd = open_private_dir(&dir)?;
    let file_name = format!("{}.json", cache_key(name, server));
    let seq = TEMP_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    let temp = format!(".{file_name}.{}.{seq}.tmp", std::process::id());
    let flags = OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let fd = platform_fs::openat(&dirfd, temp.as_str(), flags, Mode::RUSR | Mode::WUSR)
        .map_err(|_| ())?;
    let mut file = File::from(fd);
    let write_result = (|| -> std::io::Result<()> {
        #[cfg(unix)]
        file.set_permissions(fs::Permissions::from_mode(PRIVATE_FILE_MODE))?;
        file.write_all(&bytes)?;
        file.sync_all()
    })();
    drop(file);
    if write_result.is_err() {
        let _ = platform_fs::unlinkat(&dirfd, temp.as_str(), AtFlags::empty());
        return Err(());
    }
    if platform_fs::renameat(&dirfd, temp.as_str(), &dirfd, file_name.as_str()).is_err() {
        let _ = platform_fs::unlinkat(&dirfd, temp.as_str(), AtFlags::empty());
        return Err(());
    }
    #[cfg(unix)]
    {
        rustix::fs::fsync(&dirfd).map_err(|_| ())
    }
    #[cfg(windows)]
    Ok(())
}

fn cache_dir(store_path: &Path) -> PathBuf {
    let base = match store_path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    };
    base.join(CACHE_DIR_NAME)
}

/// Deterministic SHA-256 cache key over the server's non-secret configuration.
fn cache_key(name: &str, server: &Server) -> String {
    let mut ctx = digest::Context::new(&digest::SHA256);
    feed(&mut ctx, CACHE_KEY_DOMAIN);
    feed(&mut ctx, name.as_bytes());
    match &server.transport {
        Transport::Stdio(stdio) => {
            feed(&mut ctx, b"stdio");
            feed(&mut ctx, stdio.command.as_bytes());
            feed_len(&mut ctx, stdio.args.len());
            for arg in &stdio.args {
                feed(&mut ctx, arg.as_bytes());
            }
            feed_opt(&mut ctx, stdio.cwd.as_deref());
            feed_len(&mut ctx, stdio.env.len());
            for (child, source) in &stdio.env {
                feed(&mut ctx, child.as_bytes());
                feed(&mut ctx, source.as_bytes());
            }
        }
        Transport::Http(http) => {
            feed(&mut ctx, b"http");
            feed(&mut ctx, http.url.as_bytes());
            match &http.auth {
                Auth::None => feed(&mut ctx, b"none"),
                Auth::BearerEnv {
                    source,
                    header,
                    prefix,
                } => {
                    feed(&mut ctx, b"bearer_env");
                    feed(&mut ctx, source.as_bytes());
                    feed_opt(&mut ctx, header.as_deref());
                    feed_opt(&mut ctx, prefix.as_deref());
                }
                Auth::Stored { header, prefix } => {
                    feed(&mut ctx, b"stored");
                    feed_opt(&mut ctx, header.as_deref());
                    feed_opt(&mut ctx, prefix.as_deref());
                }
                Auth::OAuth {
                    client_id, scopes, ..
                } => {
                    feed(&mut ctx, b"oauth");
                    feed_opt(&mut ctx, client_id.as_deref());
                    feed_len(&mut ctx, scopes.len());
                    for scope in scopes {
                        feed(&mut ctx, scope.as_bytes());
                    }
                }
            }
            // Hash header names only; literal header values are never included.
            feed_len(&mut ctx, http.headers.len());
            for header_name in http.headers.keys() {
                feed(&mut ctx, header_name.as_bytes());
            }
            feed_len(&mut ctx, http.header_env.len());
            for (header_name, env_var) in &http.header_env {
                feed(&mut ctx, header_name.as_bytes());
                feed(&mut ctx, env_var.as_bytes());
            }
        }
    }
    feed(&mut ctx, server.protocol.as_str().as_bytes());
    match &server.allow_tools {
        None => ctx.update(&[0u8]),
        Some(tools) => {
            ctx.update(&[1u8]);
            feed_len(&mut ctx, tools.len());
            for tool in tools {
                feed(&mut ctx, tool.as_bytes());
            }
        }
    }
    let digest = ctx.finish();
    let mut hex = String::with_capacity(64);
    for byte in digest.as_ref() {
        let _ = write!(hex, "{byte:02x}");
    }
    hex
}

fn feed(ctx: &mut digest::Context, bytes: &[u8]) {
    feed_len(ctx, bytes.len());
    ctx.update(bytes);
}

fn feed_len(ctx: &mut digest::Context, len: usize) {
    ctx.update(&(len as u64).to_be_bytes());
}

fn feed_opt(ctx: &mut digest::Context, value: Option<&str>) {
    match value {
        None => ctx.update(&[0u8]),
        Some(text) => {
            ctx.update(&[1u8]);
            feed(ctx, text.as_bytes());
        }
    }
}

#[cfg(unix)]
fn current_uid() -> u32 {
    rustix::process::geteuid().as_raw()
}

fn ensure_private_dir(dir: &Path) -> Result<(), ()> {
    match fs::symlink_metadata(dir) {
        Ok(metadata) => validate_private_dir(&metadata),
        Err(error) if error.kind() == ErrorKind::NotFound => {
            let mut missing = Vec::new();
            let mut cursor = dir;
            loop {
                match fs::symlink_metadata(cursor) {
                    Ok(_) => break,
                    Err(error) if error.kind() == ErrorKind::NotFound => {
                        missing.push(cursor.to_path_buf());
                    }
                    Err(_) => return Err(()),
                }
                match cursor.parent() {
                    Some(parent) if !parent.as_os_str().is_empty() => cursor = parent,
                    _ => break,
                }
            }
            for level in missing.iter().rev() {
                match fs::DirBuilder::new().private_mode(0o700).create(level) {
                    Ok(()) => {
                        let fd = platform_fs::open(
                            level,
                            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                            Mode::empty(),
                        )
                        .map_err(|_| ())?;
                        #[cfg(windows)]
                        crate::windows::check_private(&File::from(fd)).map_err(|_| ())?;
                        #[cfg(unix)]
                        let file = File::from(fd);
                        #[cfg(unix)]
                        file.set_permissions(fs::Permissions::from_mode(PRIVATE_DIR_MODE))
                            .map_err(|_| ())?;
                    }
                    Err(error) if error.kind() == ErrorKind::AlreadyExists => {
                        let metadata = fs::symlink_metadata(level).map_err(|_| ())?;
                        validate_private_dir(&metadata)?;
                    }
                    Err(_) => return Err(()),
                }
            }
            let metadata = fs::symlink_metadata(dir).map_err(|_| ())?;
            validate_private_dir(&metadata)
        }
        Err(_) => Err(()),
    }
}

fn validate_private_dir(metadata: &fs::Metadata) -> Result<(), ()> {
    if metadata.file_type().is_symlink()
        || !metadata.is_dir()
        || !private_dir!(metadata, GROUP_OTHER_BITS)
    {
        return Err(());
    }
    Ok(())
}

fn open_private_dir(dir: &Path) -> Result<File, ()> {
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let fd = platform_fs::open(dir, flags, Mode::empty()).map_err(|_| ())?;
    let file = File::from(fd);
    #[cfg(windows)]
    crate::windows::check_private(&file).map_err(|_| ())?;
    let metadata = file.metadata().map_err(|_| ())?;
    validate_private_dir(&metadata)?;
    Ok(file)
}

#[cfg(unix)]
fn validate_private_file(metadata: &fs::Metadata) -> Result<(), ()> {
    if !metadata.is_file()
        || metadata.nlink() != 1
        || metadata.uid() != current_uid()
        || metadata.mode() & GROUP_OTHER_BITS != 0
        || metadata.len() > MAX_CACHE_FILE_BYTES as u64
    {
        return Err(());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mcp::store::{Http, Protocol};
    #[cfg(windows)]
    use crate::windows::symlink;
    #[cfg(unix)]
    use std::os::unix::fs::symlink;

    fn entry(server: &str, tool: &str, description: &str) -> SearchEntry {
        SearchEntry {
            alias: format!("mcp__{server}__{tool}"),
            server: server.to_owned(),
            tool: tool.to_owned(),
            description: description.to_owned(),
        }
    }

    #[test]
    fn tokenize_handles_separators_and_camel_case() {
        assert_eq!(tokenize("findFiles"), vec!["find", "files"]);
        assert_eq!(
            tokenize("find_files-v2/all"),
            vec!["find", "files", "v2", "all"]
        );
        assert_eq!(tokenize("getHTTPUrl"), vec!["get", "http", "url"]);
        assert_eq!(tokenize("XMLParser"), vec!["xml", "parser"]);
        assert!(tokenize("  ___ --- ").is_empty());
    }

    #[test]
    fn search_ranks_with_bm25_and_boosts_identity_matches() {
        let entries = vec![
            entry(
                "docs",
                "query",
                "Search documentation and find files quickly",
            ),
            entry("files", "findFiles", "Locate workspace entries"),
            entry("math", "add", "Add two numbers together"),
        ];

        let page = search(&entries, Some("find files"), None, 10, None).unwrap();
        assert_eq!(page.total, 2);
        assert_eq!(page.items[0].tool, "findFiles");
        assert_eq!(page.items[1].tool, "query");
        assert_eq!(page.next_cursor, None);

        // Single-entry match still gets a positive score.
        let single = search(&entries[2..3], Some("numbers"), None, 0, None).unwrap();
        assert_eq!(single.total, 1);
        assert_eq!(single.items[0].tool, "add");

        // Unmatched query returns empty.
        let miss = search(&entries, Some("nonexistent"), None, 5, None).unwrap();
        assert_eq!(miss.total, 0);
        assert!(miss.items.is_empty());
    }

    #[test]
    fn search_supports_empty_query_sorting_server_filter_and_pagination() {
        let entries: Vec<SearchEntry> = (0..12)
            .rev()
            .map(|i| {
                let server = if i % 2 == 0 { "alpha" } else { "beta" };
                entry(server, &format!("tool_{i:02}"), "Generic tool")
            })
            .collect();

        // Blank query returns sorted (server, tool); limit 0 uses DEFAULT_LIMIT.
        let first = search(&entries, Some("   "), None, 0, None).unwrap();
        assert_eq!(first.total, 12);
        assert_eq!(first.items.len(), DEFAULT_LIMIT);
        assert_eq!(first.items[0].server, "alpha");
        assert_eq!(first.items[0].tool, "tool_00");
        assert_eq!(first.next_cursor.as_deref(), Some("5"));

        let second = search(&entries, None, None, 5, first.next_cursor.as_deref()).unwrap();
        assert_eq!(second.items.len(), 5);
        assert_eq!(second.items[0].server, "alpha");
        assert_eq!(second.items[0].tool, "tool_10");
        assert_eq!(second.items[1].server, "beta");
        assert_eq!(second.items[1].tool, "tool_01");
        assert_eq!(second.next_cursor.as_deref(), Some("10"));

        let third = search(&entries, None, None, 999, second.next_cursor.as_deref()).unwrap();
        assert_eq!(third.items.len(), 2);
        assert_eq!(third.next_cursor, None);

        // Server filter matches exact trimmed name.
        let only_beta = search(&entries, None, Some("  beta "), MAX_LIMIT, None).unwrap();
        assert_eq!(only_beta.total, 6);
        assert!(only_beta.items.iter().all(|item| item.server == "beta"));

        // Invalid cursors fail cleanly.
        assert!(search(&entries, None, None, 5, Some("")).is_err());
        assert!(search(&entries, None, None, 5, Some("-1")).is_err());
        assert!(search(&entries, None, None, 5, Some("abc")).is_err());
        let long_cursor = "1".repeat(MAX_CURSOR_BYTES + 1);
        assert!(search(&entries, None, None, 5, Some(&long_cursor)).is_err());
    }

    #[test]
    fn format_menu_sorts_strips_control_chars_and_truncates_at_limit() {
        let menu = format_menu(&[
            MenuServer {
                name: "zeta".to_owned(),
                status: None,
                tools: Vec::new(),
            },
            MenuServer {
                name: "beta".to_owned(),
                status: Some("not\nsigned\tin".to_owned()),
                tools: Vec::new(),
            },
            MenuServer {
                name: "gamma".to_owned(),
                status: Some("cached".to_owned()),
                tools: vec!["one".to_owned(), "t\x1bwo".to_owned()],
            },
            MenuServer {
                name: "alpha".to_owned(),
                status: None,
                tools: vec!["find".to_owned(), "grep".to_owned()],
            },
        ]);
        assert_eq!(
            menu,
            "- alpha: find, grep\n- beta: (notsignedin)\n- gamma (cached): one, two\n- zeta: (no tools)"
        );

        let huge: Vec<MenuServer> = (0..1000)
            .map(|i| MenuServer {
                name: format!("server-{i:04}"),
                status: None,
                tools: vec![
                    format!("very_long_tool_name_alpha_{i:04}"),
                    format!("very_long_tool_name_beta_{i:04}"),
                ],
            })
            .collect();
        let truncated = format_menu(&huge);
        assert!(truncated.len() <= MAX_MENU_BYTES);
        assert!(truncated.ends_with(TRUNCATION_SUFFIX));
        let prefix = &truncated[..truncated.len() - TRUNCATION_SUFFIX.len()];
        assert!(prefix.lines().all(|line| line.starts_with("- server-")));
    }

    #[test]
    fn name_cache_persists_privately_invalidates_on_change_and_hides_secrets() {
        let dir = crate::mcp::private_temp::tempdir().unwrap();
        #[cfg(unix)]
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let store_path = dir.path().join("mcp.toml");

        let secret_header_value = "super-secret-literal-canary-91f2";
        let mut headers = BTreeMap::new();
        headers.insert("X-Api-Key".to_owned(), secret_header_value.to_owned());
        let http = Http::with_headers(
            "https://api.example.org/mcp",
            Auth::BearerEnv {
                source: "API_TOKEN".to_owned(),
                header: None,
                prefix: None,
            },
            headers,
            BTreeMap::new(),
        )
        .unwrap();
        let server_with_headers = Server::with_enabled(Transport::Http(http), true);

        // Missing cache returns empty and creates no directory.
        assert!(load_names(&store_path, "api", &server_with_headers).is_empty());
        assert!(!dir.path().join(CACHE_DIR_NAME).exists());

        save_names(
            &store_path,
            "api",
            &server_with_headers,
            &[
                "zebra".to_owned(),
                "alpha".to_owned(),
                "alpha".to_owned(),
                String::new(),
                "bad\nname".to_owned(),
            ],
        );
        let cache_dir_path = dir.path().join(CACHE_DIR_NAME);
        #[cfg(unix)]
        assert_eq!(fs::metadata(&cache_dir_path).unwrap().mode() & 0o777, 0o700);
        let key_file =
            cache_dir_path.join(format!("{}.json", cache_key("api", &server_with_headers)));
        #[cfg(unix)]
        assert_eq!(fs::metadata(&key_file).unwrap().mode() & 0o777, 0o600);
        let raw = fs::read_to_string(&key_file).unwrap();
        assert!(!raw.contains(secret_header_value));
        assert!(!key_file.to_string_lossy().contains(secret_header_value));
        assert_eq!(
            load_names(&store_path, "api", &server_with_headers),
            vec!["alpha", "zebra"]
        );

        // Changing a literal header value alone does not change the key (keys only).
        let mut same_header_key = server_with_headers.clone();
        if let Transport::Http(inner) = &mut same_header_key.transport {
            inner
                .headers
                .insert("X-Api-Key".to_owned(), "rotated-secret-value".to_owned());
        }
        assert_eq!(
            load_names(&store_path, "api", &same_header_key),
            vec!["alpha", "zebra"]
        );

        // Changing config invalidates the cached lookup.
        let mut changed_proto = server_with_headers.clone();
        changed_proto.protocol = Protocol::V2025_11_25;
        assert!(load_names(&store_path, "api", &changed_proto).is_empty());

        let mut changed_allow = server_with_headers.clone();
        changed_allow.allow_tools = Some(vec!["alpha".to_owned()]);
        assert!(load_names(&store_path, "api", &changed_allow).is_empty());

        assert!(load_names(&store_path, "other", &server_with_headers).is_empty());

        // Open permissions fail closed.
        #[cfg(unix)]
        {
            fs::set_permissions(&key_file, fs::Permissions::from_mode(0o644)).unwrap();
            assert!(load_names(&store_path, "api", &server_with_headers).is_empty());
        }

        // Symlink fails closed.
        let target = dir.path().join("target.json");
        fs::write(&target, &raw).unwrap();
        #[cfg(unix)]
        fs::set_permissions(&target, fs::Permissions::from_mode(0o600)).unwrap();
        fs::remove_file(&key_file).unwrap();
        symlink(&target, &key_file).unwrap();
        assert!(load_names(&store_path, "api", &server_with_headers).is_empty());

        // Stdio cwd change invalidates cache as well.
        let stdio_a = Server::new_stdio("tool", Vec::new(), BTreeMap::new(), true);
        let mut stdio_b = stdio_a.clone();
        if let Transport::Stdio(inner) = &mut stdio_b.transport {
            inner.cwd = Some("/opt/repo".to_owned());
        }
        save_names(&store_path, "local", &stdio_a, &["find".to_owned()]);
        assert_eq!(load_names(&store_path, "local", &stdio_a), vec!["find"]);
        assert!(load_names(&store_path, "local", &stdio_b).is_empty());
    }
}
