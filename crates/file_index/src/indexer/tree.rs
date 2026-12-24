//! The listing of one root together with the stamps that prove it is still
//! current: one per folder that was read, and one per ignore, config, index or
//! repository-marker file the rules depended on. Ported from fx's
//! `src/core/indexer/tree.zig`
//! (https://github.com/vercel-labs/fx, commit
//! e3712e71ca95c9757da7adefd3fdf3d80b257342, Copyright 2025 Vercel, Inc.,
//! Apache License 2.0). Changes: translated from Zig to Rust; paths are
//! `String`s, so a name that is not valid UTF-8 is never listed.
//!
//! A stamp is reusable only when its times are older than the scan's start by
//! the granularity margin, so a change in the same clock tick as the scan,
//! which a later stamp comparison could not see, always forces a new scan.

use std::fs;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

/// Covers coarse filesystem timestamps (FAT and some network filesystems use
/// one or two seconds) and small clock differences.
pub const GRANULARITY_MARGIN_NS: i64 = 2 * 1_000_000_000;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    File,
    Directory,
}

impl Kind {
    pub fn as_u8(self) -> u8 {
        match self {
            Kind::File => 0,
            Kind::Directory => 1,
        }
    }

    pub fn from_u8(value: u8) -> Option<Kind> {
        match value {
            0 => Some(Kind::File),
            1 => Some(Kind::Directory),
            _ => None,
        }
    }
}

#[derive(Debug)]
pub struct Entry {
    /// Relative to the root, `/`-separated.
    pub path: String,
    pub kind: Kind,
}

#[derive(Clone, Debug)]
pub struct FolderStamp {
    /// Relative to the root; empty for the root itself.
    pub rel: String,
    pub inode: u64,
    pub mtime_ns: i64,
    pub ctime_ns: i64,
    pub reusable: bool,
    /// A folder with its own repository, listed but not entered.
    pub boundary: bool,
    /// Ignored, so only its tracked files are listed.
    pub excluded: bool,
}

#[derive(Clone, Debug)]
pub struct SourceStamp {
    /// Absolute path of a file the rules read or looked for.
    pub path: String,
    pub exists: bool,
    /// Only existence and identity matter, as for a `.git` directory whose
    /// times change with every git command.
    pub identity_only: bool,
    pub inode: u64,
    pub size: u64,
    pub mtime_ns: i64,
    pub ctime_ns: i64,
    pub reusable: bool,
    /// Stamped through a final symlink, as the file was read.
    pub follow_symlinks: bool,
}

#[derive(Debug)]
pub struct Tree {
    pub root: String,
    pub root_inode: u64,
    pub scan_started_ns: i64,
    pub repository: bool,
    /// An unreadable source or folder, or a walk stopped at its reading limit,
    /// left something out. An incomplete tree is never reused.
    pub incomplete: bool,
    /// The entries were cut to the cap. The walk still read everything, so for
    /// unchanged stamps the cut is the same and the tree can be reused.
    pub cap_reached: bool,
    pub skipped_overlong: u64,
    pub skipped_names: Vec<String>,
    /// The entries left out because their name is in `skipped_names`,
    /// relative to the root and sorted bytewise.
    pub skipped: Vec<String>,
    /// Sorted by path, files before folders with the same path.
    pub entries: Vec<Entry>,
    pub folders: Vec<FolderStamp>,
    pub sources: Vec<SourceStamp>,
}

/// The stamps of a scanned [`Tree`] without its entries or skipped paths, so
/// a generation can check whether it is still current without cloning the file
/// list.
#[derive(Clone, Debug)]
pub struct TreeStamps {
    pub root: String,
    pub root_inode: u64,
    pub scan_started_ns: i64,
    pub incomplete: bool,
    pub skipped_names: Vec<String>,
    pub folders: Vec<FolderStamp>,
    pub sources: Vec<SourceStamp>,
}

impl Tree {
    /// Clones only the metadata stamps needed to revalidate this tree later.
    pub fn stamps(&self) -> TreeStamps {
        TreeStamps {
            root: self.root.clone(),
            root_inode: self.root_inode,
            scan_started_ns: self.scan_started_ns,
            incomplete: self.incomplete,
            skipped_names: self.skipped_names.clone(),
            folders: self.folders.clone(),
            sources: self.sources.clone(),
        }
    }
}

struct StampView<'a> {
    root: &'a str,
    root_inode: u64,
    scan_started_ns: i64,
    incomplete: bool,
    skipped_names: &'a [String],
    folders: &'a [FolderStamp],
    sources: &'a [SourceStamp],
}

pub fn now_ns() -> i64 {
    match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(duration) => i64::try_from(duration.as_nanos()).unwrap_or(i64::MAX),
        Err(error) => i64::try_from(error.duration().as_nanos())
            .map(|value| -value)
            .unwrap_or(i64::MIN),
    }
}

fn reusable_times(mtime_ns: i64, ctime_ns: i64, scan_started_ns: i64) -> bool {
    let limit = scan_started_ns.saturating_sub(GRANULARITY_MARGIN_NS);
    mtime_ns < limit && ctime_ns < limit
}

/// The inode and nanosecond times of `meta`, clamped into the stamp's range.
pub struct FileIdentity {
    pub inode: u64,
    pub size: u64,
    pub mtime_ns: i64,
    pub ctime_ns: i64,
    pub is_directory: bool,
}

#[cfg(unix)]
pub fn identity(meta: &fs::Metadata) -> FileIdentity {
    use std::os::unix::fs::MetadataExt;
    let mtime_ns = meta
        .mtime()
        .saturating_mul(1_000_000_000)
        .saturating_add(meta.mtime_nsec());
    let ctime_ns = meta
        .ctime()
        .saturating_mul(1_000_000_000)
        .saturating_add(meta.ctime_nsec());
    FileIdentity {
        inode: meta.ino(),
        size: meta.size(),
        mtime_ns,
        ctime_ns,
        is_directory: meta.is_dir(),
    }
}

#[cfg(not(unix))]
pub fn identity(meta: &fs::Metadata) -> FileIdentity {
    let (mtime_ns, ctime_ns) = match meta.modified() {
        Ok(time) => match time.duration_since(UNIX_EPOCH) {
            Ok(duration) => {
                let value = i64::try_from(duration.as_nanos()).unwrap_or(i64::MAX);
                (value, value)
            }
            Err(error) => {
                let value = i64::try_from(error.duration().as_nanos())
                    .map(|value| -value)
                    .unwrap_or(i64::MIN);
                (value, value)
            }
        },
        Err(_) => (i64::MIN, i64::MIN),
    };
    FileIdentity {
        inode: 0,
        size: meta.len(),
        mtime_ns,
        ctime_ns,
        is_directory: meta.is_dir(),
    }
}

pub fn folder_stamp(rel: &str, meta: &fs::Metadata, scan_started_ns: i64) -> FolderStamp {
    let fields = identity(meta);
    FolderStamp {
        rel: rel.to_owned(),
        inode: fields.inode,
        mtime_ns: fields.mtime_ns,
        ctime_ns: fields.ctime_ns,
        reusable: reusable_times(fields.mtime_ns, fields.ctime_ns, scan_started_ns),
        boundary: false,
        excluded: false,
    }
}

/// Stamps the absolute `path` without following a final symlink, unless
/// `follow_symlinks` says the file is the user's own.
pub fn source_stamp(
    path: &Path,
    identity_only: bool,
    follow_symlinks: bool,
    scan_started_ns: i64,
) -> SourceStamp {
    let meta = if follow_symlinks {
        fs::metadata(path)
    } else {
        fs::symlink_metadata(path)
    };
    let meta = match meta {
        Ok(meta) => meta,
        Err(_) => {
            return SourceStamp {
                path: path.to_string_lossy().into_owned(),
                exists: false,
                identity_only,
                inode: 0,
                size: 0,
                mtime_ns: 0,
                ctime_ns: 0,
                reusable: true,
                follow_symlinks,
            };
        }
    };
    let fields = identity(&meta);
    // A `.git` file's contents choose the repository, so only a directory is
    // stamped by identity alone.
    let by_identity = identity_only && fields.is_directory;
    SourceStamp {
        path: path.to_string_lossy().into_owned(),
        exists: true,
        identity_only: by_identity,
        inode: fields.inode,
        size: if by_identity { 0 } else { fields.size },
        mtime_ns: if by_identity { 0 } else { fields.mtime_ns },
        ctime_ns: if by_identity { 0 } else { fields.ctime_ns },
        reusable: by_identity || reusable_times(fields.mtime_ns, fields.ctime_ns, scan_started_ns),
        follow_symlinks,
    }
}

fn same_source(recorded: &SourceStamp, now: &SourceStamp) -> bool {
    if recorded.exists != now.exists {
        return false;
    }
    if !recorded.exists {
        return true;
    }
    recorded.inode == now.inode
        && recorded.size == now.size
        && recorded.mtime_ns == now.mtime_ns
        && recorded.ctime_ns == now.ctime_ns
}

/// Whether `tree` still describes `root` under the same options, so it can be
/// answered from without a new scan. With `subtree` (relative to the root),
/// only the folders at, below or above it are checked; every source always is.
pub fn is_current(tree: &Tree, root: &Path, skipped_names: &[&str], subtree: Option<&str>) -> bool {
    let view = StampView {
        root: &tree.root,
        root_inode: tree.root_inode,
        scan_started_ns: tree.scan_started_ns,
        incomplete: tree.incomplete,
        skipped_names: &tree.skipped_names,
        folders: &tree.folders,
        sources: &tree.sources,
    };
    view_is_current(&view, root, skipped_names, subtree)
}

/// Whether `stamps` still describe `root` under the same options, without
/// requiring the full [`Tree`] entries.
pub fn stamps_are_current(
    stamps: &TreeStamps,
    root: &Path,
    skipped_names: &[&str],
    subtree: Option<&str>,
) -> bool {
    let view = StampView {
        root: &stamps.root,
        root_inode: stamps.root_inode,
        scan_started_ns: stamps.scan_started_ns,
        incomplete: stamps.incomplete,
        skipped_names: &stamps.skipped_names,
        folders: &stamps.folders,
        sources: &stamps.sources,
    };
    view_is_current(&view, root, skipped_names, subtree)
}

fn view_is_current(
    view: &StampView<'_>,
    root: &Path,
    skipped_names: &[&str],
    subtree: Option<&str>,
) -> bool {
    if view.incomplete || view.root != root.to_string_lossy() {
        return false;
    }
    if view.skipped_names.len() != skipped_names.len() {
        return false;
    }
    for (recorded, expected) in view.skipped_names.iter().zip(skipped_names) {
        if recorded != expected {
            return false;
        }
    }
    let now = now_ns();
    let root_meta = match fs::metadata(root) {
        Ok(meta) => meta,
        Err(_) => return false,
    };
    if !root_meta.is_dir() || identity(&root_meta).inode != view.root_inode {
        return false;
    }

    for source in view.sources {
        if !source.reusable {
            return false;
        }
        let current = source_stamp(
            Path::new(&source.path),
            source.identity_only,
            source.follow_symlinks,
            view.scan_started_ns,
        );
        if !same_source(source, &current) {
            return false;
        }
        if current.mtime_ns > now || current.ctime_ns > now {
            return false;
        }
    }
    for folder in view.folders {
        if let Some(sub) = subtree
            && !sub.is_empty()
            && !on_subtree_path(&folder.rel, sub)
        {
            continue;
        }
        if !folder.reusable {
            return false;
        }
        let path = if folder.rel.is_empty() {
            root.to_path_buf()
        } else {
            root.join(&folder.rel)
        };
        let meta = match fs::symlink_metadata(&path) {
            Ok(meta) => meta,
            Err(_) => return false,
        };
        if !meta.is_dir() {
            return false;
        }
        let current = folder_stamp(&folder.rel, &meta, view.scan_started_ns);
        if current.inode != folder.inode
            || current.mtime_ns != folder.mtime_ns
            || current.ctime_ns != folder.ctime_ns
        {
            return false;
        }
        if current.mtime_ns > now || current.ctime_ns > now {
            return false;
        }
    }
    true
}

/// Whether folder `rel` is `sub`, below it, or above it (the root included).
fn on_subtree_path(rel: &str, sub: &str) -> bool {
    if rel.is_empty() || rel == sub {
        return true;
    }
    if rel.len() > sub.len() {
        return rel.starts_with(sub) && rel.as_bytes()[sub.len()] == b'/';
    }
    sub.starts_with(rel) && sub.as_bytes()[rel.len()] == b'/'
}

#[cfg(test)]
mod tests {
    use super::{GRANULARITY_MARGIN_NS, on_subtree_path, reusable_times, source_stamp};
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU32, Ordering};

    static NEXT: AtomicU32 = AtomicU32::new(0);

    fn temp_dir(name: &str) -> PathBuf {
        let unique = NEXT.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "nexi-file-index-tree-{name}-{}-{unique}",
            std::process::id()
        ));
        fs::create_dir_all(&path).expect("create temp dir");
        path
    }

    #[test]
    fn a_subtree_check_covers_the_folder_below_and_above() {
        assert!(on_subtree_path("", "a/b"));
        assert!(on_subtree_path("a", "a/b"));
        assert!(on_subtree_path("a/b", "a/b"));
        assert!(on_subtree_path("a/b/c", "a/b"));
        assert!(!on_subtree_path("a/bc", "a/b"));
        assert!(!on_subtree_path("ab", "a/b"));
        assert!(!on_subtree_path("a/c", "a/b"));
        assert!(!on_subtree_path("b", "a/b"));
    }

    #[test]
    fn stamps_reuse_only_times_older_than_the_scan_start_by_the_margin() {
        let start: i64 = 100 * 1_000_000_000;
        let margin = GRANULARITY_MARGIN_NS;
        assert!(reusable_times(
            start - margin - 1,
            start - margin - 1,
            start
        ));
        assert!(!reusable_times(start - margin, start - margin, start));
        assert!(!reusable_times(start - 1, start - margin, start));
        assert!(!reusable_times(start - margin, start - 1, start));
        assert!(!reusable_times(start + 1, start - margin, start));
    }

    #[test]
    fn a_missing_source_stays_missing_until_it_appears() {
        let missing = source_stamp(
            Path::new("/nonexistent/nexi-file-index-test"),
            false,
            false,
            100,
        );
        assert!(!missing.exists);
        assert!(missing.reusable);
    }

    #[test]
    fn a_followed_source_stamps_the_file_its_link_points_at() {
        let dir = temp_dir("follow");
        let target = dir.join("target");
        fs::write(&target, "[core]\n").expect("write target");
        let start = super::now_ns();
        let followed = source_stamp(&target, false, true, start);
        assert!(followed.exists && followed.follow_symlinks);

        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            let link = dir.join("link");
            symlink("target", &link).expect("create symlink");
            let through_link = source_stamp(&link, false, true, start);
            assert!(through_link.exists);
            let unfollowed = source_stamp(&link, false, false, start);
            assert!(!unfollowed.follow_symlinks);
            assert_eq!(through_link.size, followed.size);
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn stamps_are_current_matches_is_current_on_current_and_modified_dirs() {
        let dir = temp_dir("stamps-current");
        let root = fs::canonicalize(&dir).expect("canonicalize");
        let meta = fs::metadata(&root).expect("metadata");
        let fields = super::identity(&meta);
        // Place scan_started_ns past the granularity margin so the freshly
        // created temp directory has reusable stamps without sleeping or
        // backdating ctime.
        let scan_started_ns = fields
            .mtime_ns
            .max(fields.ctime_ns)
            .saturating_add(GRANULARITY_MARGIN_NS + 1);
        let root_str = root.to_string_lossy().into_owned();
        let skipped_names = vec![".git".to_owned()];
        let folder = super::folder_stamp("", &meta, scan_started_ns);
        assert!(folder.reusable);
        let tree = super::Tree {
            root: root_str,
            root_inode: fields.inode,
            scan_started_ns,
            repository: false,
            incomplete: false,
            cap_reached: false,
            skipped_overlong: 0,
            skipped_names,
            skipped: Vec::new(),
            entries: Vec::new(),
            folders: vec![folder],
            sources: Vec::new(),
        };
        let stamps = tree.stamps();
        assert!(super::is_current(&tree, &root, &[".git"], None));
        assert!(super::stamps_are_current(&stamps, &root, &[".git"], None));
        assert!(!super::stamps_are_current(&stamps, &root, &[], None));

        fs::write(root.join("new.txt"), "hello").expect("write");
        assert!(!super::is_current(&tree, &root, &[".git"], None));
        assert!(!super::stamps_are_current(&stamps, &root, &[".git"], None));
        let _ = fs::remove_dir_all(&dir);
    }
}
