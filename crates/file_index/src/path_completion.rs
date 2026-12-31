//! Explicit-path completion for the `@` picker: a query from `/`, home, the
//! current folder or the parent one names its folder exactly and lists that
//! one folder, instead of searching the index. Ported from fx's
//! `src/core/workspace/path_completion.zig` and the literal-path resolver of
//! `src/core/workspace/pathing.zig` (https://github.com/vercel-labs/fx, commit
//! e3712e71ca95c9757da7adefd3fdf3d80b257342, Copyright 2025 Vercel, Inc.,
//! Apache License 2.0). Changes: translated from Zig to Rust; results own
//! their paths and spans.
//!
//! A relative query that names no folder, such as `core/workspace/file`, is a
//! search of the whole workspace, which the file index answers:
//! [`complete`] returns [`Error::FolderMissing`] for it so the caller can fall
//! back.

use std::fs;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use crate::index::{
    CandidateKind, MAX_PATH_LEN, MAX_SEARCH_RESULTS, PICKER_CAPACITY, SearchResult,
};
use crate::rank::{AlignScratch, MatchScore, NameQuery};
use crate::text;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QueryMode {
    WorkspaceIndex,
    ExplicitPath,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    NoSpaceLeft,
    PathUnavailable,
    /// A relative query names no folder, so it is a search of the whole
    /// workspace, which the file index answers.
    FolderMissing,
    Cancelled,
}

impl std::fmt::Display for Error {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::NoSpaceLeft => write!(formatter, "no space left in the result buffer"),
            Error::PathUnavailable => write!(formatter, "the path cannot be listed"),
            Error::FolderMissing => write!(formatter, "the query names no folder"),
            Error::Cancelled => write!(formatter, "the lookup was cancelled"),
        }
    }
}

impl std::error::Error for Error {}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParsedQuery<'a> {
    pub parent: &'a str,
    pub display_prefix: &'a str,
    pub basename_query: &'a str,
}

/// Which lookup answers `query`: the workspace index, or one folder.
pub fn query_mode(query: &str) -> QueryMode {
    if parse_explicit_query(query).is_some() {
        QueryMode::ExplicitPath
    } else {
        QueryMode::WorkspaceIndex
    }
}

/// Splits a path-shaped query at its last separator. `None` when the query
/// names no folder, which makes it a workspace-index search.
pub fn parse_explicit_query(query: &str) -> Option<ParsedQuery<'_>> {
    for shortcut in ["~", ".", ".."] {
        if query == shortcut {
            // The display prefix borrows the query, so it is rebuilt by the
            // caller through `display_prefix_of`; here the prefix is the
            // shortcut plus its separator in a static string.
            let prefix: &'static str = match shortcut {
                "~" => "~/",
                "." => "./",
                _ => "../",
            };
            return Some(ParsedQuery {
                parent: query,
                display_prefix: prefix,
                basename_query: "",
            });
        }
    }
    let separator = query.rfind('/')?;
    let parent = if separator == 0 {
        &query[..1]
    } else {
        &query[..separator]
    };
    Some(ParsedQuery {
        parent,
        display_prefix: &query[..separator + 1],
        basename_query: &query[separator + 1..],
    })
}

/// A query from `/`, home, or the current or parent folder names its folder
/// exactly; any other relative query may be a search of the workspace.
fn is_anchored(query: &str) -> bool {
    ["/", "~", "./", "../"]
        .iter()
        .any(|anchor| query.starts_with(anchor))
        || query == "."
        || query == ".."
}

fn missing_folder_error(query: &str) -> Error {
    if is_anchored(query) {
        Error::PathUnavailable
    } else {
        Error::FolderMissing
    }
}

/// Lists the folder `query` names with the picker's capacity
/// ([`PICKER_CAPACITY`] rows).
pub fn complete(
    workspace_root: &str,
    home_dir: Option<&str>,
    query: &str,
) -> Result<Vec<SearchResult>, Error> {
    complete_cancellable(workspace_root, home_dir, query, None, PICKER_CAPACITY)
}

/// Lists the folder `query` names, keeping at most `capacity` rows (capped at
/// [`MAX_SEARCH_RESULTS`]). Inputs are borrowed; the returned results own
/// their paths and spans.
pub fn complete_cancellable(
    workspace_root: &str,
    home_dir: Option<&str>,
    query: &str,
    cancel: Option<&AtomicBool>,
    capacity: usize,
) -> Result<Vec<SearchResult>, Error> {
    check_cancellation(cancel)?;
    let out_cap = capacity.min(MAX_SEARCH_RESULTS);
    if out_cap == 0 {
        return Ok(Vec::new());
    }
    let Some(parsed) = parse_explicit_query(query) else {
        return Ok(Vec::new());
    };
    let Some(matcher) = NameQuery::init(parsed.basename_query) else {
        return Ok(Vec::new());
    };
    check_cancellation(cancel)?;
    let resolved = resolve_literal_path(workspace_root, parsed.parent, home_dir)
        .map_err(|_| missing_folder_error(query))?;
    let io_entries = match fs::read_dir(&resolved) {
        Ok(entries) => entries,
        Err(error) => {
            return Err(match error.kind() {
                std::io::ErrorKind::NotFound
                | std::io::ErrorKind::NotADirectory
                | std::io::ErrorKind::InvalidFilename => missing_folder_error(query),
                _ => Error::PathUnavailable,
            });
        }
    };

    // Listing a folder's contents: the folder itself is the first row, so it
    // can be selected and not only opened.
    let folder = listed_folder(&parsed);
    let reserved = usize::from(folder.is_some());
    let entry_cap = out_cap - reserved;

    // One alignment scratch serves every entry of the folder.
    let mut scratch = AlignScratch::new();
    let mut entries: Vec<(MatchScore, SearchResult)> = Vec::new();
    for entry in io_entries {
        check_cancellation(cancel)?;
        let entry = match entry {
            Ok(entry) => entry,
            Err(_) => return Err(Error::PathUnavailable),
        };
        let name = match entry.file_name().into_string() {
            Ok(name) => name,
            Err(_) => continue,
        };
        if !text::is_terminal_safe(&name) {
            continue;
        }
        let Some(score) = matcher.score_with_scratch(&name, &mut scratch) else {
            continue;
        };
        check_cancellation(cancel)?;
        let kind = match candidate_kind(&entry) {
            Some(kind) => kind,
            None => continue,
        };
        let candidate = format!("{}{}", parsed.display_prefix, name);
        if !text::is_terminal_safe(&candidate) || !text::is_representable(&candidate) {
            continue;
        }
        insert_candidate(&mut entries, &matcher, score, &candidate, kind, entry_cap);
    }

    let mut results: Vec<SearchResult> = Vec::with_capacity(reserved + entries.len());
    let mut span_storage = [crate::rank::MatchSpan::default(); MAX_PATH_LEN];
    let name_start = parsed.display_prefix.len();
    for (_, result) in entries {
        check_cancellation(cancel)?;
        let span_count = matcher
            .match_spans_with_scratch(&result.path[name_start..], &mut span_storage, &mut scratch)
            .map_err(|_| Error::PathUnavailable)?;
        let mut spans = span_storage[..span_count].to_vec();
        for span in &mut spans {
            span.byte_start += name_start as u16;
            span.byte_end += name_start as u16;
        }
        results.push(SearchResult {
            path: result.path,
            kind: result.kind,
            matched_spans: spans,
        });
    }
    if let Some(folder) = folder {
        results.insert(
            0,
            SearchResult {
                path: folder.to_owned(),
                kind: CandidateKind::Directory,
                matched_spans: Vec::new(),
            },
        );
    }
    check_cancellation(cancel)?;
    Ok(results)
}

/// The folder whose contents a query lists (`src/` lists `src`, `~` lists
/// `~`), or `None` when the query names a partial entry or the root.
fn listed_folder<'a>(parsed: &'a ParsedQuery<'a>) -> Option<&'a str> {
    if !parsed.basename_query.is_empty() {
        return None;
    }
    let prefix = parsed.display_prefix;
    if prefix.len() < 2 || !prefix.ends_with('/') {
        return None;
    }
    let folder = &prefix[..prefix.len() - 1];
    if folder.ends_with('/') {
        return None;
    }
    if !text::is_terminal_safe(folder) || !text::is_representable(folder) {
        return None;
    }
    Some(folder)
}

fn check_cancellation(cancel: Option<&AtomicBool>) -> Result<(), Error> {
    if let Some(flag) = cancel
        && flag.load(Ordering::Acquire)
    {
        return Err(Error::Cancelled);
    }
    Ok(())
}

/// Inserts one candidate into the sorted rows, dropping the last when the cap
/// is full. `entries` own their strings; a dropped row frees its path.
fn insert_candidate(
    entries: &mut Vec<(MatchScore, SearchResult)>,
    matcher: &NameQuery,
    score: MatchScore,
    path: &str,
    kind: CandidateKind,
    cap: usize,
) {
    if cap == 0 {
        return;
    }
    if entries.len() == cap {
        let worst = &entries[entries.len() - 1];
        if !matcher.better(&score, path, &worst.0, &worst.1.path) {
            return;
        }
    }
    let mut insertion_index = entries.len();
    while insertion_index > 0 {
        let previous = &entries[insertion_index - 1];
        if !matcher.better(&score, path, &previous.0, &previous.1.path) {
            break;
        }
        insertion_index -= 1;
    }
    if insertion_index >= cap {
        return;
    }
    let result = SearchResult {
        path: path.to_owned(),
        kind,
        matched_spans: Vec::new(),
    };
    if entries.len() == cap {
        entries.pop();
    }
    entries.insert(insertion_index, (score, result));
}

fn candidate_kind(entry: &fs::DirEntry) -> Option<CandidateKind> {
    let file_type = entry.file_type().ok()?;
    if file_type.is_file() {
        return Some(CandidateKind::File);
    }
    if file_type.is_dir() {
        return Some(CandidateKind::Directory);
    }
    if file_type.is_symlink() {
        // A symlink is listed by the kind of its target, as the picker shows
        // and opens it.
        let meta = fs::metadata(entry.path()).ok()?;
        if meta.is_dir() {
            return Some(CandidateKind::Directory);
        }
        if meta.is_file() {
            return Some(CandidateKind::File);
        }
    }
    None
}

/// fx's literal-path resolver for existing paths: an absolute path, a
/// `~/`-relative one, or one relative to the workspace root, with `.` and
/// `..` folded away and symlinks resolved. A lexical result outside the
/// workspace is allowed, so `../` lists a parent folder.
fn resolve_literal_path(
    workspace_root: &str,
    path: &str,
    home_dir: Option<&str>,
) -> Result<PathBuf, Error> {
    if path.is_empty() {
        return Err(Error::PathUnavailable);
    }
    let (absolute, external_intent) = if Path::new(path).is_absolute() {
        (normalize(Path::new(path)), true)
    } else if path == "~" || path.starts_with("~/") {
        let home = home_dir.filter(|home| !home.is_empty() && Path::new(home).is_absolute());
        let home = home.ok_or(Error::PathUnavailable)?;
        let expanded = if path == "~" {
            PathBuf::from(home)
        } else {
            PathBuf::from(home).join(&path[2..])
        };
        (normalize(&expanded), true)
    } else if path.starts_with('~') {
        return Err(Error::PathUnavailable);
    } else {
        let absolute = normalize(&Path::new(workspace_root).join(path));
        let inside = path_inside(workspace_root, &absolute);
        (absolute, !inside)
    };
    // Every failure to resolve lands on `PathUnavailable`; the caller turns
    // that into `FolderMissing` for a relative query.
    let resolved = fs::canonicalize(&absolute).map_err(|_| Error::PathUnavailable)?;
    if !external_intent && !path_inside(workspace_root, &resolved) {
        return Err(Error::PathUnavailable);
    }
    Ok(resolved)
}

fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            Component::RootDir | Component::Prefix(_) | Component::Normal(_) => {
                out.push(component.as_os_str());
            }
        }
    }
    out
}

fn path_inside(root: &str, absolute: &Path) -> bool {
    let root = normalize(Path::new(root));
    let text = absolute.to_string_lossy();
    let root_text = root.to_string_lossy();
    if text == root_text {
        return true;
    }
    text.strip_prefix(root_text.as_ref())
        .is_some_and(|rest| rest.starts_with('/'))
}

/// Whether `path` still exists with the kind a folder listing recorded.
pub fn is_current_candidate_kind(
    workspace_root: &str,
    path: &str,
    expected: CandidateKind,
) -> bool {
    is_current_candidate_kind_in(workspace_root, None, path, expected)
}

/// Whether `path` still exists with the kind a folder listing recorded.
/// `home_dir` resolves a `~/` path, so a caller that listed the home folder
/// revalidates against the same path it showed.
pub fn is_current_candidate_kind_in(
    workspace_root: &str,
    home_dir: Option<&str>,
    path: &str,
    expected: CandidateKind,
) -> bool {
    if !text::is_terminal_safe(path) {
        return false;
    }
    let resolved = match resolve_literal_path(workspace_root, path, home_dir) {
        Ok(resolved) => resolved,
        Err(_) => return false,
    };
    let meta = match fs::metadata(&resolved) {
        Ok(meta) => meta,
        Err(_) => return false,
    };
    match expected {
        CandidateKind::File => meta.is_file(),
        CandidateKind::Directory => meta.is_dir(),
    }
}

#[cfg(test)]
mod tests {
    use super::{
        Error, QueryMode, complete, complete_cancellable, is_current_candidate_kind,
        is_current_candidate_kind_in, parse_explicit_query, query_mode,
    };
    use crate::index::CandidateKind;
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

    static NEXT: AtomicU32 = AtomicU32::new(0);

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(name: &str) -> Self {
            let unique = NEXT.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "nexi-file-index-pathcompletion-{name}-{}-{unique}",
                std::process::id()
            ));
            fs::create_dir_all(&path).expect("create temp dir");
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn write_file(root: &Path, rel: &str, content: &str) {
        let path = root.join(rel);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("create parent");
        }
        fs::write(path, content).expect("write file");
    }

    #[test]
    fn path_completion_classifies_and_splits_only_path_shaped_queries() {
        assert_eq!(query_mode("main"), QueryMode::WorkspaceIndex);
        assert_eq!(query_mode("~"), QueryMode::ExplicitPath);
        assert_eq!(query_mode("~/Dow"), QueryMode::ExplicitPath);
        assert_eq!(query_mode("/tmp/fi"), QueryMode::ExplicitPath);
        assert_eq!(query_mode("./src/"), QueryMode::ExplicitPath);
        assert_eq!(query_mode("../shared/"), QueryMode::ExplicitPath);
        assert_eq!(query_mode("src/core/"), QueryMode::ExplicitPath);
        for shortcut in [".", ".."] {
            assert_eq!(query_mode(shortcut), QueryMode::ExplicitPath);
        }
        for query in ["main", "src", "main.zig", "a b", ""] {
            assert_eq!(query_mode(query), QueryMode::WorkspaceIndex);
        }
        let parsed = parse_explicit_query("src/core/fi").expect("parsed");
        assert_eq!(parsed.parent, "src/core");
        assert_eq!(parsed.display_prefix, "src/core/");
        assert_eq!(parsed.basename_query, "fi");
        let root = parse_explicit_query("/tmp").expect("parsed");
        assert_eq!(root.parent, "/");
        assert_eq!(root.display_prefix, "/");
        assert_eq!(root.basename_query, "tmp");
    }

    #[test]
    fn a_folder_query_lists_the_folder_then_its_entries_and_filters_names() {
        let tmp = TempDir::new("folder");
        write_file(tmp.path(), "src/main.zig", "");
        write_file(tmp.path(), "src/lib.zig", "");
        write_file(tmp.path(), "notes.txt", "");
        // Windows forbids control characters in file names.
        #[cfg(unix)]
        write_file(tmp.path(), "unsafe-\u{1b}.txt", "");
        let root = fs::canonicalize(tmp.path()).expect("canonicalize");
        let root = root.to_str().expect("utf-8 root");

        let results = complete(root, None, "src/").expect("complete");
        let paths: Vec<&str> = results.iter().map(|result| result.path.as_str()).collect();
        assert_eq!(paths[0], "src");
        assert_eq!(results[0].kind, CandidateKind::Directory);
        assert!(paths.contains(&"src/main.zig"));
        assert!(paths.contains(&"src/lib.zig"));
        assert!(is_current_candidate_kind(
            root,
            results[0].path.as_str(),
            CandidateKind::Directory
        ));

        // A partial name lists matching entries only, with the highlight on
        // the name part.
        let results = complete(root, None, "src/ma").expect("complete");
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].path, "src/main.zig");
        assert_eq!(results[0].matched_spans[0].byte_start, 4);

        // With room for one row, the folder itself is kept.
        let limited = complete_cancellable(root, None, "src/", None, 1).expect("complete");
        assert_eq!(limited.len(), 1);
        assert_eq!(limited[0].path, "src");

        // An unsafe name never appears.
        assert!(
            complete(root, None, "./unsafe")
                .expect("complete")
                .is_empty()
        );

        // A cancelled lookup stops at once.
        let cancel = AtomicBool::new(true);
        assert_eq!(
            complete_cancellable(root, None, "src/", Some(&cancel), 4).unwrap_err(),
            Error::Cancelled
        );
    }

    #[test]
    fn a_home_query_lists_home_and_its_entries() {
        let tmp = TempDir::new("home");
        write_file(tmp.path(), "notes.txt", "");
        let home = fs::canonicalize(tmp.path()).expect("canonicalize");
        let home = home.to_str().expect("utf-8 home");
        let results = complete("/", Some(home), "~").expect("complete");
        assert_eq!(results.len(), 2);
        assert_eq!(results[0].path, "~");
        assert_eq!(results[1].path, "~/notes.txt");
        assert!(is_current_candidate_kind_in(
            "/",
            Some(home),
            "~/notes.txt",
            CandidateKind::File
        ));
        assert!(!is_current_candidate_kind_in(
            "/",
            Some(home),
            "~/notes.txt",
            CandidateKind::Directory
        ));
        assert!(!is_current_candidate_kind_in(
            "/",
            None,
            "~/notes.txt",
            CandidateKind::File
        ));
    }

    #[test]
    fn a_missing_relative_folder_is_folder_missing_while_an_anchored_one_is_unavailable() {
        let tmp = TempDir::new("missing");
        write_file(tmp.path(), "README.md", "");
        let root = fs::canonicalize(tmp.path()).expect("canonicalize");
        let root = root.to_str().expect("utf-8 root");

        for query in ["core/workspace/fi", "core/", "README.md/x"] {
            assert_eq!(
                complete(root, None, query).unwrap_err(),
                Error::FolderMissing,
                "query={query}"
            );
        }
        for query in [
            "./core/fi",
            "../nexi-file-index-missing-folder/fi",
            "~/nexi-file-index-missing-folder/fi",
            "/nexi-file-index-missing-folder/fi",
            "./README.md/x",
        ] {
            assert_eq!(
                complete(root, None, query).unwrap_err(),
                Error::PathUnavailable,
                "query={query}"
            );
        }
        assert_eq!(
            complete("/", None, "/definitely/missing/nexi-path/").unwrap_err(),
            Error::PathUnavailable
        );

        // A folder name longer than the file system allows cannot exist
        // either: relative reads as no folder, anchored as unavailable.
        let long_name = "q".repeat(256);
        let relative = format!("{long_name}/x");
        assert_eq!(
            complete(root, None, &relative).unwrap_err(),
            Error::FolderMissing
        );
        let anchored = format!("./{long_name}/x");
        assert_eq!(
            complete(root, None, &anchored).unwrap_err(),
            Error::PathUnavailable
        );
    }

    #[test]
    fn a_parent_query_lists_a_folder_outside_the_workspace() {
        let tmp = TempDir::new("parent");
        write_file(tmp.path(), "outer.txt", "");
        write_file(tmp.path(), "workspace/inner.txt", "");
        let base = fs::canonicalize(tmp.path()).expect("canonicalize");
        let workspace = base.join("workspace");
        let results =
            complete(workspace.to_str().expect("utf-8"), None, "../outer").expect("complete");
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].path, "../outer.txt");
    }

    #[test]
    fn symlinks_are_listed_by_the_kind_of_their_target() {
        let tmp = TempDir::new("symlink");
        fs::create_dir_all(tmp.path().join("workspace/target-dir")).expect("dir");
        write_file(tmp.path(), "workspace/target.txt", "");
        let root = fs::canonicalize(tmp.path().join("workspace")).expect("canonicalize");
        let root_text = root.to_str().expect("utf-8 root");

        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            symlink(root.join("target-dir"), root.join("linked-dir")).expect("symlink");
            symlink(root.join("target.txt"), root.join("linked-file")).expect("symlink");
            let results = complete(root_text, None, "./linked").expect("complete");
            assert_eq!(results.len(), 2);
            assert_eq!(results[0].kind, CandidateKind::Directory);
            assert_eq!(results[1].kind, CandidateKind::File);
        }
        // The folder query that names no folder shape lists nothing.
        assert!(
            complete(root_text, None, "main")
                .expect("complete")
                .is_empty()
        );
    }

    #[test]
    fn fuzzy_names_stay_within_the_exact_parent_and_highlight_suffixes() {
        let tmp = TempDir::new("fuzzy");
        fs::create_dir_all(tmp.path().join("Desktop")).expect("dir");
        write_file(tmp.path(), "unrelated/Desktop.txt", "");
        let home = fs::canonicalize(tmp.path()).expect("canonicalize");
        let home_text = home.to_str().expect("utf-8 home");
        let results =
            complete_cancellable("/", Some(home_text), "~/Dsk", None, 4).expect("complete");
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].path, "~/Desktop");
        let spans = &results[0].matched_spans;
        assert_eq!(spans[0].byte_start, 2);
        // `~/Desktop` is a folder, so its kind says directory.
        assert_eq!(results[0].kind, CandidateKind::Directory);

        // The partial query keeps the exact parent prefix in every row.
        let results = complete_cancellable("/", Some(home_text), "~/D", None, 4).expect("complete");
        assert!(results.iter().all(|result| result.path.starts_with("~/")));
    }

    #[test]
    fn an_empty_capacity_returns_no_rows_and_a_query_without_a_folder_lists_nothing() {
        let tmp = TempDir::new("capacity");
        let root = fs::canonicalize(tmp.path()).expect("canonicalize");
        let root_text = root.to_str().expect("utf-8 root");
        assert!(
            complete_cancellable(root_text, None, "src/", None, 0)
                .expect("complete")
                .is_empty()
        );
        assert!(
            complete(root_text, None, "main.zig")
                .expect("complete")
                .is_empty()
        );
    }
}
