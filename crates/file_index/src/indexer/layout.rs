//! Locates the git repository that contains a workspace root the way git's
//! discovery does, reading only data: `.git` directories, `.git` files with a
//! `gitdir:` pointer (linked worktrees and submodules), and `commondir`.
//! Ported from fx's `src/core/indexer/layout.zig`
//! (https://github.com/vercel-labs/fx, commit
//! e3712e71ca95c9757da7adefd3fdf3d80b257342, Copyright 2025 Vercel, Inc.,
//! Apache License 2.0). Changes: translated from Zig to Rust.

use std::fs;
use std::path::{Component, Path, PathBuf};

use super::bounded_read;
use super::bounded_read::Outcome;

const MAX_METADATA_BYTES: usize = 4096;
/// git reads at most 255 bytes of `HEAD` when validating it.
const MAX_HEAD_BYTES: usize = 255;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Layout {
    /// Absolute directory holding `.git`; repository paths are relative to it.
    pub worktree_root: PathBuf,
    /// Absolute per-worktree git directory, holding `HEAD` and `index`.
    pub git_dir: PathBuf,
    /// Absolute shared git directory, holding `config` and `info/exclude`.
    pub common_dir: PathBuf,
    /// Workspace root relative to `worktree_root`: empty, or `a/b` without a
    /// leading or trailing slash.
    pub prefix: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DiscoverError {
    InvalidGitFile,
}

/// Returns the innermost repository containing the absolute directory `start`,
/// or `None` when there is none. As in git, a `.git` file that is not a valid
/// `gitdir:` pointer is an error, and a `.git` directory that is not a git
/// directory is skipped.
pub fn discover(start: &Path) -> Result<Option<Layout>, DiscoverError> {
    if !start.is_absolute() {
        return Ok(None);
    }
    let normalized = normalize(start);
    let mut candidate = normalized.clone();
    loop {
        if let Some(found) = layout_at(&candidate)? {
            let prefix = if found.worktree_root == normalized {
                String::new()
            } else {
                match normalized.strip_prefix(&found.worktree_root) {
                    Ok(relative) => relative
                        .to_string_lossy()
                        .replace(std::path::MAIN_SEPARATOR, "/"),
                    Err(_) => String::new(),
                }
            };
            return Ok(Some(Layout {
                worktree_root: found.worktree_root,
                git_dir: found.git_dir,
                common_dir: found.common_dir,
                prefix,
            }));
        }
        let parent = match candidate.parent() {
            Some(parent) => parent.to_path_buf(),
            None => return Ok(None),
        };
        if parent == candidate {
            return Ok(None);
        }
        candidate = parent;
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NestedRepo {
    None,
    Repository,
    Invalid,
}

/// Classifies whether the absolute directory `dir` holds a repository of its
/// own, distinguishing a malformed `.git` file so fail-closed callers do not
/// ignore it.
pub fn nested_repository(dir: &Path) -> NestedRepo {
    match layout_at(dir) {
        Ok(Some(_)) => NestedRepo::Repository,
        Ok(None) => NestedRepo::None,
        Err(DiscoverError::InvalidGitFile) => NestedRepo::Invalid,
    }
}

/// Whether the absolute directory `dir` holds a repository of its own, as
/// git's `is_nonbare_repository_dir` decides: a `.git` git directory or a valid
/// `gitdir:` file. An invalid `.git` file does not count.
pub fn has_own_repository(dir: &Path) -> bool {
    nested_repository(dir) == NestedRepo::Repository
}

fn layout_at(dir: &Path) -> Result<Option<Layout>, DiscoverError> {
    let dot_git = dir.join(".git");
    let meta = match fs::metadata(&dot_git) {
        Ok(meta) => meta,
        Err(_) => return Ok(None),
    };
    if meta.is_dir() {
        let dirs = match git_dirs(&dot_git) {
            Some(dirs) => dirs,
            None => return Ok(None),
        };
        return Ok(Some(Layout {
            worktree_root: dir.to_path_buf(),
            git_dir: dirs.git_dir,
            common_dir: dirs.common_dir,
            prefix: String::new(),
        }));
    }
    if meta.is_file() {
        let target = match read_git_file(dir, &dot_git) {
            Some(target) => target,
            None => return Err(DiscoverError::InvalidGitFile),
        };
        let dirs = match git_dirs(&target) {
            Some(dirs) => dirs,
            None => return Err(DiscoverError::InvalidGitFile),
        };
        return Ok(Some(Layout {
            worktree_root: dir.to_path_buf(),
            git_dir: dirs.git_dir,
            common_dir: dirs.common_dir,
            prefix: String::new(),
        }));
    }
    Ok(None)
}

/// git's `read_gitfile`: `gitdir: <path>`, relative to the `.git` file's
/// directory.
fn read_git_file(dir: &Path, dot_git: &Path) -> Option<PathBuf> {
    let content = match bounded_read::read_absolute(dot_git, MAX_METADATA_BYTES) {
        Outcome::Content(bytes) => bytes,
        Outcome::Missing | Outcome::Unavailable(_) => return None,
    };
    let text = String::from_utf8(content).ok()?;
    let prefix = "gitdir: ";
    let rest = text.strip_prefix(prefix)?;
    let raw = rest.trim_end_matches([' ', '\t', '\r', '\n']);
    if raw.is_empty() {
        return None;
    }
    let target = Path::new(raw);
    Some(if target.is_absolute() {
        normalize(target)
    } else {
        normalize(&dir.join(target))
    })
}

struct GitDirs {
    git_dir: PathBuf,
    common_dir: PathBuf,
}

/// git's `is_git_directory`: a valid `HEAD` in the git directory, and
/// `objects` and `refs` directories in the common directory, which
/// `commondir` may relocate. Discovery must accept exactly the directories git
/// accepts, or git would walk past one fx stopped at and use another
/// repository's config.
fn git_dirs(git_dir: &Path) -> Option<GitDirs> {
    if !git_dir.is_dir() {
        return None;
    }
    let head = match bounded_read::read_absolute(&git_dir.join("HEAD"), MAX_METADATA_BYTES) {
        Outcome::Content(bytes) => bytes,
        Outcome::Missing | Outcome::Unavailable(_) => return None,
    };
    let head = &head[..head.len().min(MAX_HEAD_BYTES)];
    if !valid_head(head) {
        return None;
    }
    let common_dir =
        match bounded_read::read_absolute(&git_dir.join("commondir"), MAX_METADATA_BYTES) {
            Outcome::Content(bytes) => {
                let text = String::from_utf8_lossy(&bytes).into_owned();
                let raw = text.trim_end_matches([' ', '\t', '\r', '\n']);
                if raw.is_empty() {
                    return None;
                }
                let target = Path::new(raw);
                if target.is_absolute() {
                    normalize(target)
                } else {
                    normalize(&git_dir.join(target))
                }
            }
            Outcome::Missing => git_dir.to_path_buf(),
            Outcome::Unavailable(_) => return None,
        };
    for name in ["objects", "refs"] {
        let path = common_dir.join(name);
        match fs::metadata(&path) {
            Ok(meta) if meta.is_dir() => {}
            _ => return None,
        }
    }
    Some(GitDirs {
        git_dir: git_dir.to_path_buf(),
        common_dir,
    })
}

/// git's `validate_headref` for a regular file: a symbolic ref into `refs/`,
/// or a detached object id in either hash format.
fn valid_head(content: &[u8]) -> bool {
    if content.len() < 4 {
        return false;
    }
    if content.starts_with(b"ref:") {
        let target = &content["ref:".len()..];
        let start = target
            .iter()
            .position(|byte| !matches!(byte, b' ' | b'\t' | b'\r' | b'\n' | 0x0b | 0x0c))
            .unwrap_or(target.len());
        return target[start..].starts_with(b"refs/");
    }
    hex_prefix(content, 40) || hex_prefix(content, 64)
}

fn hex_prefix(content: &[u8], len: usize) -> bool {
    content.len() >= len && content[..len].iter().all(|byte| byte.is_ascii_hexdigit())
}

/// The branch `HEAD` points at (`refs/heads/<name>`), or `None` when detached
/// or unreadable.
pub fn current_branch(layout: &Layout) -> Option<String> {
    let content =
        match bounded_read::read_absolute(&layout.git_dir.join("HEAD"), MAX_METADATA_BYTES) {
            Outcome::Content(bytes) => bytes,
            Outcome::Missing | Outcome::Unavailable(_) => return None,
        };
    let text = String::from_utf8(content).ok()?;
    let trimmed = text.trim_matches([' ', '\t', '\r', '\n']);
    let prefix = "ref: refs/heads/";
    let rest = trimmed.strip_prefix(prefix)?;
    if rest.is_empty() {
        return None;
    }
    Some(rest.to_owned())
}

/// git's lexical path normalisation: drop `.`, resolve `..` against the
/// components before it, keep the root. No symlink is resolved.
pub(crate) fn normalize(path: &Path) -> PathBuf {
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
    if out.as_os_str().is_empty() {
        out.push(".");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::{
        DiscoverError, Layout, NestedRepo, current_branch, discover, has_own_repository,
        nested_repository,
    };
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU32, Ordering};

    static NEXT: AtomicU32 = AtomicU32::new(0);

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(name: &str) -> Self {
            let unique = NEXT.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "nexi-file-index-layout-{name}-{}-{unique}",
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

    /// The temp directory may itself sit inside a checkout; these tests build
    /// their own repository so discovery finds the innermost one.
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

    fn real(root: &Path) -> PathBuf {
        fs::canonicalize(root).expect("canonicalize")
    }

    fn expected_layout(worktree: &Path, git_dir: &Path, common_dir: &Path, prefix: &str) -> Layout {
        Layout {
            worktree_root: worktree.to_path_buf(),
            git_dir: git_dir.to_path_buf(),
            common_dir: common_dir.to_path_buf(),
            prefix: prefix.to_owned(),
        }
    }

    #[test]
    fn discovery_finds_the_innermost_repository_and_the_workspace_prefix() {
        let tmp = TempDir::new("discover");
        make_repo(tmp.path(), "repo/.git");
        fs::create_dir_all(tmp.path().join("repo/a/b")).expect("dirs");
        let root = real(tmp.path());

        let found = discover(&root.join("repo/a/b"))
            .expect("no error")
            .expect("found");
        assert_eq!(
            found,
            expected_layout(
                &root.join("repo"),
                &root.join("repo/.git"),
                &root.join("repo/.git"),
                "a/b"
            )
        );
        assert_eq!(current_branch(&found).as_deref(), Some("main"));

        let at_root = discover(&root.join("repo"))
            .expect("no error")
            .expect("found");
        assert_eq!(at_root.prefix, "");
    }

    #[test]
    fn discovery_follows_gitdir_files_and_commondir_for_linked_worktrees() {
        let tmp = TempDir::new("worktree");
        make_repo(tmp.path(), "main/.git");
        write_file(
            tmp.path(),
            "main/.git/worktrees/wt/HEAD",
            "ref: refs/heads/feature/x\n",
        );
        write_file(tmp.path(), "main/.git/worktrees/wt/commondir", "../..\n");
        write_file(tmp.path(), "wt/.git", "gitdir: ../main/.git/worktrees/wt\n");
        let root = real(tmp.path());

        let found = discover(&root.join("wt"))
            .expect("no error")
            .expect("found");
        assert_eq!(
            found,
            expected_layout(
                &root.join("wt"),
                &root.join("main/.git/worktrees/wt"),
                &root.join("main/.git"),
                ""
            )
        );
        assert_eq!(current_branch(&found).as_deref(), Some("feature/x"));
    }

    #[test]
    fn discovery_rejects_bad_gitdir_files_and_skips_non_git_dot_git_dirs() {
        let tmp = TempDir::new("bad");
        write_file(tmp.path(), "bad/.git", "not a pointer\n");
        write_file(tmp.path(), "dangling/.git", "gitdir: ./missing\n");
        make_repo(tmp.path(), "outer/.git");
        fs::create_dir_all(tmp.path().join("outer/inner/.git")).expect("dirs");
        fs::create_dir_all(tmp.path().join("plain/sub")).expect("dirs");
        let root = real(tmp.path());

        assert_eq!(
            discover(&root.join("bad")),
            Err(DiscoverError::InvalidGitFile)
        );
        assert_eq!(
            discover(&root.join("dangling")),
            Err(DiscoverError::InvalidGitFile)
        );
        let outer = discover(&root.join("outer/inner"))
            .expect("no error")
            .expect("found");
        assert_eq!(outer.worktree_root, root.join("outer"));
        assert_eq!(outer.prefix, "inner");
        assert_eq!(nested_repository(&root.join("bad")), NestedRepo::Invalid);
        assert_eq!(
            nested_repository(&root.join("outer/inner")),
            NestedRepo::None
        );
        assert!(!has_own_repository(&root.join("outer/inner")));
        assert!(has_own_repository(&root.join("outer")));
        if let Some(enclosing) = discover(&root.join("plain/sub")).expect("no error") {
            assert!(!enclosing.worktree_root.starts_with(&root));
        }
    }

    #[test]
    fn discovery_accepts_exactly_the_git_directories_git_accepts() {
        let tmp = TempDir::new("strict");
        make_repo(tmp.path(), "outer/.git");
        // Without `refs`, git skips the inner directory and uses the outer one.
        write_file(
            tmp.path(),
            "outer/no-refs/.git/HEAD",
            "ref: refs/heads/main\n",
        );
        fs::create_dir_all(tmp.path().join("outer/no-refs/.git/objects")).expect("dirs");
        make_repo(tmp.path(), "outer/bad-head/.git");
        write_file(tmp.path(), "outer/bad-head/.git/HEAD", "ref: heads/main\n");
        make_repo(tmp.path(), "outer/detached/.git");
        write_file(
            tmp.path(),
            "outer/detached/.git/HEAD",
            "0123456789abcdef0123456789abcdef01234567\n",
        );
        make_repo(tmp.path(), "outer/spaced/.git");
        write_file(
            tmp.path(),
            "outer/spaced/.git/HEAD",
            "ref:\t refs/heads/main\n",
        );
        let root = real(tmp.path());

        let cases = [
            ("outer/no-refs", "outer"),
            ("outer/bad-head", "outer"),
            ("outer/detached", "outer/detached"),
            ("outer/spaced", "outer/spaced"),
        ];
        for (start, worktree) in cases {
            let found = discover(&root.join(start))
                .expect("no error")
                .expect("found");
            assert_eq!(found.worktree_root, root.join(worktree), "start={start}");
        }
        assert!(
            discover(Path::new("relative/path"))
                .expect("no error")
                .is_none()
        );
    }
}
