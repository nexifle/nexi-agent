//! Exercises the crate the way the `@` picker will: build a workspace index in
//! the background, search it, list an explicit folder, and reuse the saved
//! snapshot on the next launch.

use nexi_file_index::{
    AccessScope, CandidateKind, FileIndex, QueryMode, State, complete, query_mode, snapshot_path,
};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

static NEXT: AtomicU32 = AtomicU32::new(0);

struct TempDir(PathBuf);

impl TempDir {
    fn new(name: &str) -> Self {
        let unique = NEXT.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "nexi-file-index-it-{name}-{}-{unique}",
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

fn wait_until(index: &mut FileIndex, ready: impl Fn(&FileIndex) -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        index.join_thread_if_done();
        if ready(index) {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "the index did not settle in time"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn a_workspace_is_indexed_searched_listed_and_cached() {
    let workspace = TempDir::new("workspace");
    let cache = TempDir::new("cache");
    let root = fs::canonicalize(workspace.path()).expect("canonicalize");
    write_file(&root, "src/main.rs", "fn main() {}\n");
    write_file(&root, "src/widgets/button.rs", "pub struct Button;\n");
    write_file(&root, "AGENTS.md", "# guide\n");
    let root_text = root.to_str().expect("utf-8 root").to_owned();

    let mut index = FileIndex::with_cache_dir(cache.path());
    assert_eq!(index.state(), State::Idle);
    let scope = AccessScope::primary_only(&root_text);
    index.ensure_scope(&scope);
    wait_until(&mut index, |index| {
        index.state() == State::Ready && index.count() > 0
    });

    // A fuzzy query finds the file and highlights the same placement it scored.
    let results = index.search("btn", &[]);
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].path, "src/widgets/button.rs");
    assert_eq!(results[0].kind, CandidateKind::File);
    let spans = &results[0].matched_spans;
    assert!(!spans.is_empty());
    assert!(spans.iter().all(|span| span.byte_start < span.byte_end));

    // An exact name ranks first, and an empty query lists the agent file
    // after any recent path.
    assert_eq!(index.search("main.rs", &[])[0].path, "src/main.rs");
    let empty = index.search("", &["src/main.rs"]);
    assert_eq!(empty[0].path, "src/main.rs");
    assert_eq!(empty[1].path, "AGENTS.md");

    // The revision says which generation the results came from.
    let revision = index.revision();
    assert_eq!(revision.state, State::Ready);
    assert!(revision.count >= 5, "count={}", revision.count);

    // The saved snapshot lets the next launch paint without a scan.
    let snapshot = snapshot_path(cache.path(), &scope.roots());
    assert!(snapshot.exists(), "snapshot at {snapshot:?}");
    let mut painted = FileIndex::with_cache_dir(cache.path());
    painted.ensure_scope(&scope);
    wait_until(&mut painted, |index| index.count() > 0);
    assert_eq!(
        painted.search("button", &[])[0].path,
        "src/widgets/button.rs"
    );

    // Explicit-path queries list one folder instead of searching the index.
    assert_eq!(query_mode("src/wid"), QueryMode::ExplicitPath);
    assert_eq!(query_mode("button"), QueryMode::WorkspaceIndex);
    let rows = complete(&root_text, None, "src/wid").expect("complete");
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].path, "src/widgets");
    assert_eq!(rows[0].kind, CandidateKind::Directory);
    let folder_rows = complete(&root_text, None, "src/").expect("complete");
    assert_eq!(folder_rows[0].path, "src");
    assert!(folder_rows.iter().any(|row| row.path == "src/main.rs"));
}

#[test]
fn an_index_without_a_cache_dir_still_loads_and_an_empty_workspace_is_ready_empty() {
    let workspace = TempDir::new("empty");
    let root = fs::canonicalize(workspace.path()).expect("canonicalize");
    let root_text = root.to_str().expect("utf-8 root").to_owned();
    let mut index = FileIndex::new();
    index.ensure_scope(&AccessScope::primary_only(&root_text));
    wait_until(&mut index, |index| index.state() == State::Ready);
    assert_eq!(index.count(), 0);
    assert!(index.search("anything", &[]).is_empty());
}

#[test]
fn a_second_directory_is_indexed_with_absolute_paths() {
    let base = TempDir::new("two-roots");
    let main = base.path().join("main");
    let other = base.path().join("other");
    fs::create_dir_all(&main).expect("dir");
    fs::create_dir_all(&other).expect("dir");
    write_file(&main, "main.rs", "");
    write_file(&other, "extra.rs", "");
    let main = fs::canonicalize(&main).expect("canonicalize");
    let other = fs::canonicalize(&other).expect("canonicalize");

    let mut scope = AccessScope::primary_only(main.to_str().expect("utf-8 main"));
    scope
        .add_directory(other.to_str().expect("utf-8 other"))
        .expect("add");

    let mut index = FileIndex::new();
    index.ensure_scope(&scope);
    wait_until(&mut index, |index| {
        index.state() == State::Ready && index.count() > 0
    });

    let results = index.search("extra", &[]);
    assert_eq!(results.len(), 1);
    assert_eq!(
        results[0].path,
        other.join("extra.rs").to_str().expect("utf-8 added")
    );
    // The primary root keeps relative paths.
    assert_eq!(index.search("main.rs", &[])[0].path, "main.rs");
}
