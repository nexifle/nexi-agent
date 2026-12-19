//! Ignore sources in git's precedence, lowest first: the user's excludes file,
//! then the repository's `info/exclude`, then `.gitignore` files from the root
//! down, which a walker loads as it enters each directory. Ported from fx's
//! `src/core/indexer/sources.zig`
//! (https://github.com/vercel-labs/fx, commit
//! e3712e71ca95c9757da7adefd3fdf3d80b257342, Copyright 2025 Vercel, Inc.,
//! Apache License 2.0). Changes: translated from Zig to Rust; lists are
//! `Arc<PatternList>` values shared between scan jobs instead of arena
//! pointers.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use super::bounded_read::{self, Outcome};
use super::config::IgnoreSettings;
use super::ignore::{MAX_PATTERN_FILE_BYTES, PatternList};
use super::layout::Layout;

pub struct Unavailable {
    pub path: PathBuf,
    /// Static reason.
    pub reason: &'static str,
}

pub struct RepositoryWide {
    /// Lowest precedence first.
    pub lists: Vec<Arc<PatternList>>,
    pub unavailable: Vec<Unavailable>,
}

/// The repository's `info/exclude`, under the common git directory.
pub fn info_exclude_path(common_dir: &Path) -> PathBuf {
    common_dir.join("info/exclude")
}

/// Loads the excludes file named by `settings` and `info/exclude` from the
/// common git directory. Only an excludes file the user's own config names
/// follows a symlink.
pub fn load_repository_wide(layout: &Layout, settings: &IgnoreSettings) -> RepositoryWide {
    let mut lists: Vec<Arc<PatternList>> = Vec::new();
    let mut unavailable: Vec<Unavailable> = Vec::new();
    let info_exclude = info_exclude_path(&layout.common_dir);
    let files = [
        (
            settings.excludes_file.as_ref(),
            settings.excludes_file_follows_symlinks,
        ),
        (Some(&info_exclude), false),
    ];
    for (path, follow) in files {
        let Some(path) = path else { continue };
        let outcome = if follow {
            bounded_read::read_user_absolute(path, MAX_PATTERN_FILE_BYTES)
        } else {
            bounded_read::read_absolute(path, MAX_PATTERN_FILE_BYTES)
        };
        match outcome {
            Outcome::Content(content) => {
                lists.push(Arc::new(PatternList::parse(b"", &content)));
            }
            Outcome::Missing => {}
            Outcome::Unavailable(reason) => unavailable.push(Unavailable {
                path: path.clone(),
                reason,
            }),
        }
    }
    RepositoryWide { lists, unavailable }
}

pub enum DirectoryList {
    Absent,
    List(Arc<PatternList>),
    /// Static reason.
    Unavailable(&'static str),
}

/// Loads `.gitignore` from the directory `dir`, whose path relative to the
/// worktree root is `rule_dir` (empty at the root, no trailing `/`). A
/// symlinked `.gitignore` is not followed, as in git.
pub fn load_directory(dir: &Path, rule_dir: &str) -> DirectoryList {
    match bounded_read::read_at(dir, ".gitignore", MAX_PATTERN_FILE_BYTES) {
        Outcome::Content(content) => {
            // Built only here, since most folders have no `.gitignore`.
            let base = if rule_dir.is_empty() {
                String::new()
            } else {
                format!("{rule_dir}/")
            };
            DirectoryList::List(Arc::new(PatternList::parse(base.as_bytes(), &content)))
        }
        Outcome::Missing => DirectoryList::Absent,
        Outcome::Unavailable(reason) => DirectoryList::Unavailable(reason),
    }
}

/// Ignore lists that apply inside one folder: its own `.gitignore` on top of
/// the lists of its parent. A folder without a `.gitignore` shares its
/// parent's chain, so only the directories that hold one allocate.
pub struct Chain {
    pub list: Arc<PatternList>,
    pub parent: Option<Arc<Chain>>,
}

impl Chain {
    pub fn extend(parent: Option<Arc<Chain>>, list: Arc<PatternList>) -> Arc<Chain> {
        Arc::new(Chain { list, parent })
    }
}

/// Appends the lists of `chain` to `out`, lowest precedence first.
pub fn flatten<'a>(chain: Option<&'a Arc<Chain>>, out: &mut Vec<&'a PatternList>) {
    let Some(chain) = chain else { return };
    flatten(chain.parent.as_ref(), out);
    out.push(&chain.list);
}

#[cfg(test)]
mod tests {
    use super::{
        Chain, DirectoryList, flatten, info_exclude_path, load_directory, load_repository_wide,
    };
    use crate::indexer::bounded_read::Outcome;
    use crate::indexer::config::IgnoreSettings;
    use crate::indexer::ignore::{Decision, PatternList, decide};
    use crate::indexer::layout::{Layout, discover};
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU32, Ordering};

    static NEXT: AtomicU32 = AtomicU32::new(0);

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(name: &str) -> Self {
            let unique = NEXT.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "nexi-file-index-sources-{name}-{}-{unique}",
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

    fn make_repo(root: &Path, git_dir: &str) {
        write_file(root, &format!("{git_dir}/HEAD"), "ref: refs/heads/main\n");
        fs::create_dir_all(root.join(git_dir).join("objects")).expect("objects");
        fs::create_dir_all(root.join(git_dir).join("refs")).expect("refs");
    }

    #[test]
    fn repository_wide_sources_load_in_git_precedence_and_report_unreadable_ones() {
        let tmp = TempDir::new("wide");
        make_repo(tmp.path(), "repo/.git");
        write_file(tmp.path(), "repo/.git/info/exclude", "!keep.tmp\n");
        write_file(tmp.path(), "global-ignore", "*.tmp\n");
        let root = fs::canonicalize(tmp.path()).expect("canonicalize");
        let layout: Layout = discover(&root.join("repo"))
            .expect("no error")
            .expect("repository");

        let settings = IgnoreSettings {
            excludes_file: Some(root.join("global-ignore")),
            excludes_file_follows_symlinks: true,
            ignore_case: false,
            object_format: crate::indexer::config::ObjectFormat::Sha1,
            invalid: Vec::new(),
        };
        let wide = load_repository_wide(&layout, &settings);
        assert_eq!(wide.lists.len(), 2);
        assert!(wide.unavailable.is_empty());
        let lists: Vec<&PatternList> = wide.lists.iter().map(Arc::as_ref).collect();
        assert_eq!(decide(&lists, b"a.tmp", false, false), Decision::Excluded);
        assert_eq!(
            decide(&lists, b"keep.tmp", false, false),
            Decision::Included
        );
        assert_eq!(
            info_exclude_path(&layout.common_dir),
            layout.common_dir.join("info/exclude")
        );

        let mut unreadable = settings.clone();
        unreadable.excludes_file = Some(root.clone());
        let partial = load_repository_wide(&layout, &unreadable);
        assert_eq!(partial.lists.len(), 1);
        assert_eq!(partial.unavailable.len(), 1);

        // A linked excludes file is followed only when the user's config named it.
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            symlink("global-ignore", root.join("linked-ignore")).expect("symlink");
            let mut linked = settings.clone();
            linked.excludes_file = Some(root.join("linked-ignore"));
            let followed = load_repository_wide(&layout, &linked);
            assert_eq!(followed.lists.len(), 2);
            assert!(followed.unavailable.is_empty());
            linked.excludes_file_follows_symlinks = false;
            let refused = load_repository_wide(&layout, &linked);
            assert_eq!(refused.lists.len(), 1);
            assert_eq!(refused.unavailable.len(), 1);
        }
    }

    #[test]
    fn directory_gitignore_loads_with_its_base_and_refuses_symlinks() {
        let tmp = TempDir::new("dirlist");
        write_file(tmp.path(), "sub/.gitignore", "/local\n");
        write_file(tmp.path(), "target", "x\n");

        match load_directory(&tmp.path().join("sub"), "sub") {
            DirectoryList::List(list) => {
                let lists = [list.as_ref()];
                assert_eq!(
                    decide(&lists, b"sub/local", false, false),
                    Decision::Excluded
                );
                assert_eq!(decide(&lists, b"local", false, false), Decision::None);
            }
            _ => panic!("expected a loaded list"),
        }
        assert!(matches!(
            load_directory(tmp.path(), ""),
            DirectoryList::Absent
        ));

        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            fs::create_dir_all(tmp.path().join("linked")).expect("dir");
            symlink("../target", tmp.path().join("linked/.gitignore")).expect("symlink");
            match load_directory(&tmp.path().join("linked"), "linked") {
                DirectoryList::Unavailable(_) => {}
                _ => panic!("expected the symlinked .gitignore to be refused"),
            }
        }
    }

    #[test]
    fn a_chain_flattens_lowest_precedence_first() {
        let global = Arc::new(PatternList::parse(b"", b"*.tmp\n"));
        let sub = Arc::new(PatternList::parse(b"sub/", b"!x.tmp\n"));
        let chain = Chain::extend(Some(Chain::extend(None, global)), sub);
        let mut out = Vec::new();
        flatten(Some(&chain), &mut out);
        assert_eq!(out.len(), 2);
        assert_eq!(decide(&out, b"sub/x.tmp", false, false), Decision::Included);
        assert_eq!(decide(&out, b"y.tmp", false, false), Decision::Excluded);
    }

    #[test]
    fn an_unreadable_gitignore_is_reported_with_a_static_reason() {
        let tmp = TempDir::new("reason");
        write_file(tmp.path(), "file", "x");
        // A directory named `.gitignore` is not a regular file.
        fs::create_dir_all(tmp.path().join("odd/.gitignore")).expect("dir");
        match load_directory(&tmp.path().join("odd"), "odd") {
            DirectoryList::Unavailable(reason) => assert_eq!(reason, "not_regular_file"),
            _ => panic!("expected unavailable"),
        }
        // A read that is only possible through an unused import path stays
        // covered by the bounded read tests.
        let _ = Outcome::Missing;
    }
}
